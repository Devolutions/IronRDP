//! [`DvcComChannel`] — the `DvcProcessor` implementation that bridges IronRDP ↔ COM plugin.
//!
//! Also contains the public [`load_dvc_plugin`] / [`load_dvc_plugin_listeners`] helpers which load a
//! plugin DLL, initialize its COM objects, and return processors or recreatable listeners.

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, Ordering};
use std::collections::HashMap;
use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::{Arc, mpsc as std_mpsc};
use std::thread;

use ironrdp_core::impl_as_any;
use ironrdp_dvc::{DvcChannelListener, DvcClientProcessor, DvcMessage, DvcProcessor, DynamicChannelId};
use ironrdp_pdu::{PduResult, pdu_other_err};
use ironrdp_svc::SvcMessage;
use tracing::{debug, error, trace, warn};
use windows::Win32::System::Com::IClassFactory;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::RemoteDesktop::{IWTSListenerCallback, IWTSPlugin, IWTSVirtualChannelManager};
use windows::core::{HRESULT, PCSTR, PCWSTR};
use windows_core::{GUID, IUnknown, Interface as _};

use crate::com::{ChannelManager, OnWriteDvc};
use crate::worker::{ComCommand, run_com_worker};

/// Type signature for the `VirtualChannelGetInstance` export in a DVC plugin DLL.
///
/// ```c
/// HRESULT VCAPITYPE VirtualChannelGetInstance(
///     REFIID  refiid,
///     ULONG  *pNumObjs,
///     VOID  **ppObjArray
/// );
/// ```
type VirtualChannelGetInstanceFn =
    unsafe extern "system" fn(refiid: *const GUID, pnumobjs: *mut u32, ppobjarray: *mut *mut c_void) -> HRESULT;

type DllGetClassObjectFn =
    unsafe extern "system" fn(class_id: *const GUID, iid: *const GUID, object: *mut *mut c_void) -> HRESULT;

/// Shared COM worker + plugin state.
///
/// Lifetime is independent of individual DVC open/close cycles. Shutdown is sent only when the last
/// [`Arc`] clone is dropped (session teardown).
struct ComPluginShared {
    command_tx: std_mpsc::Sender<ComCommand>,
    on_write_dvc_tx: std_mpsc::Sender<OnWriteDvc>,
    on_write_dvc_factory: Arc<dyn Fn() -> OnWriteDvcMessage + Send + Sync>,
    connected_sent: AtomicBool,
    _worker_handle: Option<thread::JoinHandle<()>>,
}

impl Drop for ComPluginShared {
    fn drop(&mut self) {
        let _ = self.command_tx.send(ComCommand::Shutdown);
        // UNTESTED: MsRdpEx can return the same plugin object on reconnect, so Terminated must
        // finish before another Initialize; verify this with a native session-object plugin.
        if let Some(worker) = self._worker_handle.take() {
            let _ = worker.join();
        }
    }
}

/// A DVC channel backed by a native COM plugin DLL.
///
/// Each instance represents one open of a listener (channel name) registered by the plugin during
/// `IWTSPlugin::Initialize`. Multiple instances may share the same plugin worker so hosts that
/// open and close the channel around individual RPCs (e.g. `WebAuthN_Channel`) keep working.
pub struct DvcComChannel {
    channel_name: String,
    shared: Arc<ComPluginShared>,
}

impl_as_any!(DvcComChannel);

