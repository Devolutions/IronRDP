#[derive(Clone, Debug, Default)]
pub(crate) struct CameraSelection {
    redirect_all: bool,
    include: Vec<String>,
}

impl CameraSelection {
    pub(crate) fn set_redirect_all(&mut self, enabled: bool) -> Result<(), Box<crate::error::ffi::IronRdpError>> {
        #[cfg(not(windows))]
        if enabled {
            return Err("camera redirection is supported only on Windows".into());
        }

        self.redirect_all = enabled;
        Ok(())
    }

    #[cfg_attr(
        not(windows),
        expect(clippy::unused_self, reason = "camera selection is unsupported off Windows")
    )]
    pub(crate) fn add(&mut self, identifier: &str) -> Result<(), Box<crate::error::ffi::IronRdpError>> {
        if identifier.trim().is_empty() {
            return Err("camera identifier must not be empty".into());
        }

        #[cfg(not(windows))]
        {
            let _ = identifier;
            Err("camera redirection is supported only on Windows".into())
        }

        #[cfg(windows)]
        {
            self.include.push(identifier.to_owned());
            Ok(())
        }
    }

    fn is_enabled(&self) -> bool {
        self.redirect_all || !self.include.is_empty()
    }

    #[cfg(any(windows, test))]
    fn selects(&self, symbolic_link: &str, friendly_name: &str) -> bool {
        if self.redirect_all {
            return true;
        }
        let symbolic_link = symbolic_link.to_lowercase();
        let friendly_name = friendly_name.to_lowercase();
        self.include.iter().any(|identifier| {
            let identifier = identifier.to_lowercase();
            identifier == symbolic_link || identifier == friendly_name
        })
    }
}

#[derive(Default)]
struct CameraFailure(core::sync::atomic::AtomicBool);

impl CameraFailure {
    fn check(&self) -> Result<(), Box<crate::error::ffi::IronRdpError>> {
        if self.0.load(core::sync::atomic::Ordering::Acquire) {
            return Err("camera H.264 picture was lost; close and reconnect the RDP session".into());
        }
        Ok(())
    }

    #[cfg(any(windows, test))]
    fn fail(&self) -> Box<crate::error::ffi::IronRdpError> {
        self.0.store(true, core::sync::atomic::Ordering::Release);
        "camera H.264 picture was lost; close and reconnect the RDP session".into()
    }

    #[cfg(any(windows, test))]
    fn check_sample(
        &self,
        active: bool,
        continuing_h264_picture: bool,
    ) -> Result<bool, Box<crate::error::ffi::IronRdpError>> {
        self.check()?;
        if !active && continuing_h264_picture {
            return Err(self.fail());
        }
        Ok(active)
    }
}

#[cfg(any(windows, test))]
mod sample_queue {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
    use std::sync::{Arc, Mutex};

    use ironrdp::pdu::{PduResult, pdu_other_err};
    use ironrdp::svc::SvcMessage;

    use super::CameraFailure;

    pub(super) const CAPACITY: usize = 64;
    // A maximum 64 MiB sample is split into DVC fragments, each with its own allocation.
    pub(super) const BYTE_LIMIT: usize = 80 * 1024 * 1024;
    const MESSAGE_ALLOCATION_OVERHEAD: usize = 64;

    pub(super) struct Sender<T> {
        sender: SyncSender<Queued<T>>,
        bytes: Arc<AtomicUsize>,
        limit: usize,
    }

    pub(super) struct Queue<T> {
        receiver: Mutex<Receiver<Queued<T>>>,
    }

    pub(super) struct Queued<T> {
        pub(super) item: T,
        pub(super) charge: Charge,
    }

    pub(super) struct Charge {
        bytes: Arc<AtomicUsize>,
        pub(super) size: usize,
    }

    pub(super) trait Sample {
        fn is_active(&self) -> bool;
        fn is_continuing_h264_picture(&self) -> bool;
    }

    impl Drop for Charge {
        fn drop(&mut self) {
            self.bytes.fetch_sub(self.size, Ordering::AcqRel);
        }
    }

    pub(super) fn channel<T>(capacity: usize, limit: usize) -> (Sender<T>, Queue<T>) {
        let (sender, receiver) = mpsc::sync_channel(capacity);
        (
            Sender {
                sender,
                bytes: Arc::new(AtomicUsize::new(0)),
                limit,
            },
            Queue {
                receiver: Mutex::new(receiver),
            },
        )
    }

    pub(super) fn message_charge<T>(messages: &Vec<SvcMessage>) -> Option<usize> {
        let base = messages
            .capacity()
            .checked_mul(size_of::<SvcMessage>())?
            .checked_add(size_of::<Queued<T>>())?;
        messages.iter().try_fold(base, |total, message| {
            total
                .checked_add(MESSAGE_ALLOCATION_OVERHEAD)?
                .checked_add(message.unframed_pdu_size())
        })
    }

