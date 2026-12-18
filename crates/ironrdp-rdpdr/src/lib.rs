#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
#![allow(clippy::arithmetic_side_effects)] // FIXME: remove

use ironrdp_core::{ReadCursor, impl_as_any};
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_pdu::{PduResult, decode_err, pdu_other_err};
use ironrdp_svc::{CompressionCondition, SvcClientProcessor, SvcMessage, SvcProcessor};
use pdu::efs::{
    AnyIoCtlCode, Capabilities, ClientDeviceListAnnounce, ClientDeviceListRemove, ClientDriveQueryDirectoryResponse,
    ClientDriveQueryVolumeInformationResponse, ClientDriveSetInformationResponse,
    ClientDriveSetVolumeInformationResponse, ClientNameRequest, ClientNameRequestUnicodeFlag, CoreCapability,
    CoreCapabilityKind, DEFAULT_PRINTER_DRIVER_NAME, DeviceAnnounceHeader, DeviceCloseResponse, DeviceControlRequest,
    DeviceControlResponse, DeviceCreateResponse, DeviceIoRequest, DeviceIoResponse, DeviceType, Devices, Information,
    MajorFunction, NtStatus, PrinterIoRequest, ServerDeviceAnnounceResponse, UnknownMajorFunctionRequest,
    UnsupportedDriveIoRequest, VERSION_MINOR_12, VERSION_MINOR_RDP51, VersionAndIdPdu, VersionAndIdPduKind,
};
use pdu::epc::{PrinterCacheData, PrinterUsingXps};
use pdu::esc::{ScardCall, ScardIoCtlCode};
use pdu::esp::PortIoRequest;
use pdu::{DeviceIoCompletion, PacketId, RdpdrPdu, SharedHeader};
use tracing::{debug, trace, warn};

pub mod backend;
pub mod pdu;
pub mod server;

pub use self::backend::noop::NoopRdpdrBackend;
pub use self::backend::{
    InMemoryRdpdrPrinterCacheStore, InvalidPortName, RdpdrBackend, RdpdrBackendFactory, RdpdrBackendFactoryResult,
    RdpdrBackendProduct, RdpdrDrive, RdpdrPort, RdpdrPortKind, RdpdrPrinter, RdpdrPrinterCacheEntry,
    RdpdrPrinterCacheResult, RdpdrPrinterCacheStore,
};
use crate::pdu::efs::ServerDriveIoRequest;

const MAX_PRINTER_WRITE_BYTES: u32 = 16 * 1024 * 1024;
/// Largest `CachedPrinterConfigData` blob persisted from the server.
///
/// Printer configuration is a driver DEVMODE and private data, usually a few kilobytes.
const MAX_PRINTER_CACHE_DATA_BYTES: usize = 256 * 1024;

/// The RDPDR channel as specified in [\[MS-RDPEFS\]].
///
/// This channel must always be advertised with the "rdpsnd"
/// channel in order for the server to send anything back to it,
/// see: [\[MS-RDPEFS\] Appendix A<1>]
///
/// [\[MS-RDPEFS\]]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/34d9de58-b2b5-40b6-b970-f82d4603bdb5
/// [\[MS-RDPEFS\] Appendix A<1>]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/fd28bfd9-dae2-4a78-abe1-b4efa208b7aa#Appendix_A_1
#[derive(Debug)]
pub struct Rdpdr {
    /// The name of the computer that is running the client.
    ///
    /// Any directories shared will be displayed by File Explorer
    /// as "`<directory>` on `<computer_name>`".
    computer_name: String,
    capabilities: Capabilities,
    /// Pre-configured list of devices to announce to the server.
    ///
    /// All devices not of the type [`DeviceType::Filesystem`] must be declared here.
    device_list: Devices,
    device_types: Vec<(u32, DeviceType)>,
    drive_capability_configured: bool,
    client_id: Option<u32>,
    server_capabilities_received: bool,
    printer_capability_negotiated: bool,
    port_capability_negotiated: bool,
    client_id_confirmed: bool,
    /// Windows can send User Logged On before Client ID Confirm, for example when it
    /// re-announces the channel after logon; handle it once the client ID is confirmed.
    user_logged_on_pending: bool,
    post_logon_devices_announced: bool,
    pending_device_announcements: Vec<u32>,
    pending_drive_removals: Vec<u32>,
    manually_announced_device_ids: Vec<u32>,
    backend_active_drive_ids: Vec<u32>,
    active_device_ids: Vec<u32>,
    rejected_device_ids: Vec<u32>,
    printers: Vec<RedirectedPrinter>,
    printer_cache_store: Option<PrinterCacheStore>,
    backend: Option<Box<dyn RdpdrBackend>>,
}

/// A printer added with [`Rdpdr::with_redirected_printer`].
#[derive(Debug)]
struct RedirectedPrinter {
    printer: RdpdrPrinter,
    /// Name the server uses in cache-data messages; a rename event changes it.
    server_name: String,
    /// Driver in the current announcement, which the server's cached configuration belongs to.
    announced_driver: String,
}

#[derive(Clone)]
struct PrinterCacheStore(std::sync::Arc<dyn RdpdrPrinterCacheStore>);

impl core::fmt::Debug for PrinterCacheStore {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("PrinterCacheStore")
    }
}

impl_as_any!(Rdpdr);

impl Rdpdr {
    pub const NAME: ChannelName = ChannelName::from_static(b"rdpdr\0\0\0");

    /// Name of the dynamic virtual channel that carries the device redirection PDUs in place of the `rdpdr` static channel.
    ///
    /// Each DVC message carries one complete PDU, starting with its `RDPDR_HEADER`, so this processor runs on the channel
    /// unchanged, for example through `ironrdp_dvc::SvcOverDvc`.
    /// No capability announces the channel: the Windows App client omits the `rdpdr` static channel and listens on this one instead.
    /// See [`PROTOCOL.md`] for the observed client behavior.
    ///
    /// [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpdr/PROTOCOL.md
    // UNTESTED: that a server opens this channel when the client network data lacks `rdpdr`, without other configuration.
    pub const DVC_CHANNEL_NAME: &str = "RDPDR";

    /// Creates a new [`Rdpdr`].
    pub fn new(backend: Box<dyn RdpdrBackend>, computer_name: String) -> Self {
        Self {
            computer_name,
            capabilities: Capabilities::new(),
            device_list: Devices::new(),
            device_types: Vec::new(),
            drive_capability_configured: false,
            client_id: None,
            server_capabilities_received: false,
            printer_capability_negotiated: false,
            port_capability_negotiated: false,
            client_id_confirmed: false,
            user_logged_on_pending: false,
            post_logon_devices_announced: false,
            pending_device_announcements: Vec::new(),
            pending_drive_removals: Vec::new(),
            manually_announced_device_ids: Vec::new(),
            backend_active_drive_ids: Vec::new(),
            active_device_ids: Vec::new(),
            rejected_device_ids: Vec::new(),
            printers: Vec::new(),
            printer_cache_store: None,
            backend: Some(backend),
        }
    }

    #[must_use]
    pub fn with_smartcard(mut self, device_id: u32) -> Self {
        self.capabilities.add_smartcard();
        self.device_list.add_smartcard(device_id);
        self.device_types.push((device_id, DeviceType::Smartcard));
        self
    }

    /// Adds drive redirection capability.
    ///
    /// Callers may also include `initial_drives` to pre-configure the list of drives to announce to the server.
    /// Note that drives do not need to be pre-configured in order to be redirected, a new drive can be announced
    /// at any time during a session by calling [`Self::add_dynamic_drive`].
    #[must_use]
    pub fn with_drives(mut self, initial_drives: Option<Vec<(u32, String)>>) -> Self {
        self.enable_drive_capability();
        if let Some(initial_drives) = initial_drives {
            for (device_id, path) in initial_drives {
                self.device_list.add_drive(device_id, path);
                self.device_types.push((device_id, DeviceType::Filesystem));
            }
        }
        self
    }

    /// Returns whether this channel can accept dynamic filesystem devices.
    pub fn drive_hotplug_available(&self) -> bool {
        self.drive_capability_configured
    }

    /// Adds printer redirection capability and announces a single
    /// virtual printer under `device_id` with the user-visible name
    /// `print_name`.
    ///
    /// Uses [`DEFAULT_PRINTER_DRIVER_NAME`] as the PostScript driver and
    /// marks the device as the session's default printer — see
    /// [`pdu::efs::Devices::add_printer`] for the rationale. IRPs
    /// targeting this device are dispatched to
    /// [`RdpdrBackend::handle_printer_io_request`].
    #[must_use]
    pub fn with_printer(self, device_id: u32, print_name: String) -> Self {
        self.with_printer_driver(device_id, print_name, DEFAULT_PRINTER_DRIVER_NAME.to_owned())
    }

    /// Adds printer redirection capability with an explicit server-side
    /// printer driver name.
    ///
    /// Use this when the target host needs a driver other than
    /// [`DEFAULT_PRINTER_DRIVER_NAME`] for the redirected printer queue.
    #[must_use]
    pub fn with_printer_driver(mut self, device_id: u32, print_name: String, driver_name: String) -> Self {
        self = self.with_printer_driver_and_network(device_id, print_name, driver_name, true);
        self
    }

    /// Adds printer redirection capability with explicit driver and network-queue metadata.
    ///
    /// The printer is marked as the default printer unless another printer already is; see
    /// [`Self::with_redirected_printer`].
    #[must_use]
    pub fn with_printer_driver_and_network(
        self,
        device_id: u32,
        print_name: String,
        driver_name: String,
        network: bool,
    ) -> Self {
        self.with_redirected_printer(
            RdpdrPrinter::new(device_id, print_name, driver_name)
                .with_network(network)
                .with_default(true),
        )
    }

    /// Adds printer redirection capability and announces `printer` after the user logs on.
    ///
    /// The announcement carries the printer's default flag, network flag, and cached
    /// configuration. When a cache store is attached, its entry for the local queue name is
    /// applied with [`RdpdrPrinter::with_cache_entry`]. [MS-RDPEPC 2.2.2.1] allows one default printer, so
    /// the default flag is dropped from a printer added after another default printer. A printer
    /// is skipped with a warning when all `PRN1` to `PRN9999` port names are taken.
    ///
    /// [MS-RDPEPC 2.2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpepc/2057a02f-57d5-47db-9a32-e337ac3f50e9
    #[must_use]
    pub fn with_redirected_printer(mut self, mut printer: RdpdrPrinter) -> Self {
        if printer.is_default() && self.printers.iter().any(|existing| existing.printer.is_default()) {
            warn!(
                device_id = printer.device_id(),
                "Announcing printer without the default flag; another printer is already the default"
            );
            printer = printer.with_default(false);
        }
        let announced = self.announced_printer(&printer);
        if !self.device_list.add_printer_announce(
            printer.device_id(),
            printer_announce_flags(&printer),
            announced.driver_name(),
            announced.announced_name(),
            announced.cached_config_data(),
        ) {
            warn!(
                device_id = printer.device_id(),
                "Skipping printer; no PRN port number is left"
            );
            return self;
        }
        self.capabilities.add_printer();
        self.device_types.push((printer.device_id(), DeviceType::Print));
        self.printers.push(RedirectedPrinter {
            server_name: announced.announced_name().to_owned(),
            announced_driver: announced.driver_name().to_owned(),
            printer,
        });
        self
    }