impl DvcProcessor for DvcComChannel {
    fn channel_name(&self) -> &str {
        &self.channel_name
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        debug!(
            channel_name = %self.channel_name,
            channel_id,
            "DVC COM channel start"
        );

        // Notify the plugin that the RDP connection is established (only once per plugin).
        if !self.shared.connected_sent.swap(true, Ordering::SeqCst) {
            let _ = self.shared.command_tx.send(ComCommand::Connected);
        }

        // Fresh write callback for this channel open.
        let write_cb = (self.shared.on_write_dvc_factory)();
        let _ = self.shared.on_write_dvc_tx.send(write_cb);

        let (accept_tx, accept_rx) = std_mpsc::sync_channel(1);

        self.shared
            .command_tx
            .send(ComCommand::ChannelOpened {
                channel_name: self.channel_name.clone(),
                channel_id,
                accept_tx,
            })
            .map_err(|_| pdu_other_err!("COM worker thread is gone"))?;

        let accepted = accept_rx.recv().unwrap_or(false);

        if accepted {
            debug!(
                channel_name = %self.channel_name,
                channel_id,
                "COM plugin accepted DVC channel"
            );
        } else {
            warn!(
                channel_name = %self.channel_name,
                channel_id,
                "COM plugin rejected DVC channel"
            );
        }

        Ok(vec![])
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.shared
            .command_tx
            .send(ComCommand::DataReceived {
                channel_id,
                data: payload.to_vec(),
            })
            .map_err(|_| pdu_other_err!("COM worker thread is gone"))?;

        Ok(vec![])
    }

    fn close(&mut self, channel_id: u32) {
        debug!(
            channel_name = %self.channel_name,
            channel_id,
            "DVC COM channel close"
        );

        let _ = self.shared.command_tx.send(ComCommand::ChannelClosed { channel_id });
    }
}

impl DvcClientProcessor for DvcComChannel {}

/// Recreatable listener for a single COM plugin channel name.
///
/// Prefer this over a one-shot [`DvcComChannel`] when the host opens and closes the DVC around each
/// RPC (as Windows does for `WebAuthN_Channel`).
pub struct DvcComChannelListener {
    channel_name: String,
    shared: Arc<ComPluginShared>,
}

impl DvcComChannelListener {
    fn new(channel_name: String, shared: Arc<ComPluginShared>) -> Self {
        Self { channel_name, shared }
    }
}

impl DvcChannelListener for DvcComChannelListener {
    fn channel_name(&self) -> &str {
        &self.channel_name
    }

    fn create(&mut self, _channel_id: DynamicChannelId) -> Option<Box<dyn DvcClientProcessor>> {
        Some(Box::new(DvcComChannel {
            channel_name: self.channel_name.clone(),
            shared: Arc::clone(&self.shared),
        }))
    }
}

/// Callback type matching the pipe proxy pattern: called when the plugin writes outbound DVC data.
pub(crate) type OnWriteDvcMessage = Box<dyn Fn(u32, Vec<SvcMessage>) -> PduResult<()> + Send + 'static>;

/// Load a DVC client plugin DLL and return one-shot channels for each listener the plugin registers.
///
/// Prefer [`load_dvc_plugin_listeners`] when the host re-creates channels (WebAuthn).
///
/// # Panics
///
/// Panics if the COM worker thread cannot be spawned.
pub fn load_dvc_plugin<F>(dll_path: &Path, on_write_dvc_factory: F) -> PduResult<Vec<DvcComChannel>>
where
    F: Fn() -> OnWriteDvcMessage + Send + Sync + 'static,
{
    let (shared, channel_names) = load_plugin_shared(dll_path, None, on_write_dvc_factory)?;
    Ok(channel_names
        .into_iter()
        .map(|name| DvcComChannel {
            channel_name: name,
            shared: Arc::clone(&shared),
        })
        .collect())
}

/// Load a DVC client plugin DLL and return recreatable listeners for each registered channel name.
///
/// # Panics
///
/// Panics if the COM worker thread cannot be spawned.
pub fn load_dvc_plugin_listeners<F>(dll_path: &Path, on_write_dvc_factory: F) -> PduResult<Vec<DvcComChannelListener>>
where
    F: Fn() -> OnWriteDvcMessage + Send + Sync + 'static,
{
    load_dvc_plugin_listeners_with_class(dll_path, None, on_write_dvc_factory)
}

/// An owned COM reference to an in-process `IWTSPlugin` object.
///
/// The wrapped COM object is queried for `IWTSPlugin` and invoked on the DVC COM worker thread,
/// matching the threading contract of `IMsRdpExInstance::SetWTSPluginObject` and `mstscax.dll`.
#[derive(Clone, Debug)]
pub struct DvcComPluginObject {
    unknown: IUnknown,
}