    impl<T> Sender<T> {
        pub(super) fn send(&self, item: T, size: usize) -> PduResult<()> {
            self.bytes
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                    current.checked_add(size).filter(|next| *next <= self.limit)
                })
                .map_err(|_| pdu_other_err!("camera sample queue byte limit exceeded"))?;
            let queued = Queued {
                item,
                charge: Charge {
                    bytes: Arc::clone(&self.bytes),
                    size,
                },
            };
            self.sender.try_send(queued).map_err(|error| match error {
                mpsc::TrySendError::Full(_) => pdu_other_err!("camera sample queue is full"),
                mpsc::TrySendError::Disconnected(_) => pdu_other_err!("camera sample queue is closed"),
            })
        }
    }

    impl<T> Queue<T> {
        pub(super) fn try_recv(&self) -> Result<Queued<T>, TryRecvError> {
            self.receiver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .try_recv()
        }
    }

    pub(super) fn drain<T: Sample, O>(
        queue: &Queue<T>,
        failure: &CameraFailure,
        outputs: &mut Vec<O>,
        mut encode: impl FnMut(T) -> Result<O, Box<crate::error::ffi::IronRdpError>>,
    ) -> Result<(), Box<crate::error::ffi::IronRdpError>> {
        failure.check()?;
        let mut processed_bytes = 0usize;
        let mut encoded_h264_picture = false;
        for _ in 0..CAPACITY {
            let Ok(sample) = queue.try_recv() else {
                break;
            };
            let Queued { item, charge } = sample;
            processed_bytes = processed_bytes.saturating_add(charge.size);
            if !failure.check_sample(item.is_active(), item.is_continuing_h264_picture())? {
                continue;
            }
            encoded_h264_picture |= item.is_continuing_h264_picture();
            let output = match encode(item) {
                Ok(output) => output,
                Err(_) if encoded_h264_picture => return Err(failure.fail()),
                Err(error) => return Err(error),
            };
            outputs.push(output);
            if BYTE_LIMIT <= processed_bytes {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) use native::CameraShared;
#[cfg(not(windows))]
#[derive(Default)]
pub(crate) struct CameraShared {
    failure: CameraFailure,
}

#[cfg(any(windows, test))]
mod hotplug {
    use ironrdp::dvc::DvcMessageBatch;
    use ironrdp::svc::SvcMessage;
    use ironrdp_rdpecam::client::{CameraBackend, DeviceChannelListener, EnumerationClient, RedirectedDevice};

    pub(super) enum HotplugChange<B> {
        Added {
            device: RedirectedDevice,
            listener: DeviceChannelListener<B>,
        },
        Removed {
            channel_name: String,
        },
    }

    pub(super) enum DeviceChange {
        Added(RedirectedDevice),
        Removed(String),
    }

    pub(super) fn apply_device_changes<B: CameraBackend>(
        changes: Vec<HotplugChange<B>>,
        devices: &mut Vec<RedirectedDevice>,
        mut attach_listener: impl FnMut(&str, DeviceChannelListener<B>),
    ) -> Vec<DeviceChange> {
        let mut device_changes = Vec::with_capacity(changes.len());
        for change in changes {
            match change {
                HotplugChange::Added { device, listener } => {
                    let channel_name = device.descriptor().channel_name.clone();
                    devices.retain(|existing| existing.descriptor().channel_name != channel_name);
                    // UNTESTED: Excess arrivals must not discard earlier changes, which would desynchronize enumeration.
                    // Check a mixed hot-plug batch at the camera limit when changing this path.
                    if usize::from(u8::MAX) <= devices.len() {
                        tracing::warn!(channel = %channel_name, "Camera not advertised: redirected camera limit reached");
                        continue;
                    }
                    attach_listener(&channel_name, listener);
                    devices.push(device.clone());
                    device_changes.push(DeviceChange::Added(device));
                }
                HotplugChange::Removed { channel_name } => {
                    devices.retain(|device| {
                        if device.descriptor().channel_name == channel_name {
                            device.withdraw();
                            false
                        } else {
                            true
                        }
                    });
                    device_changes.push(DeviceChange::Removed(channel_name));
                }
            }
        }
        device_changes
    }

    pub(super) fn update_enumeration(
        device_changes: Vec<DeviceChange>,
        devices: &mut Vec<RedirectedDevice>,
        channel_id: u32,
        enumeration: &mut EnumerationClient,
    ) -> Result<Option<DvcMessageBatch>, Box<crate::error::ffi::IronRdpError>> {
        let mut messages: Vec<SvcMessage> = Vec::new();
        for change in device_changes {
            match change {
                DeviceChange::Added(device) => {
                    let channel_name = device.descriptor().channel_name.clone();
                    match enumeration.add_device(device) {
                        Ok(change_messages) => messages.extend(change_messages),
                        Err(error) => {
                            tracing::warn!(%error, channel = %channel_name, "Camera not advertised");
                            let advertised = enumeration
                                .advertised_channels()
                                .any(|advertised| advertised == channel_name);
                            if !advertised {
                                devices.retain(|device| device.descriptor().channel_name != channel_name);
                            }
                        }
                    }
                }
                DeviceChange::Removed(channel_name) => match enumeration.remove_device(&channel_name) {
                    Ok(change_messages) => messages.extend(change_messages),
                    Err(error) => {
                        tracing::debug!(%error, channel = %channel_name, "Camera removal not advertised");
                    }
                },
            }
        }
        if messages.is_empty() {
            Ok(None)
        } else {
            Ok(Some(DvcMessageBatch::try_new(channel_id, messages)?))
        }
    }
}

#[cfg(windows)]
mod native {
    use std::collections::{BTreeMap, HashSet};
    use std::sync::{Arc, Mutex};

    use ironrdp::connector::ClientConnector;
    use ironrdp::dvc::{DrdynvcClient, DvcMessageBatch};
    use ironrdp::pdu::pdu_other_err;
    use ironrdp::session::{ActiveStage, ActiveStageOutput};
    use ironrdp_rdpecam::client::{
        CameraRedirectionSession, DeviceChannelListener, RedirectedDevice, SampleLifetime, SampleUplinkWithLifetime,
    };
    use ironrdp_rdpecam::{DeviceDescriptor, ENUMERATION_CHANNEL_NAME, EnumerationClient};
    use ironrdp_rdpecam_native::{
        CameraDeviceInfo as NativeCameraDeviceInfo, CameraEvent, CameraOptions, CameraWatcher, MediaFoundationCamera,
        enumerate_cameras,
    };

    use super::hotplug::{self, HotplugChange};
    use super::{CameraFailure, CameraSelection, sample_queue};

    pub(crate) struct CameraShared {
        failure: CameraFailure,
        hotplug: Arc<CameraHotplug>,
        samples: sample_queue::Queue<(SampleLifetime, DvcMessageBatch)>,
        devices: Arc<Mutex<Vec<RedirectedDevice>>>,
        device_channels: Mutex<HashSet<String>>,
        initial_cameras: Mutex<Option<Vec<NativeCameraDeviceInfo>>>,
        // UNTESTED: Disposing the active stage must stop and join the Windows watcher thread to release its registration.
        // Verify this lifecycle when changing camera ownership.
        watcher: Mutex<Option<CameraWatcher>>,
    }

    impl sample_queue::Sample for (SampleLifetime, DvcMessageBatch) {
        fn is_active(&self) -> bool {
            self.0.is_active()
        }

        fn is_continuing_h264_picture(&self) -> bool {
            self.0.is_continuing_h264_picture()
        }
    }

    struct CameraHotplug {
        changes: Mutex<Vec<HotplugChange<MediaFoundationCamera>>>,
        selector: Mutex<CameraSelector>,
    }

    struct CameraSelector {
        session: CameraRedirectionSession,
        config: CameraSelection,
        uplink: SampleUplinkWithLifetime,
        channel_names: BTreeMap<String, String>,
    }

    impl CameraSelector {
        fn select(
            &mut self,
            camera: &NativeCameraDeviceInfo,
        ) -> Result<
            Option<(RedirectedDevice, DeviceChannelListener<MediaFoundationCamera>)>,
            Box<crate::error::ffi::IronRdpError>,
        > {
            if !self.config.selects(&camera.symbolic_link, &camera.friendly_name) {
                return Ok(None);
            }

            let channel_name = self.channel_name(&camera.symbolic_link);
            let descriptor = DeviceDescriptor::new(camera.friendly_name.clone(), channel_name).map_err(|error| {
                crate::error::GenericError(anyhow::Error::new(error).context("invalid camera descriptor"))
            })?;
            let device = self.session.select_device(descriptor).map_err(|error| {
                crate::error::GenericError(anyhow::Error::new(error).context("unable to select camera"))
            })?;
            let symbolic_link = camera.symbolic_link.clone();
            let listener = device.listener_with_lifetime(
                move || {
                    Some(MediaFoundationCamera::with_options(
                        symbolic_link.clone(),
                        CameraOptions::default(),
                    ))
                },
                Arc::clone(&self.uplink),
            );
            Ok(Some((device, listener)))
        }

        fn channel_name(&mut self, symbolic_link: &str) -> String {
            let next = self.channel_names.len();
            self.channel_names
                .entry(NativeCameraDeviceInfo::identity_key(symbolic_link))
                .or_insert_with(|| format!("RDCamera_Device_{next}"))
                .clone()
        }
    }

    pub(crate) fn attach(
        connector: &mut ClientConnector,
        config: &CameraSelection,
    ) -> Result<Arc<CameraShared>, Box<crate::error::ffi::IronRdpError>> {
        let cameras = enumerate_cameras().map_err(|error| {
            crate::error::GenericError(anyhow::Error::new(error).context("unable to enumerate cameras"))
        })?;

        if connector.get_static_channel_processor_mut::<DrdynvcClient>().is_none() {
            connector.attach_static_channel(DrdynvcClient::new());
        }
        let drdynvc = connector
            .get_static_channel_processor_mut::<DrdynvcClient>()
            .ok_or("failed to attach DRDYNVC static channel")?;
        if drdynvc.has_channel_name(ENUMERATION_CHANNEL_NAME) {
            return Err("camera enumeration channel name is already registered".into());
        }

        let (sample_sender, sample_receiver) = sample_queue::channel(sample_queue::CAPACITY, sample_queue::BYTE_LIMIT);
        let uplink: SampleUplinkWithLifetime = Arc::new(move |channel_id, messages, lifetime| {
            let charge = sample_queue::message_charge::<(SampleLifetime, DvcMessageBatch)>(&messages)
                .ok_or_else(|| pdu_other_err!("camera sample queue charge overflow"))?;
            let batch = DvcMessageBatch::try_new(channel_id, messages)?;
            sample_sender.send((lifetime, batch), charge)
        });
        let session = CameraRedirectionSession::new();
        let mut selector = CameraSelector {
            session: session.clone(),
            config: config.clone(),
            uplink,
            channel_names: BTreeMap::new(),
        };

        let mut devices = Vec::new();
        for camera in &cameras {
            if let Some((device, listener)) = selector.select(camera)? {
                let channel_name = &device.descriptor().channel_name;
                if drdynvc.has_channel_name(channel_name) {
                    return Err("camera device channel name is already registered".into());
                }
                devices.push(device);
                drdynvc.attach_listener(listener);
            }
        }

        let device_channels = selector.channel_names.values().cloned().collect();
        let hotplug = Arc::new(CameraHotplug {
            changes: Mutex::new(Vec::new()),
            selector: Mutex::new(selector),
        });
        session
            .enumeration_client(devices.clone())
            .map_err(|error| crate::error::GenericError(anyhow::Error::new(error)))?;
        let devices = Arc::new(Mutex::new(devices));
        let shared = Arc::new(CameraShared {
            failure: CameraFailure::default(),
            hotplug,
            samples: sample_receiver,
            devices: Arc::clone(&devices),
            device_channels: Mutex::new(device_channels),
            initial_cameras: Mutex::new(Some(cameras)),
            watcher: Mutex::new(None),
        });
        let session_for_factory = session.clone();
        drdynvc.attach_dynamic_channel_factory(ENUMERATION_CHANNEL_NAME, move || {
            let advertised = lock(&devices).clone();
            session_for_factory
                .enumeration_client(advertised)
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "Unable to advertise redirected cameras");
                    session_for_factory
                        .enumeration_client(Vec::new())
                        .unwrap_or_else(|_| unreachable!("an empty camera list is always valid"))
                })
        });

        Ok(shared)
    }

    pub(crate) fn start_watcher(camera: &Arc<CameraShared>) -> Result<(), Box<crate::error::ffi::IronRdpError>> {
        let mut watcher_slot = lock(&camera.watcher);
        if watcher_slot.is_some() {
            return Ok(());
        }
        let initial_cameras = lock(&camera.initial_cameras)
            .as_ref()
            .cloned()
            .ok_or("camera watcher has already been started")?;
        let hotplug = Arc::clone(&camera.hotplug);
        let watcher = CameraWatcher::new(initial_cameras, move |event| {
            // UNTESTED: Hot-plug events must keep the server's camera list and listeners synchronized to avoid stale channels.
            // Verify additions and removals on Windows with a camera-capable server when changing this path.
            let mut selector = lock(&hotplug.selector);
            let change = match event {
                CameraEvent::Added(camera_info) => {
                    let Some((device, listener)) = selector.select(&camera_info).unwrap_or_else(|error| {
                        tracing::warn!(%error, camera = %camera_info.friendly_name, "Unable to select camera");
                        None
                    }) else {
                        return;
                    };
                    HotplugChange::Added { device, listener }
                }
                CameraEvent::Removed { symbolic_link } => {
                    let Some(channel_name) = selector
                        .channel_names
                        .get(&NativeCameraDeviceInfo::identity_key(&symbolic_link))
                        .cloned()
                    else {
                        return;
                    };
                    HotplugChange::Removed { channel_name }
                }
            };
            lock(&hotplug.changes).push(change);
        })
        .map_err(|error| {
            crate::error::GenericError(anyhow::Error::new(error).context("unable to watch for camera changes"))
        })?;
        *watcher_slot = Some(watcher);
        lock(&camera.initial_cameras).take();
        Ok(())
    }

    pub(crate) fn poll(
        active_stage: &mut ActiveStage,
        camera: &CameraShared,
    ) -> Result<Vec<ActiveStageOutput>, Box<crate::error::ffi::IronRdpError>> {
        camera.failure.check()?;
        let mut outputs = Vec::new();
        let changes = core::mem::take(&mut *lock(&camera.hotplug.changes));
        if !changes.is_empty() {
            let drdynvc = active_stage
                .get_svc_processor_mut::<DrdynvcClient>()
                .ok_or("camera DRDYNVC channel is unavailable")?;
            let collision_index = {
                let device_channels = lock(&camera.device_channels);
                changes.iter().position(|change| {
                    let HotplugChange::Added { device, .. } = change else {
                        return false;
                    };
                    let channel_name = &device.descriptor().channel_name;
                    drdynvc.has_channel_name(channel_name) && !device_channels.contains(channel_name)
                })
            };
            if let Some(collision_index) = collision_index {
                let mut remaining = changes
                    .into_iter()
                    .enumerate()
                    .filter_map(|(index, change)| (index != collision_index).then_some(change))
                    .collect::<Vec<_>>();
                let mut pending = lock(&camera.hotplug.changes);
                remaining.append(&mut pending);
                *pending = remaining;
                return Err("camera device channel name is already registered".into());
            }

            let device_changes = {
                let mut devices = lock(&camera.devices);
                hotplug::apply_device_changes(changes, &mut devices, |channel_name, listener| {
                    drdynvc.attach_listener(listener);
                    lock(&camera.device_channels).insert(channel_name.to_owned());
                })
            };

            let batch = if let Some(mut enumeration) = active_stage.get_dvc_mut::<EnumerationClient>() {
                let channel_id = enumeration.channel_id();
                hotplug::update_enumeration(
                    device_changes,
                    &mut lock(&camera.devices),
                    channel_id,
                    enumeration.processor_mut(),
                )?
            } else {
                None
            };
            if let Some(batch) = batch {
                let frame = encode_batch(active_stage, batch)?;
                outputs.push(ActiveStageOutput::ResponseFrame(frame));
            }
        }

        sample_queue::drain(&camera.samples, &camera.failure, &mut outputs, |(_, batch)| {
            encode_batch(active_stage, batch).map(ActiveStageOutput::ResponseFrame)
        })?;
        Ok(outputs)
    }

    pub(crate) fn check(camera: &CameraShared) -> Result<(), Box<crate::error::ffi::IronRdpError>> {
        camera.failure.check()
    }

    fn encode_batch(
        active_stage: &mut ActiveStage,
        batch: DvcMessageBatch,
    ) -> Result<Vec<u8>, Box<crate::error::ffi::IronRdpError>> {
        // UNTESTED: Camera DVC output cannot use multitransport tunnels because this path encodes the main transport.
        // Verify tunneled output fails explicitly when changing this guard.
        if active_stage.dvc_tunnel_for_channel(batch.channel_id()).is_some() {
            return Err("camera messages routed through a multitransport tunnel are unsupported".into());
        }
        active_stage
            .encode_dvc_messages(batch.into_messages())
            .map_err(Into::into)
    }

    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub(crate) fn attach(
    connector: &mut ironrdp::connector::ClientConnector,
    config: &CameraSelection,
) -> Result<Option<std::sync::Arc<CameraShared>>, Box<crate::error::ffi::IronRdpError>> {
    if !config.is_enabled() {
        return Ok(None);
    }

    #[cfg(windows)]
    {
        Ok(Some(native::attach(connector, config)?))
    }
    #[cfg(not(windows))]
    {
        let _ = connector;
        Err("camera redirection is supported only on Windows".into())
    }
}