    /// Adds port redirection capability and announces a serial or parallel port.
    ///
    /// Ports are only announced when the server advertises the port capability. Serial ports
    /// are announced at Client ID Confirm, after the smart cards and in their own PDU, and
    /// parallel ports after the remote user logs on, as mstsc does. IRPs targeting this device
    /// are dispatched to [`RdpdrBackend::handle_port_io_request`].
    #[must_use]
    pub fn with_port(mut self, port: RdpdrPort) -> Self {
        let (device_id, kind, name) = port.into_parts();
        self.capabilities.add_port();
        self.device_list.add_port(device_id, kind.device_type(), name);
        self.device_types.push((device_id, kind.device_type()));
        self
    }

    /// Persists `PAKID_PRN_CACHE_DATA` messages in `store` and replays its entries in printer
    /// announcements ([MS-RDPEPC 3.1.1.1]).
    ///
    /// Printers added before or after this call use the store. Entries are keyed by the local
    /// printer queue name.
    ///
    /// [MS-RDPEPC 3.1.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpepc/
    #[must_use]
    pub fn with_printer_cache_store(mut self, store: std::sync::Arc<dyn RdpdrPrinterCacheStore>) -> Self {
        self.printer_cache_store = Some(PrinterCacheStore(store));
        for index in 0..self.printers.len() {
            self.reencode_printer(index);
        }
        self
    }

    /// Returns `printer` with the cache store's entry for it applied.
    fn announced_printer(&self, printer: &RdpdrPrinter) -> RdpdrPrinter {
        let Some(store) = &self.printer_cache_store else {
            return printer.clone();
        };
        match store.0.load(printer.name()) {
            Ok(Some(entry)) => {
                debug!(
                    device_id = printer.device_id(),
                    cached_bytes = entry.config_data.len(),
                    "Applying cached printer configuration"
                );
                printer.clone().with_cache_entry(entry)
            }
            Ok(None) => printer.clone(),
            Err(error) => {
                warn!(%error, device_id = printer.device_id(), "Failed to load cached printer configuration");
                printer.clone()
            }
        }
    }

    /// Rebuilds the configured announcement of `self.printers[index]` from the current cache store.
    fn reencode_printer(&mut self, index: usize) {
        let printer = self.printers[index].printer.clone();
        let Some(port_number) = self
            .device_list
            .device(printer.device_id())
            .and_then(DeviceAnnounceHeader::printer_port_number)
        else {
            return;
        };
        let announced = self.announced_printer(&printer);
        let replaced = self
            .device_list
            .replace_device(DeviceAnnounceHeader::new_printer_announce(
                printer.device_id(),
                port_number,
                printer_announce_flags(&printer),
                announced.driver_name(),
                announced.announced_name(),
                announced.cached_config_data(),
            ));
        debug_assert!(replaced, "configured printer has an announcement");
        let redirected = &mut self.printers[index];
        redirected.server_name = announced.announced_name().to_owned();
        redirected.announced_driver = announced.driver_name().to_owned();
    }

    /// Builds a raw drive announcement for integrations that manage their own
    /// backend state and static-channel delivery.
    ///
    /// New integrations should use [`Self::add_dynamic_drive`] so activation,
    /// protocol sequencing, and channel delivery stay coordinated.
    ///
    /// When this configures drive redirection for the first time, call it before
    /// processing the server core capability request.
    pub fn add_drive(&mut self, device_id: u32, name: String) -> ClientDeviceListAnnounce {
        self.enable_drive_capability();
        self.device_list.add_drive(device_id, name.clone());
        self.device_types.push((device_id, DeviceType::Filesystem));
        self.pending_device_announcements.push(device_id);
        self.manually_announced_device_ids.push(device_id);
        ClientDeviceListAnnounce::new_drive(device_id, name)
    }

    /// Activates a filesystem device and, when allowed by the current sequence,
    /// announces it to the server.
    ///
    /// [MS-RDPEFS section 3.2.5.1.9] permits later announcements containing only previously unannounced devices.
    ///
    /// [MS-RDPEFS section 3.2.5.1.9]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/34d9de58-b2b5-40b6-b970-f82d4603bdb5
    pub fn add_dynamic_drive(&mut self, device_id: u32, name: String) -> PduResult<Vec<SvcMessage>> {
        if name.is_empty() || name.contains('\0') {
            return Err(pdu_other_err!("dynamic drive name must be nonempty and contain no NUL"));
        }
        if let Some((_, device_type)) = self.device_types.iter().find(|(id, _)| *id == device_id) {
            if *device_type != DeviceType::Filesystem {
                return Err(pdu_other_err!("dynamic drive uses an already-live device ID"));
            }
            if self.pending_drive_removals.contains(&device_id) {
                self.pending_drive_removals.retain(|id| *id != device_id);
                return Ok(Vec::new());
            }
            if self.rejected_device_ids.contains(&device_id) {
                self.unregister_drive(device_id)?;
            } else {
                return Ok(Vec::new());
            }
        }
        if !self.drive_capability_configured && self.server_capabilities_received {
            return Err(pdu_other_err!(
                "dynamic drives require capability configuration before server negotiation"
            ));
        }

        self.enable_drive_capability();
        self.backend
            .as_mut()
            .ok_or_else(|| pdu_other_err!("missing rdpdr backend"))?
            .add_drive(device_id)?;
        self.backend_active_drive_ids.push(device_id);
        self.device_list.add_drive(device_id, name.clone());
        self.device_types.push((device_id, DeviceType::Filesystem));

        if !self.post_logon_devices_announced {
            return Ok(Vec::new());
        }

        self.announce_devices(
            ClientDeviceListAnnounce::new_drive(device_id, name).device_list,
            vec![device_id],
        )
    }

    /// Releases a filesystem device and sends its removal after pending IRP
    /// cancellations have been returned by the backend.
    ///
    /// [MS-RDPEFS section 3.2.5.2.2] requires post-connect removal and invalidates later requests for that device ID.
    ///
    /// [MS-RDPEFS section 3.2.5.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/34d9de58-b2b5-40b6-b970-f82d4603bdb5
    pub fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        if !self
            .device_types
            .iter()
            .any(|(id, device_type)| *id == device_id && *device_type == DeviceType::Filesystem)
        {
            return Err(pdu_other_err!("device removal requires a filesystem device"));
        }
        if self.pending_device_announcements.contains(&device_id) {
            if !self.pending_drive_removals.contains(&device_id) {
                self.pending_drive_removals.push(device_id);
            }
            return Ok(Vec::new());
        }

        let was_active = self.active_device_ids.contains(&device_id);
        let mut messages = if self.backend_active_drive_ids.contains(&device_id) {
            self.backend
                .as_mut()
                .ok_or_else(|| pdu_other_err!("missing rdpdr backend"))?
                .remove_drive(device_id)?
        } else {
            Vec::new()
        };

        self.unregister_drive(device_id)?;

        if was_active {
            messages.push(SvcMessage::from(RdpdrPdu::ClientDeviceListRemove(
                ClientDeviceListRemove::remove_device(device_id),
            )));
        }