// SAFETY: In-process DVC plugin objects registered via `SetWTSPluginObject` (such as .NET CCWs and
// free-threaded native plugins) are queried and driven from the DVC COM worker thread, matching
// MsRdpEx's `CDvcPluginClassFactory::CreateInstance` and `mstscax.dll`.
unsafe impl Send for DvcComPluginObject {}
// SAFETY: Cloning calls COM `IUnknown::AddRef`, which is thread-safe.
unsafe impl Sync for DvcComPluginObject {}

impl DvcComPluginObject {
    /// Retains an owned COM reference from a borrowed `IUnknown` pointer.
    ///
    /// Returns `None` when `unknown` is null.
    ///
    /// # Safety
    ///
    /// When non-null, `unknown` must point to a valid COM `IUnknown` whose underlying object
    /// supports `IWTSPlugin` and can be queried and invoked on the DVC COM worker thread.
    pub unsafe fn from_borrowed_raw(unknown: *mut c_void) -> Option<Self> {
        // SAFETY: the caller guarantees `unknown` is null or a valid COM `IUnknown` pointer.
        let borrowed = unsafe { IUnknown::from_raw_borrowed(&unknown) }?;
        Some(Self {
            unknown: borrowed.clone(),
        })
    }
}

/// Load listeners from an in-process COM `IWTSPlugin` object.
///
/// # Panics
///
/// Panics if the COM worker thread cannot be spawned.
pub fn load_dvc_plugin_object_listeners<F>(
    plugin_object: DvcComPluginObject,
    on_write_dvc_factory: F,
) -> PduResult<Vec<DvcComChannelListener>>
where
    F: Fn() -> OnWriteDvcMessage + Send + Sync + 'static,
{
    let (shared, channel_names) = load_plugin_shared_with(
        "in-process IWTSPlugin",
        move || initialize_plugin_object_on_thread(&plugin_object),
        on_write_dvc_factory,
    )?;
    Ok(channel_names
        .into_iter()
        .map(|name| DvcComChannelListener::new(name, Arc::clone(&shared)))
        .collect())
}

/// Load listeners using the DLL's `DllGetClassObject` for an explicit CLSID.
///
/// Without a CLSID, use `VirtualChannelGetInstance` instead.
/// The class is obtained from this DLL, never from COM registration.
///
/// # Panics
///
/// Panics if the COM worker thread cannot be spawned.
pub fn load_dvc_plugin_listeners_with_class<F>(
    dll_path: &Path,
    class_id: Option<u128>,
    on_write_dvc_factory: F,
) -> PduResult<Vec<DvcComChannelListener>>
where
    F: Fn() -> OnWriteDvcMessage + Send + Sync + 'static,
{
    let (shared, channel_names) = load_plugin_shared(dll_path, class_id, on_write_dvc_factory)?;
    Ok(channel_names
        .into_iter()
        .map(|name| DvcComChannelListener::new(name, Arc::clone(&shared)))
        .collect())
}

fn load_plugin_shared<F>(
    dll_path: &Path,
    class_id: Option<u128>,
    on_write_dvc_factory: F,
) -> PduResult<(Arc<ComPluginShared>, Vec<String>)>
where
    F: Fn() -> OnWriteDvcMessage + Send + Sync + 'static,
{
    let label = dll_path.display().to_string();
    let dll_path_owned = dll_path.to_path_buf();
    load_plugin_shared_with(
        &label,
        move || initialize_plugin_class_on_thread(&dll_path_owned, class_id),
        on_write_dvc_factory,
    )
}