pub(crate) fn poll(
    active_stage: &mut ironrdp::session::ActiveStage,
    camera: &CameraShared,
) -> Result<Vec<ironrdp::session::ActiveStageOutput>, Box<crate::error::ffi::IronRdpError>> {
    check(camera)?;
    #[cfg(windows)]
    {
        native::poll(active_stage, camera)
    }
    #[cfg(not(windows))]
    {
        let _ = (active_stage, camera);
        Err("camera redirection is supported only on Windows".into())
    }
}

pub(crate) fn check(camera: &CameraShared) -> Result<(), Box<crate::error::ffi::IronRdpError>> {
    #[cfg(windows)]
    {
        native::check(camera)
    }
    #[cfg(not(windows))]
    {
        camera.failure.check()
    }
}

pub(crate) fn start_watcher(camera: &std::sync::Arc<CameraShared>) -> Result<(), Box<crate::error::ffi::IronRdpError>> {
    #[cfg(windows)]
    {
        native::start_watcher(camera)
    }
    #[cfg(not(windows))]
    {
        let _ = camera;
        Err("camera redirection is supported only on Windows".into())
    }
}

#[cfg(windows)]
pub(crate) fn reserves_dynamic_channel_name(channel_name: &str) -> bool {
    // UNTESTED: Camera names must remain reserved to prevent channel collisions.
    // Verify enumeration and device names are rejected and unrelated names are accepted when changing this predicate.
    channel_name == ironrdp_rdpecam::ENUMERATION_CHANNEL_NAME || channel_name.starts_with("RDCamera_Device_")
}