        Ok(messages)
    }

    fn unregister_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.device_list
            .remove_device(device_id)
            .ok_or_else(|| pdu_other_err!("device disappeared from the RDPDR device list"))?;
        self.device_types.retain(|(id, _)| *id != device_id);
        self.pending_device_announcements.retain(|id| *id != device_id);
        self.pending_drive_removals.retain(|id| *id != device_id);
        self.manually_announced_device_ids.retain(|id| *id != device_id);
        self.active_device_ids.retain(|id| *id != device_id);
        self.rejected_device_ids.retain(|id| *id != device_id);
        self.backend_active_drive_ids.retain(|id| *id != device_id);
        Ok(())
    }

    /// Builds a removal PDU for a non-filesystem or externally managed device.
    ///
    /// Filesystem devices managed through [`Self::add_dynamic_drive`] must use
    /// [`Self::remove_drive`] so the backend can cancel deferred IRPs before
    /// the removal PDU is sent.
    pub fn remove_device(&mut self, device_id: u32) -> Option<ClientDeviceListRemove> {
        let is_externally_managed_drive = self.manually_announced_device_ids.contains(&device_id);
        if self
            .device_types
            .iter()
            .any(|(id, device_type)| *id == device_id && *device_type == DeviceType::Filesystem)
            && !is_externally_managed_drive
        {
            warn!(
                device_id,
                "Ignoring raw filesystem device removal; use remove_drive instead"
            );
            return None;
        }

        let device_id = self.device_list.remove_device(device_id)?;
        if let Some(index) = self.device_types.iter().position(|(id, _)| *id == device_id) {
            self.device_types.remove(index);
        }
        self.pending_device_announcements.retain(|id| *id != device_id);
        self.pending_drive_removals.retain(|id| *id != device_id);
        self.manually_announced_device_ids.retain(|id| *id != device_id);
        self.active_device_ids.retain(|id| *id != device_id);
        self.rejected_device_ids.retain(|id| *id != device_id);
        self.backend_active_drive_ids.retain(|id| *id != device_id);
        Some(ClientDeviceListRemove::remove_device(device_id))
    }

    pub fn downcast_backend<T: RdpdrBackend>(&self) -> Option<&T> {
        self.backend.as_ref()?.as_any().downcast_ref::<T>()
    }

    pub fn downcast_backend_mut<T: RdpdrBackend>(&mut self) -> Option<&mut T> {
        self.backend.as_mut()?.as_any_mut().downcast_mut::<T>()
    }

    fn handle_server_announce(&mut self, req: VersionAndIdPdu) -> PduResult<Vec<SvcMessage>> {
        for device_id in core::mem::take(&mut self.pending_drive_removals) {
            self.unregister_drive(device_id)?;
        }
        let configured_drive_ids = self
            .device_list
            .clone_inner()
            .into_iter()
            .zip(self.device_types.iter().copied())
            .filter_map(|(device, (device_id, _))| {
                (device.device_type() == DeviceType::Filesystem).then_some(device_id)
            })
            .collect::<Vec<_>>();
        {
            let backend = self
                .backend
                .as_mut()
                .ok_or_else(|| pdu_other_err!("missing rdpdr backend"))?;
            backend.reset()?;
            for device_id in &configured_drive_ids {
                backend.restore_drive(*device_id)?;
            }
        }
        self.backend_active_drive_ids = configured_drive_ids;

        self.server_capabilities_received = false;
        self.printer_capability_negotiated = false;
        self.port_capability_negotiated = false;
        self.client_id_confirmed = false;
        self.user_logged_on_pending = false;
        self.post_logon_devices_announced = false;
        self.pending_device_announcements.clear();
        self.manually_announced_device_ids.clear();
        self.active_device_ids.clear();
        self.rejected_device_ids.clear();
        // Cache events may have changed the store since the last announcement.
        for index in 0..self.printers.len() {
            self.reencode_printer(index);
        }

        let client_id = if req.version_minor < VERSION_MINOR_12 {
            let mut bytes = [0; size_of::<u32>()];
            getrandom::fill(&mut bytes)
                .map_err(|err| pdu_other_err!("generating rdpdr legacy client id", source: err))?;
            u32::from_le_bytes(bytes)
        } else {
            req.client_id
        };
        self.client_id = Some(client_id);
        let client_announce_reply = RdpdrPdu::VersionAndIdPdu(
            VersionAndIdPdu::new_client_announce_reply_with_legacy_client_id(req, client_id)
                .map_err(|e| decode_err!(e))?,
        );
        trace!("sending {:?}", client_announce_reply);

        let client_name_request = RdpdrPdu::ClientNameRequest(ClientNameRequest::new(
            self.computer_name.clone(),
            ClientNameRequestUnicodeFlag::Unicode,
        ));
        trace!("sending {:?}", client_name_request);

        Ok(vec![
            SvcMessage::from(client_announce_reply),
            SvcMessage::from(client_name_request),
        ])
    }

    fn handle_server_capability(&mut self, req: CoreCapability) -> PduResult<Vec<SvcMessage>> {
        if self.server_capabilities_received {
            return Err(pdu_other_err!("received duplicate RDPDR server capability request"));
        }

        self.server_capabilities_received = true;
        self.printer_capability_negotiated = req.supports_printer();
        self.port_capability_negotiated = req.supports_port();
        let client_capability_response =
            RdpdrPdu::CoreCapability(CoreCapability::new_response(self.capabilities.clone_supported_by(&req)));
        trace!("sending {:?}", client_capability_response);
        Ok(vec![SvcMessage::from(client_capability_response)])
    }

    fn handle_client_id_confirm(&mut self, req: VersionAndIdPdu) -> PduResult<Vec<SvcMessage>> {
        let expected_client_id = self
            .client_id
            .ok_or_else(|| pdu_other_err!("received RDPDR client ID confirm before server announce"))?;
        if expected_client_id != req.client_id {
            return Err(pdu_other_err!(
                "received RDPDR client ID confirm for an unexpected client ID"
            ));
        }
        if self.client_id_confirmed {
            return Err(pdu_other_err!("received duplicate RDPDR client ID confirm"));
        }

        let announce_all_devices = req.version_minor == VERSION_MINOR_RDP51;
        let (device_list, device_ids): (Vec<_>, Vec<_>) = self
            .device_list
            .clone_inner()
            .into_iter()
            .zip(self.device_types.iter().copied())
            .filter(|(device, (device_id, _))| {
                !self.manually_announced_device_ids.contains(device_id)
                    && self.device_capability_negotiated(device)
                    && (announce_all_devices || Self::is_pre_logon_device(device))
            })
            .map(|(device, (device_id, _))| (device, device_id))
            .unzip();

        // Like mstsc, serial ports follow the smart cards in a Device List Announce of their own.
        let (serial, other): (Vec<_>, Vec<_>) = device_list
            .into_iter()
            .zip(device_ids)
            .partition(|(device, _)| !announce_all_devices && device.device_type() == DeviceType::Serial);
        let mut messages = self.announce_batches([other, serial])?;
        if messages.is_empty() {
            // MS-RDPEFS 3.1.3 requires an initial device list even when none are ready.
            messages = self.announce_devices(Vec::new(), Vec::new())?;
        }

        self.client_id_confirmed = true;
        self.post_logon_devices_announced = announce_all_devices;
        if core::mem::take(&mut self.user_logged_on_pending) {
            messages.extend(self.handle_user_logged_on()?);
        }
        Ok(messages)
    }

    fn announce_post_logon_devices(&mut self) -> PduResult<Vec<SvcMessage>> {
        if self.post_logon_devices_announced {
            return Ok(Vec::new());
        }

        self.post_logon_devices_announced = true;

        let (device_list, device_ids): (Vec<_>, Vec<_>) = self
            .device_list
            .clone_inner()
            .into_iter()
            .zip(self.device_types.iter().copied())
            .filter(|(device, (device_id, _))| {
                !self.manually_announced_device_ids.contains(device_id)
                    && self.device_capability_negotiated(device)
                    // A pre-logon device is announced here when Client ID Confirm came before
                    // the server capability that enables it, as mstsc does for serial ports.
                    && (!Self::is_pre_logon_device(device) || !self.device_announced(*device_id))
            })
            .map(|(device, (device_id, _))| (device, device_id))
            .unzip();

        // Late pre-logon devices go in their own announce, ahead of the post-logon batch.
        let (pre_logon, post_logon): (Vec<_>, Vec<_>) = device_list
            .into_iter()
            .zip(device_ids)
            .partition(|(device, _)| Self::is_pre_logon_device(device));
        self.announce_batches([pre_logon, post_logon])
    }

    /// Announces each nonempty batch in a Device List Announce of its own, in order.
    fn announce_batches(&mut self, batches: [Vec<(DeviceAnnounceHeader, u32)>; 2]) -> PduResult<Vec<SvcMessage>> {
        let mut messages = Vec::new();
        for batch in batches {
            if !batch.is_empty() {
                let (device_list, device_ids) = batch.into_iter().unzip();
                messages.extend(self.announce_devices(device_list, device_ids)?);
            }
        }
        Ok(messages)
    }

    /// Whether the device was announced in the current initialization sequence.
    fn device_announced(&self, device_id: u32) -> bool {
        self.pending_device_announcements.contains(&device_id)
            || self.active_device_ids.contains(&device_id)
            || self.rejected_device_ids.contains(&device_id)
    }

    /// Printers and ports are only announced when the server advertised their capability set.
    fn device_capability_negotiated(&self, device: &DeviceAnnounceHeader) -> bool {
        match device.device_type() {
            DeviceType::Print => self.printer_capability_negotiated,
            DeviceType::Serial | DeviceType::Parallel => self.port_capability_negotiated,
            DeviceType::Filesystem | DeviceType::Smartcard => true,
        }
    }

    /// Smart cards and serial ports are announced before logon, as mstsc does. Parallel ports
    /// go with drives and printers once the user has logged on.
    fn is_pre_logon_device(device: &DeviceAnnounceHeader) -> bool {
        matches!(device.device_type(), DeviceType::Smartcard | DeviceType::Serial)
    }

    fn enable_drive_capability(&mut self) {
        if !self.drive_capability_configured {
            self.capabilities.add_drive();
            if self
                .backend
                .as_ref()
                .is_some_and(|backend| backend.supports_drive_security())
            {
                self.capabilities.add_drive_security();
            }
            self.drive_capability_configured = true;
        }
    }

    fn announce_devices(
        &mut self,
        device_list: Vec<DeviceAnnounceHeader>,
        device_ids: Vec<u32>,
    ) -> PduResult<Vec<SvcMessage>> {
        if device_list.len() != device_ids.len() {
            return Err(pdu_other_err!(
                "device announcement does not match the configured RDPDR device list"
            ));
        }
        for (index, device_id) in device_ids.iter().enumerate() {
            if self.pending_device_announcements.contains(device_id)
                || device_ids[..index].iter().any(|previous| previous == device_id)
            {
                return Err(pdu_other_err!(
                    "device was announced more than once before server acknowledgement"
                ));
            }
        }
        self.pending_device_announcements.extend(device_ids);
        let res = RdpdrPdu::ClientDeviceListAnnounce(ClientDeviceListAnnounce { device_list });
        trace!("sending {:?}", res);
        Ok(vec![SvcMessage::from(res)])
    }

    fn handle_server_device_announce_response(
        &mut self,
        pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<Vec<SvcMessage>> {
        if !self.pending_device_announcements.contains(&pdu.device_id) {
            return Err(pdu_other_err!(
                "server responded to a device that is not awaiting RDPDR acknowledgement"
            ));
        }

        let device_id = pdu.device_id;
        let device_type = self
            .device_list
            .for_device_type(device_id)
            .map_err(|e| decode_err!(e))?;
        let accepted = pdu.result_code == NtStatus::SUCCESS;
        self.backend
            .as_mut()
            .ok_or_else(|| pdu_other_err!("missing rdpdr backend"))?
            .handle_server_device_announce_response(pdu)?;

        if accepted {
            self.pending_device_announcements.retain(|id| *id != device_id);
            if !self.active_device_ids.contains(&device_id) {
                self.active_device_ids.push(device_id);
            }
            self.rejected_device_ids.retain(|id| *id != device_id);
            if self.pending_drive_removals.contains(&device_id) {
                return self.remove_drive(device_id);
            }
            return Ok(Vec::new());
        }

        let mut messages = if self.backend_active_drive_ids.contains(&device_id) {
            self.backend
                .as_mut()
                .ok_or_else(|| pdu_other_err!("missing rdpdr backend"))?
                .remove_drive(device_id)?
        } else {
            Vec::new()
        };
        self.backend_active_drive_ids.retain(|id| *id != device_id);
        self.pending_device_announcements.retain(|id| *id != device_id);
        let removal_requested = self.pending_drive_removals.contains(&device_id);
        self.pending_drive_removals.retain(|id| *id != device_id);
        if !self.rejected_device_ids.contains(&device_id) {
            self.rejected_device_ids.push(device_id);
        }
        self.active_device_ids.retain(|id| *id != device_id);
        if removal_requested {
            self.unregister_drive(device_id)?;
        }

        if device_type == DeviceType::Filesystem {
            let removal = SvcMessage::from(RdpdrPdu::ClientDeviceListRemove(ClientDeviceListRemove::remove_device(
                device_id,
            )));
            let backend = self
                .backend
                .as_mut()
                .ok_or_else(|| pdu_other_err!("missing rdpdr backend"))?;
            messages.extend(backend.queue_rejected_drive_removal(device_id, removal));
        }
        Ok(messages)
    }

    /// Whether the server may send IRPs for `device_id`: it was announced and not rejected.
    ///
    /// A device awaiting its announcement response counts as announced. Windows can send the first
    /// IRP for a device just before the response accepting it, and an unanswered IRP stalls the
    /// server for about 30 seconds. A later rejection removes the drive from the backend, which
    /// cancels its pending IRPs, and a port backend releases a rejected port's files when it sees
    /// the response; printer creates still wait for acceptance, because a rejected printer's job
    /// would not be released. FreeRDP likewise serves every announced device until
    /// rejected.
    fn device_is_announced(&self, device_id: u32) -> bool {
        self.active_device_ids.contains(&device_id) || self.pending_device_announcements.contains(&device_id)
    }

    fn handle_user_logged_on(&mut self) -> PduResult<Vec<SvcMessage>> {
        if !self.client_id_confirmed {
            debug!("Deferring RDPDR user logged on until the client ID is confirmed");
            self.user_logged_on_pending = true;
            return Ok(Vec::new());
        }

        let mut backend = self.backend.take().expect("missing rdpdr backend");
        let res = backend.handle_user_logged_on(self);
        self.backend = Some(backend);
        let mut messages = res?;
        messages.extend(self.announce_post_logon_devices()?);
        trace!("sending {:?}", messages);
        Ok(messages)
    }

    /// Drains filesystem IRP completions produced by the backend.
    pub fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
        self.backend
            .as_mut()
            .ok_or_else(|| pdu_other_err!("missing rdpdr backend"))?
            .poll_deferred_messages()
    }

    fn handle_device_io_request(
        &mut self,
        dev_io_req: DeviceIoRequest,
        src: &mut ReadCursor<'_>,
    ) -> PduResult<Vec<SvcMessage>> {
        let Ok(device_type) = self.device_list.for_device_type(dev_io_req.device_id) else {
            // > If a request is received that contains a DeviceId field that was not announced by the client or has
            // > been removed, the request SHOULD be ignored by the implementation.
            // source: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/9925f2e4-8d5a-4777-a41a-7ba6ef6e8bff
            return Ok(vec![]);
        };

        match device_type {
            DeviceType::Smartcard => {
                let req =
                    DeviceControlRequest::<ScardIoCtlCode>::decode(dev_io_req, src).map_err(|e| decode_err!(e))?;
                let call = ScardCall::decode(req.io_control_code, src).map_err(|e| decode_err!(e))?;

                debug!(?req);
                debug!(?req.io_control_code, ?call);

                self.backend
                    .as_mut()
                    .ok_or_else(|| pdu_other_err!("missing rdpdr backend"))?
                    .handle_scard_call(req, call)
            }
            DeviceType::Filesystem => {
                if self.rejected_device_ids.contains(&dev_io_req.device_id) {
                    warn!(
                        device_id = dev_io_req.device_id,
                        file_id = dev_io_req.file_id,
                        completion_id = dev_io_req.completion_id,
                        "Ignoring filesystem IRP for a rejected device"
                    );
                    return Ok(Vec::new());
                }
                if !self.device_is_announced(dev_io_req.device_id) {
                    warn!(
                        device_id = dev_io_req.device_id,
                        file_id = dev_io_req.file_id,
                        completion_id = dev_io_req.completion_id,
                        "Ignoring filesystem IRP for a device that was not announced"
                    );
                    return Ok(Vec::new());
                }
                if dev_io_req.major_function == MajorFunction::DeviceControl {
                    let req = DeviceControlRequest::<AnyIoCtlCode>::decode_with_input_buffer(dev_io_req, src)
                        .map_err(|e| decode_err!(e))?;
                    if !src.is_empty() {
                        return Err(pdu_other_err!(
                            "received filesystem device-control IRP with trailing RDPDR data"
                        ));
                    }

                    debug!(?req, "Dispatching filesystem device-control IRP");
                    return self
                        .backend
                        .as_mut()
                        .ok_or_else(|| pdu_other_err!("missing rdpdr backend"))?
                        .handle_drive_device_control(req);
                }
                if dev_io_req.major_function == MajorFunction::Close {
                    const CLOSE_REQUEST_PADDING_SIZE: usize = 32;

                    if src.len() < CLOSE_REQUEST_PADDING_SIZE {
                        return Err(pdu_other_err!("received truncated filesystem close IRP"));
                    }
                    src.advance(CLOSE_REQUEST_PADDING_SIZE);
                }
                let device_id = dev_io_req.device_id;
                let req = ServerDriveIoRequest::decode_or_unsupported(dev_io_req, src).map_err(|e| decode_err!(e))?;
                // Directory control requests with an undescribed minor function have no defined body,
                // so their decoding consumes everything and this check never rejects them.
                if !src.is_empty() {
                    return Err(pdu_other_err!("received filesystem IRP with trailing RDPDR data"));
                }
                let req = match req {
                    Ok(req) => req,
                    Err(unsupported) => {
                        let response = Self::unsupported_drive_io_response(unsupported);
                        return Ok(match &mut self.backend {
                            Some(backend) => backend.queue_drive_rejection(device_id, response),
                            None => vec![response],
                        });
                    }
                };

                debug!(?req);

                Ok(self
                    .backend
                    .as_mut()
                    .ok_or_else(|| pdu_other_err!("missing rdpdr backend"))?
                    .handle_drive_io_request(req)?)
            }
            DeviceType::Print => {
                if self.rejected_device_ids.contains(&dev_io_req.device_id) {
                    warn!(
                        device_id = dev_io_req.device_id,
                        file_id = dev_io_req.file_id,
                        completion_id = dev_io_req.completion_id,
                        "Ignoring printer IRP for a rejected device"
                    );
                    return Ok(Vec::new());
                }
                if !self.device_is_announced(dev_io_req.device_id) {
                    warn!(
                        device_id = dev_io_req.device_id,
                        file_id = dev_io_req.file_id,
                        completion_id = dev_io_req.completion_id,
                        "Ignoring printer IRP for a device that was not announced"
                    );
                    return Ok(Vec::new());
                }
                // A printer create starts a native print job, which a later rejection would leave
                // allocated because the rejected device's close is ignored. Fail it until the
                // server accepts the printer.
                if dev_io_req.major_function == MajorFunction::Create
                    && !self.active_device_ids.contains(&dev_io_req.device_id)
                {
                    debug!(
                        device_id = dev_io_req.device_id,
                        completion_id = dev_io_req.completion_id,
                        "Failing printer create before the announcement response"
                    );
                    return Ok(vec![Self::create_rejection(dev_io_req, NtStatus::UNSUCCESSFUL)]);
                }

                match dev_io_req.major_function {
                    MajorFunction::DeviceControl => {
                        let req = DeviceControlRequest::<AnyIoCtlCode>::decode_with_input_buffer(dev_io_req, src)
                            .map_err(|e| decode_err!(e))?;
                        if !src.is_empty() {
                            return Err(pdu_other_err!(
                                "received printer device-control IRP with trailing RDPDR data"
                            ));
                        }
                        debug!(?req, "Completing printer device-control IRP");

                        Ok(vec![SvcMessage::from(RdpdrPdu::DeviceControlResponse(
                            DeviceControlResponse::new(req.request, NtStatus::SUCCESS, None),
                        ))])
                    }
                    MajorFunction::Create | MajorFunction::Write | MajorFunction::Close => {
                        if dev_io_req.major_function == MajorFunction::Create && src.len() >= 32 {
                            let path_length =
                                u32::from_le_bytes(src.remaining()[28..32].try_into().expect("four-byte path length"));
                            if path_length != 0 {
                                return Ok(vec![Self::create_rejection(dev_io_req, NtStatus::INVALID_PARAMETER)]);
                            }
                        }
                        if dev_io_req.major_function == MajorFunction::Write && src.len() >= 4 {
                            let write_length =
                                u32::from_le_bytes(src.remaining()[..4].try_into().expect("four-byte write length"));
                            if write_length > MAX_PRINTER_WRITE_BYTES {
                                return self
                                    .backend
                                    .as_mut()
                                    .ok_or_else(|| pdu_other_err!("missing rdpdr backend"))?
                                    .reject_printer_write(dev_io_req);
                            }
                        }
                        if dev_io_req.major_function == MajorFunction::Close {
                            const CLOSE_REQUEST_PADDING_SIZE: usize = 32;

                            if src.len() < CLOSE_REQUEST_PADDING_SIZE {
                                return Err(pdu_other_err!("received truncated printer close IRP"));
                            }
                            src.advance(CLOSE_REQUEST_PADDING_SIZE);
                        }
                        let req = PrinterIoRequest::decode(dev_io_req, src).map_err(|e| decode_err!(e))?;
                        if !src.is_empty() {
                            return Err(pdu_other_err!("received printer IRP with trailing RDPDR data"));
                        }
                        debug!(?req, "Dispatching printer IRP to backend");
                        self.backend
                            .as_mut()
                            .ok_or_else(|| pdu_other_err!("missing rdpdr backend"))?
                            .handle_printer_io_request(req)
                    }
                    _ => {
                        debug!(
                            major = ?dev_io_req.major_function,
                            minor = ?dev_io_req.minor_function,
                            file_id = dev_io_req.file_id,
                            completion_id = dev_io_req.completion_id,
                            "Completing unsupported printer IRP"
                        );

                        Ok(vec![Self::unsupported_printer_io_response(dev_io_req)])
                    }
                }
            }
            DeviceType::Serial | DeviceType::Parallel => self.handle_port_io_request(dev_io_req, src),
        }
    }

    fn handle_port_io_request(
        &mut self,
        dev_io_req: DeviceIoRequest,
        src: &mut ReadCursor<'_>,
    ) -> PduResult<Vec<SvcMessage>> {
        if self.rejected_device_ids.contains(&dev_io_req.device_id) {
            warn!(
                device_id = dev_io_req.device_id,
                file_id = dev_io_req.file_id,
                completion_id = dev_io_req.completion_id,
                "Ignoring port IRP for a rejected device"
            );
            return Ok(Vec::new());
        }
        if !self.device_is_announced(dev_io_req.device_id) {
            warn!(
                device_id = dev_io_req.device_id,
                file_id = dev_io_req.file_id,
                completion_id = dev_io_req.completion_id,
                "Ignoring port IRP for a device that was not announced"
            );
            return Ok(Vec::new());
        }

        let req = PortIoRequest::decode_or_unsupported(dev_io_req, src).map_err(|e| decode_err!(e))?;
        if !src.is_empty() {
            return Err(pdu_other_err!("received port IRP with trailing RDPDR data"));
        }
        let req = match req {
            Ok(req) => req,
            Err(rejection) if rejection.device_io_request.major_function == MajorFunction::Create => {
                return Ok(vec![Self::create_rejection(
                    rejection.device_io_request,
                    rejection.io_status,
                )]);
            }
            Err(rejection) => {
                // MS-RDPESP only describes create, close, read, write and device control for
                // ports. Other requests are completed instead of tearing down the channel.
                debug!(
                    major = ?rejection.device_io_request.major_function,
                    device_id = rejection.device_io_request.device_id,
                    completion_id = rejection.device_io_request.completion_id,
                    status = ?rejection.io_status,
                    "Completing rejected port IRP"
                );
                return Ok(vec![SvcMessage::from(DeviceIoCompletion::Padded(
                    DeviceIoResponse::new(rejection.device_io_request, rejection.io_status),
                ))]);
            }
        };

        if let PortIoRequest::DeviceControl(control) = &req {
            debug!(
                ioctl = ?control.request.io_control_code,
                input_buffer_length = control.input_buffer.len(),
                output_buffer_length = control.request.output_buffer_length,
                "Dispatching port device-control IRP"
            );
        } else {
            debug!(?req, "Dispatching port IRP");
        }

        self.backend
            .as_mut()
            .ok_or_else(|| pdu_other_err!("missing rdpdr backend"))?
            .handle_port_io_request(req)
    }

    fn create_rejection(request: DeviceIoRequest, status: NtStatus) -> SvcMessage {
        SvcMessage::from(RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
            device_io_reply: DeviceIoResponse::new(request, status),
            file_id: 0,
            information: Information::empty(),
        }))
    }

    /// Completes a filesystem IRP that is well-formed but asks for a function or information class
    /// this client does not implement, so that the server receives a failure status instead of the
    /// whole channel being torn down.
    ///
    /// MS-RDPEFS 3.1.5.2 says an unrecognized field value SHOULD terminate the channel, and an
    /// information class outside a request's table is one. Like FreeRDP, such requests are completed
    /// with STATUS_NOT_SUPPORTED instead, which keeps the session alive.
    fn unsupported_drive_io_response(req: UnsupportedDriveIoRequest) -> SvcMessage {
        let not_supported = |device_io_request| DeviceIoResponse::new(device_io_request, NtStatus::NOT_SUPPORTED);

        let message = match req {
            UnsupportedDriveIoRequest::InvalidCreatePath(request) => {
                Self::create_rejection(request, NtStatus::OBJECT_NAME_INVALID)
            }
            UnsupportedDriveIoRequest::SetVolumeInformation {
                device_io_request,
                length,
            } => SvcMessage::from(DeviceIoCompletion::SetVolumeInformation(
                ClientDriveSetVolumeInformationResponse {
                    device_io_reply: not_supported(device_io_request),
                    length,
                },
            )),
            UnsupportedDriveIoRequest::SetInformation {
                device_io_request,
                length,
            } => SvcMessage::from(RdpdrPdu::ClientDriveSetInformationResponse(
                ClientDriveSetInformationResponse {
                    device_io_reply: not_supported(device_io_request),
                    length,
                },
            )),
            UnsupportedDriveIoRequest::QueryVolumeInformation(device_io_request) => SvcMessage::from(
                RdpdrPdu::ClientDriveQueryVolumeInformationResponse(ClientDriveQueryVolumeInformationResponse {
                    device_io_reply: not_supported(device_io_request),
                    buffer: None,
                }),
            ),
            UnsupportedDriveIoRequest::QueryDirectory(device_io_request, status) => SvcMessage::from(
                RdpdrPdu::ClientDriveQueryDirectoryResponse(ClientDriveQueryDirectoryResponse {
                    device_io_reply: DeviceIoResponse::new(device_io_request, status),
                    buffer: None,
                }),
            ),
            // > If the request contains MajorFunction or MinorFunction fields that are not described by this
            // > protocol, the request SHOULD be completed with a Device I/O Response message that has the
            // > IoStatus field set to STATUS_UNSUCCESSFUL.
            // source: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/9925f2e4-8d5a-4777-a41a-7ba6ef6e8bff
            UnsupportedDriveIoRequest::DirectoryControl(device_io_request) => SvcMessage::from(
                DeviceIoCompletion::Bare(DeviceIoResponse::new(device_io_request, NtStatus::UNSUCCESSFUL)),
            ),
        };
        debug!(?message, "Completing unsupported filesystem IRP");

        message
    }

    /// Completes a Device I/O Request whose MajorFunction this crate does not know, for a device
    /// that is announced and not rejected; for any other device it is ignored like other requests.
    fn handle_unknown_major_function(&self, req: UnknownMajorFunctionRequest) -> Vec<SvcMessage> {
        if self.device_list.for_device_type(req.device_id).is_err()
            || self.rejected_device_ids.contains(&req.device_id)
            || !self.device_is_announced(req.device_id)
        {
            warn!(
                device_id = req.device_id,
                completion_id = req.completion_id,
                major_function = format_args!("{:#010x}", req.major_function),
                "Ignoring IRP with an unknown MajorFunction for a device that is not served"
            );
            return Vec::new();
        }
        debug!(
            device_id = req.device_id,
            completion_id = req.completion_id,
            major_function = format_args!("{:#010x}", req.major_function),
            "Completing IRP with an unknown MajorFunction"
        );

        // > If the request contains MajorFunction or MinorFunction fields that are not described by this
        // > protocol, the request SHOULD be completed with a Device I/O Response message that has the
        // > IoStatus field set to STATUS_UNSUCCESSFUL.
        // source: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/9925f2e4-8d5a-4777-a41a-7ba6ef6e8bff
        vec![SvcMessage::from(DeviceIoCompletion::Bare(DeviceIoResponse {
            device_id: req.device_id,
            completion_id: req.completion_id,
            io_status: NtStatus::UNSUCCESSFUL,
        }))]
    }

    /// Persists a `PAKID_PRN_CACHE_DATA` message ([MS-RDPEPC 3.2.5.1.3] to 3.2.5.1.6).
    ///
    /// Entries are keyed by the local queue name and record the name the server gave the
    /// printer, which the next announcement uses. For a rename event, that recorded name is the
    /// client's redirected printer queue: the local Windows queue keeps its name, so a server
    /// cannot rename printers on the client machine. Store failures and oversized blobs are
    /// logged; they never close the channel.
    ///
    /// [MS-RDPEPC 3.2.5.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpepc/
    fn handle_printer_cache_data(&mut self, pdu: PrinterCacheData) {
        let Some(store) = self.printer_cache_store.clone() else {
            debug!("Ignoring printer cache data without a cache store");
            return;
        };
        // Client policy: skip an unusable identity without disrupting other devices on this channel.
        // A lossy name can alias another queue, and an empty name can replace a queue matched by port.
        let Some(server_name) = cache_name(pdu.printer_name()).filter(|name| !name.is_empty()) else {
            warn!("Ignoring printer cache data with an invalid queue name");
            return;
        };
        // An add event names the queue a user created on the redirected port, which may differ
        // from the announced printer name (MS-RDPEPC 3.2.5.1.3), so it also matches by port.
        let port_dos_name = match &pdu {
            PrinterCacheData::Add(add) => Some(add.port_dos_name.as_str()),
            _ => None,
        };
        let Some(index) = self
            .printers
            .iter()
            .position(|redirected| redirected.server_name == server_name)
            .or_else(|| {
                let port_dos_name = port_dos_name?;
                self.printers.iter().position(|redirected| {
                    self.device_list
                        .device(redirected.printer.device_id())
                        .is_some_and(|device| device.preferred_dos_name().eq_ignore_ascii_case(port_dos_name))
                })
            })
        else {
            warn!(
                printer = %server_name,
                "Ignoring printer cache data for a printer this client did not announce"
            );
            return;
        };
        let redirected = &mut self.printers[index];
        let printer_name = redirected.printer.name().to_owned();
        // The server name to record; the local queue name needs no record.
        let recorded_name = |server_name: &str| (server_name != printer_name).then(|| server_name.to_owned());

        let result = match &pdu {
            PrinterCacheData::Add(pdu) if pdu.config_data.len() <= MAX_PRINTER_CACHE_DATA_BYTES => {
                let Some(driver_name) = cache_name(&pdu.driver_name) else {
                    warn!(printer = %server_name, "Ignoring printer cache data with an invalid driver name");
                    return;
                };
                let driver_name = (!driver_name.is_empty()).then(|| driver_name.into_owned());
                // The server queue now uses the manually installed driver and name, so later
                // messages refer to it, and the next connection announces it (MS-RDPEPC 3.2.5.1.3).
                if let Some(driver_name) = &driver_name {
                    redirected.announced_driver.clone_from(driver_name);
                }
                server_name.as_ref().clone_into(&mut redirected.server_name);
                store.0.save(
                    &printer_name,
                    &RdpdrPrinterCacheEntry {
                        printer_name: recorded_name(&server_name),
                        config_driver_name: Some(
                            driver_name
                                .clone()
                                .unwrap_or_else(|| redirected.announced_driver.clone()),
                        ),
                        driver_name,
                        config_data: pdu.config_data.clone(),
                    },
                )
            }
            PrinterCacheData::Update(pdu) if pdu.config_data.len() <= MAX_PRINTER_CACHE_DATA_BYTES => {
                store.0.load(&printer_name).and_then(|entry| {
                    let mut entry = entry.unwrap_or_default();
                    // A driver saved from an add event that the session no longer announces (an
                    // explicit override, for example) would pair the new configuration with the
                    // wrong driver on the next connection.
                    if entry
                        .driver_name
                        .as_ref()
                        .is_some_and(|driver_name| *driver_name != redirected.announced_driver)
                    {
                        entry.driver_name = None;
                    }
                    entry.printer_name = recorded_name(&redirected.server_name);
                    entry.config_data.clone_from(&pdu.config_data);
                    entry.config_driver_name = Some(redirected.announced_driver.clone());
                    store.0.save(&printer_name, &entry)
                })
            }
            PrinterCacheData::Add(_) | PrinterCacheData::Update(_) => {
                warn!(
                    printer = %server_name,
                    limit = MAX_PRINTER_CACHE_DATA_BYTES,
                    "Ignoring oversized printer cache data"
                );
                return;
            }
            PrinterCacheData::Delete(_) => store.0.delete(&printer_name),
            PrinterCacheData::Rename(pdu) => {
                let Some(new_name) = cache_name(&pdu.new_printer_name).filter(|name| !name.is_empty()) else {
                    warn!(printer = %server_name, "Ignoring a rename to an invalid printer name");
                    return;
                };
                new_name.as_ref().clone_into(&mut redirected.server_name);
                store.0.load(&printer_name).and_then(|entry| {
                    let mut entry = entry.unwrap_or_default();
                    entry.printer_name = recorded_name(&new_name);
                    store.0.save(&printer_name, &entry)
                })
            }
        };
        return match result {
            Ok(()) => debug!(printer = %server_name, "Updated printer cache data"),
            Err(error) => warn!(%error, printer = %server_name, "Failed to update printer cache data"),
        };

        fn cache_name(name: &ironrdp_str::unframed::UnframedString) -> Option<std::borrow::Cow<'_, str>> {
            name.to_native().ok().filter(|name| !name.contains('\0'))
        }
    }

    fn unsupported_printer_io_response(device_io_request: DeviceIoRequest) -> SvcMessage {
        SvcMessage::from(RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
            device_io_response: DeviceIoResponse::new(device_io_request, NtStatus::NOT_SUPPORTED),
        }))
    }
}