fn load_plugin_shared_with<I, F>(
    plugin_label: &str,
    initialize: I,
    on_write_dvc_factory: F,
) -> PduResult<(Arc<ComPluginShared>, Vec<String>)>
where
    I: FnOnce() -> Result<
            (
                IWTSPlugin,
                IWTSVirtualChannelManager,
                HashMap<String, IWTSListenerCallback>,
            ),
            String,
        > + Send
        + 'static,
    F: Fn() -> OnWriteDvcMessage + Send + Sync + 'static,
{
    debug!(plugin = plugin_label, "Loading DVC COM plugin");

    let (command_tx, command_rx) = std_mpsc::channel();
    let (on_write_dvc_tx, on_write_dvc_rx) = std_mpsc::channel();
    let (init_tx, init_rx) = std_mpsc::sync_channel::<Result<Vec<String>, String>>(1);

    let worker_handle = thread::Builder::new()
        .name("dvc-com-worker".into())
        .spawn(move || match initialize() {
            Ok((plugin, manager, listeners)) => {
                let channel_names: Vec<String> = listeners.keys().cloned().collect();
                debug!(
                    channels = ?channel_names,
                    "Plugin initialized, registered {} listener(s)",
                    channel_names.len()
                );
                let _ = init_tx.send(Ok(channel_names));
                run_com_worker(plugin, manager, listeners, command_rx, on_write_dvc_rx);
            }
            Err(e) => {
                error!(error = %e, "Failed to initialize DVC COM plugin");
                let _ = init_tx.send(Err(e));
            }
        })
        .expect("spawn COM worker thread");

    let channel_names = init_rx
        .recv()
        .map_err(|_| pdu_other_err!("COM worker thread died during initialization"))?
        .map_err(|e| pdu_other_err!("plugin initialization failed").with_source(std::io::Error::other(e)))?;

    if channel_names.is_empty() {
        warn!(plugin = plugin_label, "Plugin registered no listeners");
    }

    let shared = Arc::new(ComPluginShared {
        command_tx,
        on_write_dvc_tx,
        on_write_dvc_factory: Arc::new(on_write_dvc_factory),
        connected_sent: AtomicBool::new(false),
        _worker_handle: Some(worker_handle),
    });

    Ok((shared, channel_names))
}

fn initialize_plugin_object_on_thread(
    plugin_object: &DvcComPluginObject,
) -> Result<
    (
        IWTSPlugin,
        IWTSVirtualChannelManager,
        HashMap<String, IWTSListenerCallback>,
    ),
    String,
> {
    let plugin = plugin_object
        .unknown
        .cast::<IWTSPlugin>()
        .map_err(|error| format!("QueryInterface(IWTSPlugin) failed: {error}"))?;
    initialize_wts_plugin(plugin)
}

fn initialize_wts_plugin(
    plugin: IWTSPlugin,
) -> Result<
    (
        IWTSPlugin,
        IWTSVirtualChannelManager,
        HashMap<String, IWTSListenerCallback>,
    ),
    String,
> {
    let listeners_rc = std::rc::Rc::new(core::cell::RefCell::new(HashMap::new()));
    let channel_manager_impl = ChannelManager::new(std::rc::Rc::clone(&listeners_rc));
    let manager: IWTSVirtualChannelManager = channel_manager_impl.into();

    // SAFETY: The plugin and channel manager are owned by this thread.
    unsafe { plugin.Initialize(&manager) }.map_err(|e| format!("IWTSPlugin::Initialize failed: {e}"))?;

    let listeners: HashMap<String, IWTSListenerCallback> = listeners_rc.borrow().clone();
    Ok((plugin, manager, listeners))
}

/// Load the plugin DLL and call VirtualChannelGetInstance + Initialize on the COM thread.
pub(crate) fn initialize_plugin_on_thread(
    dll_path: &Path,
) -> Result<
    (
        IWTSPlugin,
        IWTSVirtualChannelManager,
        HashMap<String, IWTSListenerCallback>,
    ),
    String,
> {
    initialize_plugin_class_on_thread(dll_path, None)
}

fn initialize_plugin_class_on_thread(
    dll_path: &Path,
    class_id: Option<u128>,
) -> Result<
    (
        IWTSPlugin,
        IWTSVirtualChannelManager,
        HashMap<String, IWTSListenerCallback>,
    ),
    String,