#[diplomat::bridge]
pub mod ffi {
    use core::fmt::Write as _;
    use diplomat_runtime::DiplomatWrite;
    use std::collections::VecDeque;

    use crate::error::ffi::IronRdpError;

    #[diplomat::opaque]
    pub struct CameraDeviceInfo {
        symbolic_link: String,
        friendly_name: String,
    }

    #[diplomat::opaque_mut]
    pub struct CameraDeviceIterator(VecDeque<CameraDeviceInfo>);

    impl CameraDeviceIterator {
        /// Lists the cameras currently visible to Media Foundation.
        ///
        /// Camera redirection is supported only on Windows.
        pub fn enumerate() -> Result<Box<Self>, Box<IronRdpError>> {
            #[cfg(windows)]
            {
                let cameras = ironrdp_rdpecam_native::enumerate_cameras().map_err(|error| {
                    crate::error::GenericError(anyhow::Error::new(error).context("unable to enumerate cameras"))
                })?;
                Ok(Box::new(Self(
                    cameras
                        .into_iter()
                        .map(|camera| CameraDeviceInfo {
                            symbolic_link: camera.symbolic_link,
                            friendly_name: camera.friendly_name,
                        })
                        .collect(),
                )))
            }
            #[cfg(not(windows))]
            {
                Err("camera redirection is supported only on Windows".into())
            }
        }