fn printer_announce_flags(printer: &RdpdrPrinter) -> u32 {
    let mut flags = 0;
    if printer.is_default() {
        flags |= pdu::efs::RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER;
    }
    if printer.network() {
        flags |= pdu::efs::RDPDR_PRINTER_ANNOUNCE_FLAG_NETWORKPRINTER;
    }
    if printer.xps() {
        flags |= pdu::efs::RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT;
    }
    flags
}

impl SvcProcessor for Rdpdr {
    fn channel_name(&self) -> ChannelName {
        Self::NAME
    }

    fn max_message_size(&self) -> Option<usize> {
        if self
            .device_types
            .iter()
            .any(|(_, device_type)| *device_type != DeviceType::Filesystem)
        {
            return None;
        }
        self.backend.as_ref()?.max_filesystem_message_size()
    }

    fn compression_condition(&self) -> CompressionCondition {
        CompressionCondition::WhenRdpDataIsCompressed
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let mut src = ReadCursor::new(payload);
        let header = SharedHeader::decode(&mut src).map_err(|e| decode_err!(e))?;
        match header.packet_id {
            // A malformed message fails the channel, as for other RDPDR packets (MS-RDPEFS 3.1.5.2).
            PacketId::PrnCacheData => {
                let pdu = PrinterCacheData::decode_body(&mut src).map_err(|e| decode_err!(e))?;
                self.handle_printer_cache_data(pdu);
                return Ok(vec![]);
            }
            PacketId::PrnUsingXps => {
                // [MS-RDPEPC 3.2.5.1.2] Only printers announced with XPSFORMAT can be switched to XPS mode.
                let pdu = PrinterUsingXps::decode_body(&mut src).map_err(|e| decode_err!(e))?;
                let announced_with_xps = self
                    .printers
                    .iter()
                    .any(|redirected| redirected.printer.device_id() == pdu.printer_id && redirected.printer.xps());
                if !announced_with_xps {
                    warn!(
                        printer_id = pdu.printer_id,
                        "Ignoring XPS mode request for a printer announced without XPS support"
                    );
                    return Ok(vec![]);
                }
                debug!(printer_id = pdu.printer_id, "Server switched the printer to XPS mode");
                if let Some(backend) = self.backend.as_mut() {
                    backend.handle_printer_using_xps(pdu.printer_id)?;
                }
                return Ok(vec![]);
            }
            // [MS-RDPEFS] 3.1.5.2: a MajorFunction this crate does not know is completed, not a decode
            // error that would end the session.
            PacketId::CoreDeviceIoRequest => {
                let req = DeviceIoRequest::decode_or_unknown(&mut src).map_err(|e| decode_err!(e))?;
                return match req {
                    Ok(req) => {
                        debug!(?req, "Received DeviceIoRequest");
                        self.handle_device_io_request(req, &mut src)
                    }
                    Err(unknown) => Ok(self.handle_unknown_major_function(unknown)),
                };
            }
            _ => {}
        }

        let pdu = RdpdrPdu::decode_body(header, &mut src).map_err(|e| decode_err!(e))?;
        debug!("Received {:?}", pdu);

        match pdu {
            RdpdrPdu::VersionAndIdPdu(pdu) if pdu.kind == VersionAndIdPduKind::ServerAnnounceRequest => {
                self.handle_server_announce(pdu)
            }
            RdpdrPdu::CoreCapability(pdu) if pdu.kind == CoreCapabilityKind::ServerCoreCapabilityRequest => {
                self.handle_server_capability(pdu)
            }
            RdpdrPdu::VersionAndIdPdu(pdu) if pdu.kind == VersionAndIdPduKind::ServerClientIdConfirm => {
                self.handle_client_id_confirm(pdu)
            }
            RdpdrPdu::ServerDeviceAnnounceResponse(pdu) => self.handle_server_device_announce_response(pdu),
            RdpdrPdu::DeviceIoRequest(pdu) => self.handle_device_io_request(pdu, &mut src),
            RdpdrPdu::UserLoggedon => self.handle_user_logged_on(),
            // TODO: This can eventually become a `_ => {}` block, but being explicit for now
            // to make sure we don't miss handling new RdpdrPdu variants here during active development.
            RdpdrPdu::ClientNameRequest(_)
            | RdpdrPdu::ClientDeviceListAnnounce(_)
            | RdpdrPdu::ClientDeviceListRemove(_)
            | RdpdrPdu::VersionAndIdPdu(_)
            | RdpdrPdu::CoreCapability(_)
            | RdpdrPdu::DeviceControlResponse(_)
            | RdpdrPdu::DeviceCreateResponse(_)
            | RdpdrPdu::ClientDriveQueryInformationResponse(_)
            | RdpdrPdu::ClientDriveQuerySecurityResponse(_)
            | RdpdrPdu::DeviceCloseResponse(_)
            | RdpdrPdu::ClientDriveQueryDirectoryResponse(_)
            | RdpdrPdu::ClientDriveNotifyChangeDirectoryResponse(_)
            | RdpdrPdu::ClientDriveQueryVolumeInformationResponse(_)
            | RdpdrPdu::DeviceReadResponse(_)
            | RdpdrPdu::DeviceWriteResponse(_)
            | RdpdrPdu::DeviceFlushBuffersResponse(_)
            | RdpdrPdu::ClientDriveSetInformationResponse(_)
            | RdpdrPdu::ClientDriveSetSecurityResponse(_)
            | RdpdrPdu::ClientDriveLockControlResponse(_)
            | RdpdrPdu::EmptyResponse => Err(pdu_other_err!("Rdpdr", "received unexpected packet")),
        }
    }
}