> {
    let dll_path_wide: Vec<u16> = dll_path.as_os_str().encode_wide().chain(core::iter::once(0)).collect();
    let dll_path_pcwstr = PCWSTR(dll_path_wide.as_ptr());

    // SAFETY: loading the DLL into this process
    let hmodule = unsafe { LoadLibraryW(dll_path_pcwstr) }.map_err(|e| format!("LoadLibraryW failed: {e}"))?;

    trace!(dll = %dll_path.display(), "DLL loaded successfully");

    let plugin = if let Some(class_id) = class_id {
        let proc_name = PCSTR::from_raw(c"DllGetClassObject".as_ptr().cast::<u8>());
        // SAFETY: The module is loaded and the export name is null-terminated.
        let proc_addr = unsafe { GetProcAddress(hmodule, proc_name) }
            .ok_or_else(|| "DllGetClassObject export not found in DLL".to_owned())?;
        // SAFETY: DllGetClassObject has the standard COM entry point signature.
        let get_class_object: DllGetClassObjectFn = unsafe { core::mem::transmute(proc_addr) };
        let mut factory = core::ptr::null_mut();
        // SAFETY: The CLSID, IID, and output pointer are valid for the duration of this call.
        unsafe { get_class_object(&GUID::from_u128(class_id), &IClassFactory::IID, &mut factory) }
            .ok()
            .map_err(|error| format!("DllGetClassObject failed: {error}"))?;
        if factory.is_null() {
            return Err("DllGetClassObject returned a null class factory".to_owned());
        }
        // SAFETY: The DLL returned an owned IClassFactory interface for the requested IID.
        let factory = unsafe { IClassFactory::from_raw(factory) };
        // SAFETY: The factory is owned by this thread and aggregation is not requested.
        unsafe { factory.CreateInstance::<_, IWTSPlugin>(None) }
            .map_err(|error| format!("DVC plugin CreateInstance failed: {error}"))?
    } else {
        load_exported_plugin(hmodule)?
    };

    initialize_wts_plugin(plugin)
}

fn load_exported_plugin(hmodule: windows::Win32::Foundation::HMODULE) -> Result<IWTSPlugin, String> {
    let proc_name = PCSTR::from_raw(c"VirtualChannelGetInstance".as_ptr().cast::<u8>());

    // SAFETY: hmodule is valid, proc_name is a null-terminated ASCII string
    let proc_addr = unsafe { GetProcAddress(hmodule, proc_name) }
        .ok_or_else(|| "VirtualChannelGetInstance export not found in DLL".to_owned())?;

    // SAFETY: the export matches the documented VirtualChannelGetInstance signature
    let get_instance: VirtualChannelGetInstanceFn = unsafe { core::mem::transmute(proc_addr) };

    trace!("VirtualChannelGetInstance export found");

    let iid = IWTSPlugin::IID;
    let mut num_objs: u32 = 0;

    // SAFETY: first call with null array to get count
    let hr = unsafe { get_instance(&iid, &mut num_objs, core::ptr::null_mut()) };
    if hr.is_err() {
        return Err(format!(
            "VirtualChannelGetInstance phase 1 failed: HRESULT 0x{:08X}",
            hr.0
        ));
    }

    trace!(count = num_objs, "Plugin reports {} object(s)", num_objs);

    if num_objs == 0 {
        return Err("plugin returned 0 objects".to_owned());
    }

    let mut obj_array: Vec<*mut c_void> =
        vec![core::ptr::null_mut(); usize::try_from(num_objs).expect("u32 fits in usize")];

    // SAFETY: second call with allocated array
    let hr = unsafe { get_instance(&iid, &mut num_objs, obj_array.as_mut_ptr()) };
    if hr.is_err() {
        return Err(format!(
            "VirtualChannelGetInstance phase 2 failed: HRESULT 0x{:08X}",
            hr.0
        ));
    }

    let plugin_ptr = obj_array[0];
    if plugin_ptr.is_null() {
        return Err("VirtualChannelGetInstance returned null plugin pointer".to_owned());
    }

    // SAFETY: the plugin pointer is a valid IWTSPlugin COM interface pointer
    let plugin: IWTSPlugin = unsafe { IWTSPlugin::from_raw(plugin_ptr) };

    trace!("Got IWTSPlugin COM object");

    Ok(plugin)
}