        pub fn len(&self) -> usize {
            self.0.len()
        }

        pub fn is_empty(&self) -> bool {
            self.0.is_empty()
        }

        pub fn next(&mut self) -> Option<Box<CameraDeviceInfo>> {
            self.0.pop_front().map(Box::new)
        }
    }

    impl CameraDeviceInfo {
        pub fn get_symbolic_link(&self, writeable: &mut DiplomatWrite) -> Result<(), Box<IronRdpError>> {
            writeable
                .write_str(&self.symbolic_link)
                .map_err(|_| "failed to write camera symbolic link")?;
            writeable.flush();
            Ok(())
        }

        pub fn get_friendly_name(&self, writeable: &mut DiplomatWrite) -> Result<(), Box<IronRdpError>> {
            writeable
                .write_str(&self.friendly_name)
                .map_err(|_| "failed to write camera friendly name")?;
            writeable.flush();
            Ok(())
        }
    }
}

#[cfg(all(test, not(windows)))]
impl CameraShared {
    pub(crate) fn fail_for_test(&self) {
        let _ = self.failure.fail();
    }
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use ironrdp::dvc::pdu::{CreateRequestPdu, DrdynvcDataPdu, DrdynvcServerPdu};
    use ironrdp::dvc::{DrdynvcClient, DvcChannelListener as _, DvcProcessor as _};
    use ironrdp::svc::SvcProcessor as _;
    use ironrdp_core::{decode, encode_vec};
    use ironrdp_rdpecam::client::{CameraBackend, DeviceChannelListener, RedirectedDevice, SampleUplinkWithLifetime};
    use ironrdp_rdpecam::pdu::{
        DeviceDescriptor, EnumerationPdu, ErrorCode, MediaType, PropertyDescription, PropertyId, PropertySet,
        PropertyValue, ProtocolVersion, StartStreamInfo, StreamDescription,
    };