impl SvcClientProcessor for Rdpdr {}

#[cfg(test)]
mod tests {
    use ironrdp_core::encode_vec;

    use super::*;

    #[derive(Debug, Default)]
    struct TrackingBackend {
        resets: usize,
        restored_drives: Vec<u32>,
        announcement_results: Vec<(u32, NtStatus)>,
        drive_requests: Vec<(u32, u32)>,
        control_inputs: Vec<Vec<u8>>,
        added_drives: Vec<u32>,
        removed_drives: Vec<u32>,
        deferred_messages: Vec<SvcMessage>,
        user_logged_on_calls: usize,
    }

    impl_as_any!(TrackingBackend);

    impl RdpdrBackend for TrackingBackend {
        fn reset(&mut self) -> PduResult<()> {
            self.resets += 1;
            Ok(())
        }

        fn restore_drive(&mut self, device_id: u32) -> PduResult<()> {
            self.restored_drives.push(device_id);
            Ok(())
        }

        fn add_drive(&mut self, device_id: u32) -> PduResult<()> {
            self.added_drives.push(device_id);
            Ok(())
        }

        fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
            self.removed_drives.push(device_id);
            Ok(Vec::new())
        }

        fn handle_server_device_announce_response(&mut self, pdu: ServerDeviceAnnounceResponse) -> PduResult<()> {
            self.announcement_results.push((pdu.device_id, pdu.result_code));
            Ok(())
        }