    use super::hotplug::{self, HotplugChange};
    use super::{CameraFailure, CameraSelection, sample_queue};

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2567#discussion_r4761310751
    #[cfg(windows)]
    #[test]
    fn camera_selection_preserves_spaces_in_identifiers() {
        let mut selection = CameraSelection::default();
        assert!(selection.add(" Camera ").is_ok());
        assert!(selection.selects("link", " Camera "));
        assert!(!selection.selects("link", "Camera"));
        assert!(selection.add("   ").is_err());
    }

    struct Sample {
        active: bool,
        continuing_h264_picture: bool,
        value: u8,
    }

    impl sample_queue::Sample for Sample {
        fn is_active(&self) -> bool {
            self.active
        }

        fn is_continuing_h264_picture(&self) -> bool {
            self.continuing_h264_picture
        }
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2567#discussion_r4760598894
    #[test]
    fn lost_h264_picture_permanently_fails_camera_output() {
        let (sender, queue) = sample_queue::channel(2, 100);
        sender
            .send(
                Sample {
                    active: false,
                    continuing_h264_picture: true,
                    value: 1,
                },
                1,
            )
            .unwrap();
        sender
            .send(
                Sample {
                    active: true,
                    continuing_h264_picture: true,
                    value: 2,
                },
                1,
            )
            .unwrap();
        let failure = CameraFailure::default();
        let mut outputs = Vec::new();
        assert!(sample_queue::drain(&queue, &failure, &mut outputs, |sample| Ok(sample.value)).is_err());
        assert!(outputs.is_empty());
        assert!(failure.check().is_err());
        assert!(sample_queue::drain(&queue, &failure, &mut outputs, |sample| Ok(sample.value)).is_err());
        assert!(outputs.is_empty());
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2567#discussion_r4760598894
    #[test]
    fn stopped_or_non_h264_samples_do_not_fail_camera_output() {
        let (sender, queue) = sample_queue::channel(3, 100);
        for sample in [
            Sample {
                active: false,
                continuing_h264_picture: false,
                value: 1,
            },
            Sample {
                active: false,
                continuing_h264_picture: false,
                value: 2,
            },
            Sample {
                active: true,
                continuing_h264_picture: true,
                value: 3,
            },
        ] {
            sender.send(sample, 1).unwrap();
        }
        let failure = CameraFailure::default();
        let mut outputs = Vec::new();
        assert!(sample_queue::drain(&queue, &failure, &mut outputs, |sample| Ok(sample.value)).is_ok());
        assert_eq!(outputs, [3]);
        assert!(failure.check().is_ok());
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2567#discussion_r4760598894
    #[test]
    fn encoding_failure_after_h264_output_permanently_fails_camera_output() {
        let (sender, queue) = sample_queue::channel(2, 100);
        for sample in [
            Sample {
                active: true,
                continuing_h264_picture: true,
                value: 1,
            },
            Sample {
                active: true,
                continuing_h264_picture: false,
                value: 2,
            },
        ] {
            sender.send(sample, 1).unwrap();
        }
        let failure = CameraFailure::default();
        let mut outputs = Vec::new();
        assert!(
            sample_queue::drain(&queue, &failure, &mut outputs, |sample| {
                if sample.value == 2 {
                    Err("encoding failed".into())
                } else {
                    Ok(sample.value)
                }
            })
            .is_err()
        );
        assert!(failure.check().is_err());
    }

    // oracle: mutant failing the session when no H.264 picture was lost.
    #[test]
    fn encoding_failure_without_h264_does_not_fail_camera_output() {
        let (sender, queue) = sample_queue::channel(1, 100);
        sender
            .send(
                Sample {
                    active: true,
                    continuing_h264_picture: false,
                    value: 1,
                },
                1,
            )
            .unwrap();
        let failure = CameraFailure::default();
        let mut outputs = Vec::<u8>::new();
        assert!(sample_queue::drain(&queue, &failure, &mut outputs, |_| Err("encoding failed".into())).is_err());
        assert!(failure.check().is_ok());
    }

    // oracle: mutant treating a rejected enqueue as a lost accepted picture.
    #[test]
    fn queue_pressure_does_not_fail_camera_output() {
        let (sender, queue) = sample_queue::channel(1, 100);
        sender
            .send(
                Sample {
                    active: true,
                    continuing_h264_picture: true,
                    value: 1,
                },
                1,
            )
            .unwrap();
        assert!(
            sender
                .send(
                    Sample {
                        active: true,
                        continuing_h264_picture: true,
                        value: 2,
                    },
                    1,
                )
                .is_err()
        );
        let failure = CameraFailure::default();
        let mut outputs = Vec::new();
        assert!(sample_queue::drain(&queue, &failure, &mut outputs, |sample| Ok(sample.value)).is_ok());
        assert_eq!(outputs, [1]);
        assert!(failure.check().is_ok());
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2567#discussion_r4759931785
    #[test]
    fn sample_queue_charges_drained_batches_until_released() {
        let (sender, queue) = sample_queue::channel(sample_queue::CAPACITY, 100);
        sender.send(1, 60).unwrap();
        let sample = queue.try_recv().unwrap();
        assert_eq!(sample.item, 1);
        assert_eq!(sample.charge.size, 60);
        assert!(sender.send(2, 41).is_err());
        drop(sample);
        assert!(sender.send(2, 41).is_ok());
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2567#discussion_r4759931785
    #[test]
    fn sample_queue_releases_reservation_after_failed_enqueue() {
        let (sender, queue) = sample_queue::channel(1, 100);
        sender.send(1, 40).unwrap();
        assert!(sender.send(2, 50).is_err());
        drop(queue.try_recv().unwrap());
        assert!(sender.send(3, 100).is_ok());
    }

    // oracle: mutant reject a maximum-size RDPECAM sample due to DVC fragmentation overhead
    #[test]
    fn sample_queue_budget_accepts_a_maximum_fragmented_camera_sample() {
        use ironrdp::dvc::pdu::{DataPdu, DrdynvcDataPdu};
        use ironrdp::svc::SvcMessage;

        const MAX_SAMPLE_WITH_HEADER: usize = 64 * 1024 * 1024 + 64;
        let mut remaining = MAX_SAMPLE_WITH_HEADER;
        let mut messages = Vec::new();
        while remaining != 0 {
            let size = remaining.min(DrdynvcDataPdu::MAX_DATA_SIZE);
            messages.push(SvcMessage::from(DrdynvcDataPdu::Data(DataPdu::new(1, vec![0; size]))));
            remaining -= size;
        }
        let charge = sample_queue::message_charge::<()>(&messages).unwrap();
        assert!(charge <= sample_queue::BYTE_LIMIT);
    }

    // oracle: reference crates/ironrdp-rdpecam-native/src/media_foundation.rs::CameraDeviceInfo::identity_key
    #[test]
    fn camera_selection_matches_non_ascii_case() {
        let selection = CameraSelection {
            redirect_all: false,
            include: vec!["Cam\u{e9}ra".to_owned()],
        };

        assert!(selection.selects("camera-link", "CAM\u{c9}RA"));
        assert!(selection.selects("CAM\u{c9}RA", "other camera"));
    }

    // oracle: reference crates/ironrdp-client/src/camera.rs::CameraConfig::selects
    #[test]
    fn camera_selection_combines_all_and_named_devices() {
        let all_and_named = CameraSelection {
            redirect_all: true,
            include: vec!["Studio Camera".to_owned()],
        };
        let named_only = CameraSelection {
            redirect_all: false,
            include: vec!["Studio Camera".to_owned()],
        };

        assert!(all_and_named.selects("unlisted symbolic link", "Unlisted Camera"));
        assert!(named_only.selects("camera-link", "studio camera"));
        assert!(!named_only.selects("another-link", "Unlisted Camera"));
    }

    // oracle: reference crates/ironrdp-client/src/camera.rs::CameraConfig::default
    #[test]
    fn camera_selection_is_disabled_by_default() {
        assert!(!CameraSelection::default().is_enabled());
    }

    // oracle: reference crates/ironrdp-client/src/camera.rs::CameraConfig::is_enabled
    #[test]
    fn camera_selection_is_enabled_when_all_is_selected() {
        let selection = CameraSelection {
            redirect_all: true,
            include: Vec::new(),
        };

        assert!(selection.is_enabled());
    }

    // oracle: reference crates/ironrdp-client/src/camera.rs::CameraConfig::is_enabled
    #[test]
    fn camera_selection_is_enabled_when_a_camera_is_named() {
        let selection = CameraSelection {
            redirect_all: false,
            include: vec!["Studio Camera".to_owned()],
        };

        assert!(selection.is_enabled());
    }

    struct SyntheticCamera;

    impl CameraBackend for SyntheticCamera {
        fn activate(&mut self) -> Result<(), ErrorCode> {
            Ok(())
        }

        fn deactivate(&mut self) -> Result<(), ErrorCode> {
            Ok(())
        }

        fn streams(&mut self) -> Result<Vec<StreamDescription>, ErrorCode> {
            Err(ErrorCode::OperationNotSupported)
        }

        fn media_types(&mut self, _stream_index: u8) -> Result<Vec<MediaType>, ErrorCode> {
            Err(ErrorCode::OperationNotSupported)
        }

        fn current_media_type(&mut self, _stream_index: u8) -> Result<MediaType, ErrorCode> {
            Err(ErrorCode::OperationNotSupported)
        }

        fn start_streams(
            &mut self,
            _streams: &[StartStreamInfo],
            _sink: ironrdp_rdpecam::client::SampleSink,
        ) -> Result<(), ErrorCode> {
            Err(ErrorCode::OperationNotSupported)
        }

        fn stop_streams(&mut self) -> Result<(), ErrorCode> {
            Err(ErrorCode::OperationNotSupported)
        }

        fn properties(&mut self) -> Result<Vec<PropertyDescription>, ErrorCode> {
            Ok(Vec::new())
        }

        fn property_value(
            &mut self,
            _property_set: PropertySet,
            _property_id: PropertyId,
        ) -> Result<PropertyValue, ErrorCode> {
            Err(ErrorCode::ItemNotFound)
        }

        fn set_property_value(
            &mut self,
            _property_set: PropertySet,
            _property_id: PropertyId,
            _value: PropertyValue,
        ) -> Result<(), ErrorCode> {
            Err(ErrorCode::OperationNotSupported)
        }

        fn shutdown(&mut self) {}
    }

    fn synthetic_listener(
        device: &RedirectedDevice,
        factory_calls: Arc<AtomicUsize>,
    ) -> DeviceChannelListener<SyntheticCamera> {
        let uplink: SampleUplinkWithLifetime = Arc::new(|_, _, _| Ok(()));
        device.listener_with_lifetime(
            move || {
                factory_calls.fetch_add(1, Ordering::Relaxed);
                Some(SyntheticCamera)
            },
            uplink,
        )
    }

    fn selected_device(session: &ironrdp_rdpecam::CameraRedirectionSession, friendly_name: &str) -> RedirectedDevice {
        session
            .select_device(DeviceDescriptor::new(friendly_name.to_owned(), "RDCamera_Device_0".to_owned()).unwrap())
            .unwrap()
    }

    fn negotiated_enumeration(
        session: &ironrdp_rdpecam::CameraRedirectionSession,
        devices: Vec<RedirectedDevice>,
        channel_id: u32,
    ) -> ironrdp_rdpecam::client::EnumerationClient {
        let mut enumeration = session.enumeration_client(devices).unwrap();
        enumeration.start(channel_id).unwrap();
        let response = encode_vec(&EnumerationPdu::SelectVersionResponse(ProtocolVersion::V1)).unwrap();
        enumeration.process(channel_id, &response).unwrap();
        enumeration
    }

    fn open_synthetic_device_listener(drdynvc: &mut DrdynvcClient, channel_id: u32) {
        let create = encode_vec(&DrdynvcServerPdu::Create(CreateRequestPdu::new(
            channel_id,
            "RDCamera_Device_0".to_owned(),
        )))
        .unwrap();
        drdynvc.process(&create).unwrap();
    }

    fn decode_enumeration_batch(batch: ironrdp::dvc::DvcMessageBatch) -> Vec<EnumerationPdu> {
        batch
            .into_messages()
            .into_iter()
            .map(|message| {
                let pdu = decode::<DrdynvcServerPdu>(&message.encode_unframed_pdu().unwrap()).unwrap();
                let DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(pdu)) = pdu else {
                    panic!("enumeration updates fit in one DVC data PDU");
                };
                decode::<EnumerationPdu>(pdu.data()).unwrap()
            })
            .collect()
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2567#discussion_r4761310860
    #[test]
    fn hotplug_replug_updates_open_enumeration_and_replaces_listener() {
        let session = ironrdp_rdpecam::CameraRedirectionSession::new();
        let old_device = selected_device(&session, "Original camera");
        let old_listener = synthetic_listener(&old_device, Arc::new(AtomicUsize::new(0)));
        let old_probe = synthetic_listener(&old_device, Arc::new(AtomicUsize::new(0)));
        let channel_name = old_device.descriptor().channel_name.clone();
        let mut devices = vec![old_device];
        let mut drdynvc = DrdynvcClient::new();
        drdynvc.attach_listener(old_listener);
        let mut enumeration = negotiated_enumeration(&session, devices.clone(), 41);
        assert!(old_probe.is_available());

        let replacement = selected_device(&session, "Replugged camera");
        let new_factory_calls = Arc::new(AtomicUsize::new(0));
        let replacement_listener = synthetic_listener(&replacement, Arc::clone(&new_factory_calls));
        let changes = vec![
            HotplugChange::Removed {
                channel_name: channel_name.clone(),
            },
            HotplugChange::Added {
                device: replacement.clone(),
                listener: replacement_listener,
            },
        ];
        let device_changes = hotplug::apply_device_changes(changes, &mut devices, |_, listener| {
            drdynvc.attach_listener(listener);
        });

        assert!(!old_probe.is_available());
        assert_eq!(
            devices
                .iter()
                .map(|device| device.descriptor().display_name.as_str())
                .collect::<Vec<_>>(),
            ["Replugged camera"]
        );
        assert!(drdynvc.has_channel_name(&channel_name));

        let batch = hotplug::update_enumeration(device_changes, &mut devices, 41, &mut enumeration)
            .unwrap_or_else(|_| panic!("updating the open enumeration succeeds"))
            .unwrap_or_else(|| panic!("replugging an advertised camera emits enumeration updates"));
        assert_eq!(
            decode_enumeration_batch(batch),
            [
                EnumerationPdu::DeviceRemoved {
                    version: ProtocolVersion::V1,
                    channel_name,
                },
                EnumerationPdu::DeviceAdded {
                    version: ProtocolVersion::V1,
                    device: replacement.descriptor().clone(),
                },
            ]
        );
        assert_eq!(
            enumeration.advertised_channels().collect::<Vec<_>>(),
            ["RDCamera_Device_0"]
        );

        open_synthetic_device_listener(&mut drdynvc, 42);
        assert_eq!(new_factory_calls.load(Ordering::Relaxed), 1);
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2567#discussion_r4761310860
    #[test]
    fn hotplug_while_enumeration_is_closed_is_advertised_on_reopen() {
        let session = ironrdp_rdpecam::CameraRedirectionSession::new();
        let mut drdynvc = DrdynvcClient::new();
        let mut devices = Vec::new();
        let mut closed_enumeration = negotiated_enumeration(&session, Vec::new(), 41);
        ironrdp::dvc::DvcProcessor::close(&mut closed_enumeration, 41);

        let camera = selected_device(&session, "Synthetic camera");
        let factory_calls = Arc::new(AtomicUsize::new(0));
        let listener = synthetic_listener(&camera, Arc::clone(&factory_calls));
        let device_changes = hotplug::apply_device_changes(
            vec![HotplugChange::Added {
                device: camera.clone(),
                listener,
            }],
            &mut devices,
            |_, listener| {
                drdynvc.attach_listener(listener);
            },
        );
        drop(device_changes);
        assert!(drdynvc.has_channel_name(&camera.descriptor().channel_name));

        let reopened = negotiated_enumeration(&session, devices, 43);
        assert_eq!(
            reopened.advertised_channels().collect::<Vec<_>>(),
            ["RDCamera_Device_0"]
        );
        open_synthetic_device_listener(&mut drdynvc, 44);
        assert_eq!(factory_calls.load(Ordering::Relaxed), 1);
    }
}