        fn handle_scard_call(
            &mut self,
            _req: DeviceControlRequest<ScardIoCtlCode>,
            _call: ScardCall,
        ) -> PduResult<Vec<SvcMessage>> {
            Ok(Vec::new())
        }

        fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
            let ServerDriveIoRequest::DeviceCloseRequest(req) = req else {
                return Err(pdu_other_err!("test backend received an unexpected filesystem IRP"));
            };
            self.drive_requests
                .push((req.device_io_request.device_id, req.device_io_request.completion_id));

            Ok(vec![SvcMessage::from(RdpdrPdu::DeviceCloseResponse(
                DeviceCloseResponse {
                    device_io_response: DeviceIoResponse::new(req.device_io_request, NtStatus::SUCCESS),
                },
            ))])
        }

        fn handle_drive_device_control(
            &mut self,
            req: pdu::efs::DecodedDeviceControlRequest<AnyIoCtlCode>,
        ) -> PduResult<Vec<SvcMessage>> {
            self.control_inputs.push(req.input_buffer);
            Ok(vec![SvcMessage::from(RdpdrPdu::DeviceControlResponse(
                DeviceControlResponse::new(req.request, NtStatus::SUCCESS, None),
            ))])
        }

        fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
            Ok(core::mem::take(&mut self.deferred_messages))
        }

        fn handle_user_logged_on(&mut self, _rdpdr: &mut Rdpdr) -> PduResult<Vec<SvcMessage>> {
            self.user_logged_on_calls += 1;
            Ok(Vec::new())
        }
    }

    fn read_u32(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("four-byte integer"))
    }

    // oracle: spec MS-RDPEFS §2.2.2.9
    fn assert_empty_device_announce(messages: &[SvcMessage]) {
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].encode_unframed_pdu().expect("encode device announce"),
            [0x72, 0x44, 0x41, 0x44, 0, 0, 0, 0]
        );
    }

    fn encoded_server_announce(client_id: u32) -> Vec<u8> {
        encode_vec(&RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
            version_major: 1,
            version_minor: VERSION_MINOR_12,
            client_id,
            kind: VersionAndIdPduKind::ServerAnnounceRequest,
        }))
        .expect("encode server announce")
    }

    fn encoded_server_client_id_confirm(client_id: u32) -> Vec<u8> {
        encode_vec(&RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
            version_major: 1,
            version_minor: VERSION_MINOR_12,
            client_id,
            kind: VersionAndIdPduKind::ServerClientIdConfirm,
        }))
        .expect("encode server client ID confirm")
    }

    fn encoded_server_device_announce_response(device_id: u32, result_code: NtStatus) -> Vec<u8> {
        encode_vec(&RdpdrPdu::ServerDeviceAnnounceResponse(ServerDeviceAnnounceResponse {
            device_id,
            result_code,
        }))
        .expect("encode server device announce response")
    }

    fn encoded_drive_io_request(device_id: u32, completion_id: u32, major_function: MajorFunction) -> Vec<u8> {
        let mut request = encode_vec(&RdpdrPdu::DeviceIoRequest(DeviceIoRequest {
            device_id,
            file_id: 1,
            completion_id,
            major_function,
            minor_function: pdu::efs::MinorFunction::from(0),
        }))
        .expect("encode drive I/O request");
        if major_function == MajorFunction::Close {
            request.extend([0; 32]);
        }
        request
    }

    fn initialize_drive(rdpdr: &mut Rdpdr, device_id: u32) {
        let responses = rdpdr
            .process(&encoded_server_announce(0x1234))
            .expect("process server announce");
        let client_id = read_u32(
            &responses[0]
                .encode_unframed_pdu()
                .expect("encode client announce response"),
            8,
        );
        assert_eq!(client_id, 0x1234);
        assert_empty_device_announce(
            &rdpdr
                .process(&encoded_server_client_id_confirm(client_id))
                .expect("process server client ID confirm"),
        );
        assert_eq!(
            rdpdr
                .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
                .expect("process user logged on")
                .len(),
            1
        );
        assert!(
            rdpdr
                .process(&encoded_server_device_announce_response(device_id, NtStatus::SUCCESS))
                .expect("process accepted device announcement")
                .is_empty()
        );
    }

    // oracle: spec MS-RDPEFS §2.2.2.9 and §2.2.1.3
    #[test]
    fn user_logged_on_before_client_id_confirm_is_deferred() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned())
            .with_drives(Some(vec![(42, "C:".to_owned())]));
        rdpdr
            .process(&encoded_server_announce(0x1234))
            .expect("process server announce");

        assert!(
            rdpdr
                .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
                .expect("defer early user logged on")
                .is_empty()
        );
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .user_logged_on_calls,
            0
        );
        let responses = rdpdr
            .process(&encoded_server_client_id_confirm(0x1234))
            .expect("process server client ID confirm");
        assert_eq!(responses.len(), 2);
        assert_empty_device_announce(&responses[..1]);
        let drive = responses[1].encode_unframed_pdu().expect("encode drive announce");
        assert_eq!(&drive[..4], &[0x72, 0x44, 0x41, 0x44]);
        assert_eq!(read_u32(&drive, 4), 1);
        assert_eq!(read_u32(&drive, 12), 42);
        assert!(
            rdpdr
                .process(&encoded_server_device_announce_response(42, NtStatus::SUCCESS))
                .expect("process accepted device announcement")
                .is_empty()
        );
        assert_eq!(
            rdpdr
                .process(&encoded_drive_io_request(42, 0x100, MajorFunction::Close))
                .expect("process drive close")
                .len(),
            1
        );
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .user_logged_on_calls,
            1
        );
    }

    #[test]
    fn server_announce_discards_a_deferred_user_logged_on() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned())
            .with_drives(Some(vec![(42, "C:".to_owned())]));
        rdpdr
            .process(&encoded_server_announce(0x1234))
            .expect("process server announce");
        rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
            .expect("defer early user logged on");

        rdpdr
            .process(&encoded_server_announce(0x5678))
            .expect("process replacement server announce");
        assert_empty_device_announce(
            &rdpdr
                .process(&encoded_server_client_id_confirm(0x5678))
                .expect("process server client ID confirm"),
        );
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .user_logged_on_calls,
            0
        );
    }

    #[test]
    fn legacy_server_announce_generates_and_validates_a_client_id() {
        let mut rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "test".to_owned());
        let server_announce = VersionAndIdPdu {
            version_major: 1,
            version_minor: VERSION_MINOR_RDP51,
            client_id: 0,
            kind: VersionAndIdPduKind::ServerAnnounceRequest,
        };

        assert_eq!(
            rdpdr
                .handle_server_announce(server_announce.clone())
                .expect("handle legacy server announce")
                .len(),
            2
        );

        let client_id = rdpdr.client_id.expect("generated client ID");
        assert!(
            rdpdr
                .handle_client_id_confirm(VersionAndIdPdu {
                    client_id: client_id.wrapping_add(1),
                    kind: VersionAndIdPduKind::ServerClientIdConfirm,
                    ..server_announce
                })
                .is_err()
        );
        assert_empty_device_announce(
            &rdpdr
                .handle_client_id_confirm(VersionAndIdPdu {
                    client_id,
                    kind: VersionAndIdPduKind::ServerClientIdConfirm,
                    ..server_announce
                })
                .expect("confirm generated client ID"),
        );
    }

    #[test]
    fn confirmed_drive_irps_dispatch_and_map_backend_completions() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned())
            .with_drives(Some(vec![(42, "C:".to_owned())]));

        initialize_drive(&mut rdpdr, 42);

        let responses = rdpdr
            .process(&encoded_drive_io_request(42, 0x100, MajorFunction::Close))
            .expect("process drive close");
        assert_eq!(responses.len(), 1);
        let encoded = responses[0].encode_unframed_pdu().expect("encode drive completion");
        assert_eq!(read_u32(&encoded, 4), 42);
        assert_eq!(read_u32(&encoded, 8), 0x100);
        assert_eq!(NtStatus::from(read_u32(&encoded, 12)), NtStatus::SUCCESS);

        let backend = rdpdr.downcast_backend::<TrackingBackend>().expect("tracking backend");
        assert_eq!(backend.resets, 1);
        assert_eq!(backend.restored_drives, vec![42]);
        assert_eq!(backend.announcement_results, vec![(42, NtStatus::SUCCESS)]);
        assert_eq!(backend.drive_requests, vec![(42, 0x100)]);

        assert_eq!(
            rdpdr
                .process(&encoded_server_announce(0x5678))
                .expect("process replacement server announce")
                .len(),
            2
        );
        let backend = rdpdr.downcast_backend::<TrackingBackend>().expect("tracking backend");
        assert_eq!(backend.resets, 2);
        assert_eq!(backend.restored_drives, vec![42, 42]);
    }

    #[test]
    fn drive_control_payloads_are_validated_and_dispatched_exactly() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned())
            .with_drives(Some(vec![(42, "C:".to_owned())]));
        initialize_drive(&mut rdpdr, 42);

        let mut request = encoded_drive_io_request(42, 0x101, MajorFunction::DeviceControl);
        request.extend_from_slice(&0u32.to_le_bytes()); // OutputBufferLength
        request.extend_from_slice(&3u32.to_le_bytes()); // InputBufferLength
        request.extend_from_slice(&0x1234u32.to_le_bytes()); // IoControlCode
        request.extend_from_slice(&[0; 20]); // Padding
        request.extend_from_slice(&[1, 2, 3]); // InputBuffer

        let responses = rdpdr.process(&request).expect("process drive device control");
        assert_eq!(responses.len(), 1);
        let encoded = responses[0]
            .encode_unframed_pdu()
            .expect("encode drive control completion");
        assert_eq!(NtStatus::from(read_u32(&encoded, 12)), NtStatus::SUCCESS);
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .control_inputs,
            vec![vec![1, 2, 3]]
        );

        request.push(4);
        assert!(rdpdr.process(&request).is_err());
    }

    #[test]
    fn drive_close_padding_is_consumed_before_dispatch() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned())
            .with_drives(Some(vec![(42, "C:".to_owned())]));
        initialize_drive(&mut rdpdr, 42);

        assert_eq!(
            rdpdr
                .process(&encoded_drive_io_request(42, 0x100, MajorFunction::Close))
                .expect("process padded drive close")
                .len(),
            1
        );

        let mut request = encoded_drive_io_request(42, 0x101, MajorFunction::Close);
        request.push(0);
        assert!(rdpdr.process(&request).is_err());

        let mut request = encoded_drive_io_request(42, 0x102, MajorFunction::Close);
        request.pop();
        assert!(rdpdr.process(&request).is_err());
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .drive_requests,
            vec![(42, 0x100)]
        );
    }

    #[test]
    fn unconfirmed_or_rejected_drive_irps_are_ignored() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned())
            .with_drives(Some(vec![(42, "C:".to_owned())]));
        let responses = rdpdr
            .process(&encoded_server_announce(0x1234))
            .expect("process server announce");
        let client_id = read_u32(
            &responses[0]
                .encode_unframed_pdu()
                .expect("encode client announce response"),
            8,
        );
        rdpdr
            .process(&encoded_server_client_id_confirm(client_id))
            .expect("process server client ID confirm");
        rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
            .expect("process user logged on");

        assert!(
            rdpdr
                .process(&encoded_drive_io_request(7, 0x100, MajorFunction::Close))
                .expect("process unknown drive request")
                .is_empty()
        );
        let responses = rdpdr
            .process(&encoded_server_device_announce_response(42, NtStatus::ACCESS_DENIED))
            .expect("process rejected device announcement");
        assert_eq!(responses.len(), 1);
        let encoded = responses[0].encode_unframed_pdu().expect("encode device removal");
        assert_eq!(&encoded[..4], &[0x72, 0x44, 0x4d, 0x44]);
        assert!(
            rdpdr
                .process(&encoded_drive_io_request(42, 0x101, MajorFunction::Close))
                .expect("process rejected drive request")
                .is_empty()
        );
        assert!(
            rdpdr
                .process(&encoded_server_device_announce_response(42, NtStatus::ACCESS_DENIED))
                .is_err()
        );
        assert!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .drive_requests
                .is_empty()
        );
    }

    #[test]
    fn drive_irps_before_the_announcement_response_reach_the_backend() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned())
            .with_drives(Some(vec![(42, "C:".to_owned())]));
        let responses = rdpdr
            .process(&encoded_server_announce(0x1234))
            .expect("process server announce");
        let client_id = read_u32(
            &responses[0]
                .encode_unframed_pdu()
                .expect("encode client announce response"),
            8,
        );
        rdpdr
            .process(&encoded_server_client_id_confirm(client_id))
            .expect("process server client ID confirm");

        // Not announced yet: the drive is only announced after the user logs on.
        assert!(
            rdpdr
                .process(&encoded_drive_io_request(42, 0x100, MajorFunction::Close))
                .expect("process request for an unannounced drive")
                .is_empty()
        );
        rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
            .expect("process user logged on");

        // Windows can send the first IRP just before accepting the announcement.
        rdpdr
            .process(&encoded_drive_io_request(42, 0x101, MajorFunction::Close))
            .expect("process request before the announcement response");
        assert!(
            rdpdr
                .process(&encoded_server_device_announce_response(42, NtStatus::SUCCESS))
                .expect("accept the drive")
                .is_empty()
        );
        rdpdr
            .process(&encoded_drive_io_request(42, 0x102, MajorFunction::Close))
            .expect("process request after the announcement response");
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .drive_requests,
            vec![(42, 0x101), (42, 0x102)]
        );
    }

    #[test]
    fn rejecting_a_drive_after_an_early_irp_removes_it_from_the_backend() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned())
            .with_drives(Some(vec![(42, "C:".to_owned())]));
        let responses = rdpdr
            .process(&encoded_server_announce(0x1234))
            .expect("process server announce");
        let client_id = read_u32(
            &responses[0]
                .encode_unframed_pdu()
                .expect("encode client announce response"),
            8,
        );
        rdpdr
            .process(&encoded_server_client_id_confirm(client_id))
            .expect("process server client ID confirm");
        rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
            .expect("process user logged on");

        rdpdr
            .process(&encoded_drive_io_request(42, 0x101, MajorFunction::Close))
            .expect("process request before the announcement response");
        let responses = rdpdr
            .process(&encoded_server_device_announce_response(42, NtStatus::ACCESS_DENIED))
            .expect("process rejected device announcement");
        assert_eq!(responses.len(), 1, "the rejected drive is removed");
        assert!(
            rdpdr
                .process(&encoded_drive_io_request(42, 0x102, MajorFunction::Close))
                .expect("process request for the rejected drive")
                .is_empty()
        );
        let backend = rdpdr.downcast_backend::<TrackingBackend>().expect("tracking backend");
        assert_eq!(backend.drive_requests, vec![(42, 0x101)]);
        assert_eq!(backend.removed_drives, vec![42]);
    }

    #[test]
    fn unsupported_or_malformed_drive_irps_do_not_reach_the_backend() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned())
            .with_drives(Some(vec![(42, "C:".to_owned())]));
        initialize_drive(&mut rdpdr, 42);

        assert!(
            rdpdr
                .process(&encoded_drive_io_request(
                    42,
                    0x100,
                    MajorFunction::SetVolumeInformation
                ))
                .is_err()
        );
        assert!(
            rdpdr
                .process(&encoded_drive_io_request(42, 0x101, MajorFunction::Read))
                .is_err()
        );
        assert!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .drive_requests
                .is_empty()
        );
    }

    #[test]
    fn dynamic_drive_lifecycle_waits_for_announcement_confirmation() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned());
        assert!(
            rdpdr
                .add_dynamic_drive(42, "C:".to_owned())
                .expect("add dynamic drive")
                .is_empty()
        );
        assert!(rdpdr.drive_capability_configured);

        let responses = rdpdr
            .process(&encoded_server_announce(0x1234))
            .expect("process server announce");
        let client_id = read_u32(
            &responses[0]
                .encode_unframed_pdu()
                .expect("encode client announce response"),
            8,
        );
        rdpdr
            .process(&encoded_server_client_id_confirm(client_id))
            .expect("process server client ID confirm");
        assert_eq!(
            rdpdr
                .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
                .expect("process user logged on")
                .len(),
            1
        );
        assert!(
            rdpdr
                .remove_drive(42)
                .expect("defer removal until announcement response")
                .is_empty()
        );
        assert_eq!(
            rdpdr
                .process(&encoded_server_device_announce_response(42, NtStatus::SUCCESS))
                .expect("accept then remove dynamic drive")
                .len(),
            1
        );
        assert!(rdpdr.remove_drive(42).is_err());
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .added_drives,
            vec![42]
        );
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .removed_drives,
            vec![42]
        );

        assert_eq!(
            rdpdr
                .add_dynamic_drive(42, "C:".to_owned())
                .expect("readd dynamically removed drive")
                .len(),
            1
        );
        assert!(
            rdpdr
                .process(&encoded_server_device_announce_response(42, NtStatus::SUCCESS))
                .expect("accept readded dynamic drive")
                .is_empty()
        );
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .added_drives,
            vec![42, 42]
        );
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .removed_drives,
            vec![42]
        );
    }

    #[test]
    fn rapid_add_remove_add_cancels_pending_removal() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned());
        rdpdr.add_dynamic_drive(42, "C:".to_owned()).expect("add dynamic drive");
        let responses = rdpdr
            .process(&encoded_server_announce(0x1234))
            .expect("process server announce");
        let client_id = read_u32(
            &responses[0]
                .encode_unframed_pdu()
                .expect("encode client announce response"),
            8,
        );
        rdpdr
            .process(&encoded_server_client_id_confirm(client_id))
            .expect("process server client ID confirm");
        rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
            .expect("process user logged on");

        assert!(rdpdr.remove_drive(42).expect("defer pending removal").is_empty());
        assert!(
            rdpdr
                .add_dynamic_drive(42, "C:".to_owned())
                .expect("cancel pending removal")
                .is_empty()
        );
        assert!(
            rdpdr
                .process(&encoded_server_device_announce_response(42, NtStatus::SUCCESS))
                .expect("accept retained dynamic drive")
                .is_empty()
        );
        assert!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .removed_drives
                .is_empty()
        );
    }

    #[test]
    fn replacement_sequence_applies_pending_drive_removal() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned());
        let responses = rdpdr
            .process(&encoded_server_announce(0x1234))
            .expect("process server announce");
        let client_id = read_u32(
            &responses[0]
                .encode_unframed_pdu()
                .expect("encode client announce response"),
            8,
        );
        rdpdr
            .process(&encoded_server_client_id_confirm(client_id))
            .expect("process server client ID confirm");
        rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
            .expect("process user logged on");
        assert_eq!(
            rdpdr
                .add_dynamic_drive(42, "C:".to_owned())
                .expect("announce dynamic drive")
                .len(),
            1
        );
        assert!(rdpdr.remove_drive(42).expect("defer pending removal").is_empty());

        rdpdr
            .process(&encoded_server_announce(0x5678))
            .expect("process replacement server announce");
        assert!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .restored_drives
                .is_empty()
        );
        assert!(!rdpdr.device_types.iter().any(|(device_id, _)| *device_id == 42));
    }

    #[test]
    fn initial_drive_can_be_removed_and_readded_dynamically() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned())
            .with_drives(Some(vec![(42, "C:".to_owned())]));
        initialize_drive(&mut rdpdr, 42);

        assert_eq!(rdpdr.remove_drive(42).expect("remove initial drive").len(), 1);
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .removed_drives,
            vec![42]
        );

        assert_eq!(
            rdpdr
                .add_dynamic_drive(42, "C:".to_owned())
                .expect("readd drive with its stable ID")
                .len(),
            1
        );
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .added_drives,
            vec![42]
        );
    }

    #[test]
    fn rejected_dynamic_drive_releases_backend_resources() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned());
        rdpdr.add_dynamic_drive(42, "C:".to_owned()).expect("add dynamic drive");

        let responses = rdpdr
            .process(&encoded_server_announce(0x1234))
            .expect("process server announce");
        let client_id = read_u32(
            &responses[0]
                .encode_unframed_pdu()
                .expect("encode client announce response"),
            8,
        );
        rdpdr
            .process(&encoded_server_client_id_confirm(client_id))
            .expect("process server client ID confirm");
        rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
            .expect("process user logged on");
        assert!(
            rdpdr
                .remove_drive(42)
                .expect("defer removal until rejected announcement")
                .is_empty()
        );

        assert_eq!(
            rdpdr
                .process(&encoded_server_device_announce_response(42, NtStatus::ACCESS_DENIED))
                .expect("process rejected dynamic drive")
                .len(),
            1
        );
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .removed_drives,
            vec![42]
        );
        assert!(rdpdr.remove_drive(42).is_err());
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .removed_drives,
            vec![42]
        );
    }

    #[test]
    fn raw_device_removal_cannot_bypass_dynamic_drive_cleanup() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned());
        rdpdr.add_dynamic_drive(42, "C:".to_owned()).expect("add dynamic drive");

        assert!(rdpdr.remove_device(42).is_none());
        assert!(rdpdr.remove_drive(42).expect("remove dynamic drive").is_empty());
        assert_eq!(
            rdpdr
                .downcast_backend::<TrackingBackend>()
                .expect("tracking backend")
                .removed_drives,
            vec![42]
        );

        let mut raw_rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned());
        raw_rdpdr.add_drive(7, "D:".to_owned());
        assert!(raw_rdpdr.remove_device(7).is_some());
    }

    #[test]
    fn dynamic_drive_requires_capability_configuration_before_negotiation() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned());
        rdpdr.server_capabilities_received = true;

        assert!(rdpdr.add_dynamic_drive(42, "C:".to_owned()).is_err());
        assert!(rdpdr.device_list.clone_inner().is_empty());
    }

    #[test]
    fn raw_drive_announcement_is_confirmed_without_reannouncement() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned());
        let responses = rdpdr
            .process(&encoded_server_announce(0x1234))
            .expect("process server announce");
        let client_id = read_u32(
            &responses[0]
                .encode_unframed_pdu()
                .expect("encode client announce response"),
            8,
        );
        rdpdr
            .process(&encoded_server_client_id_confirm(client_id))
            .expect("process server client ID confirm");

        let announcement = rdpdr.add_drive(42, "C:".to_owned());
        assert_eq!(announcement.device_list.len(), 1);
        assert!(
            rdpdr
                .process(&encoded_server_device_announce_response(42, NtStatus::SUCCESS))
                .expect("process raw drive announcement response")
                .is_empty()
        );
        assert!(
            rdpdr
                .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
                .expect("process user logged on")
                .is_empty()
        );
        assert_eq!(
            rdpdr
                .process(&encoded_drive_io_request(42, 0x100, MajorFunction::Close))
                .expect("process drive close")
                .len(),
            1
        );
    }

    #[test]
    fn deferred_drive_completions_are_drained_once() {
        let mut rdpdr = Rdpdr::new(Box::new(TrackingBackend::default()), "test".to_owned());
        rdpdr
            .downcast_backend_mut::<TrackingBackend>()
            .expect("tracking backend")
            .deferred_messages
            .push(SvcMessage::from(RdpdrPdu::EmptyResponse));

        assert_eq!(
            rdpdr
                .poll_deferred_messages()
                .expect("drain deferred drive completion")
                .len(),
            1
        );
        assert!(
            rdpdr
                .poll_deferred_messages()
                .expect("drain empty deferred queue")
                .is_empty()
        );
    }
}
