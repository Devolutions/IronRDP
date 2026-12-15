//! Local endpoints for audio endpoint redirection (`RDPAUDIO_*` channels).
//!
//! [`NativeEndpointProvider`] lists the host's playback and capture devices for the device enumerator channel, and
//! [`NativePlaybackEndpoint`] and [`NativeCaptureEndpoint`] play and capture one data channel's stream on the device
//! the server selects.

use core::time::Duration;
use std::borrow::Cow;
use std::collections::HashMap;

use ironrdp_rdpaudio::enumerator::{MAX_NAME_CHARS, MAX_PERSISTENT_ID_CHARS};
use ironrdp_rdpaudio::input::CaptureEndpoint;
use ironrdp_rdpaudio::output::PlaybackEndpoint;
use ironrdp_rdpaudio::{AudioDeviceType, AudioEndpoint, AudioEndpointProvider};
use ironrdp_rdpeai::client::{AudioPacketSink, PduResult, RdpeaiCaptureHandler};
use ironrdp_rdpsnd::client::RdpsndClientHandler;
use ironrdp_rdpsnd::pdu::{AudioFormat, AudioFormatFlags, PitchPdu, VolumePdu};
use tracing::{debug, info};

use crate::capture::{CaptureConfig, RdpeaiCaptureBackend};
use crate::cpal::{PlaybackConfig, RdpsndBackend};
use crate::device::{AudioDeviceInfo, DeviceSelector, Direction, list_devices};

/// Lists the host's audio devices as redirectable endpoints.
///
/// The endpoint ID of each endpoint is its device ID as [`list_devices`] reports it, so that
/// [`DeviceSelector::Id`] opens it.
#[derive(Debug, Default)]
pub struct NativeEndpointProvider {
    sync_server_default: bool,
    /// Endpoint IDs the server made its default, by direction.
    server_defaults: HashMap<Direction, String>,
}

impl NativeEndpointProvider {
    /// Creates a provider.
    ///
    /// With `sync_server_default`, the endpoints the server chose as defaults are remembered and marked as default in
    /// later device lists; on Windows they persist across sessions where Windows App keeps them, under
    /// `HKCU\Software\Microsoft\Terminal Server Client\Default\AddIns\AudioDevice`.
    pub fn new(sync_server_default: bool) -> Self {
        let mut server_defaults = HashMap::new();
        if sync_server_default {
            for direction in [Direction::Output, Direction::Input] {
                if let Some(id) = server_default_store::load(direction) {
                    server_defaults.insert(direction, id);
                }
            }
        }
        Self {
            sync_server_default,
            server_defaults,
        }
    }
}

impl AudioEndpointProvider for NativeEndpointProvider {
    fn endpoints(&mut self, device_type: AudioDeviceType) -> Vec<AudioEndpoint> {
        let direction = direction(device_type);
        let devices = list_devices(direction);
        let preferred = self
            .server_defaults
            .get(&direction)
            .map(|endpoint_id| endpoint_id.as_str());
        let endpoints = to_endpoints(&devices, preferred, persistent_id);
        debug!(?device_type, count = endpoints.len(), "Listed audio endpoints");
        endpoints
    }

    fn server_default_changed(&mut self, device_type: AudioDeviceType, endpoint: &AudioEndpoint) {
        if !self.sync_server_default {
            return;
        }
        let direction = direction(device_type);
        info!(
            ?device_type,
            endpoint = endpoint.name,
            "Server chose a default audio device"
        );
        server_default_store::save(direction, &endpoint.endpoint_id);
        self.server_defaults.insert(direction, endpoint.endpoint_id.clone());
    }
}

/// Converts listed devices to endpoints.
///
/// Devices without a persistent ID, as `persistent_id` derives it, are skipped, as Windows App does.
/// When `preferred` names a listed device, it is the default instead of the system default.
/// Names are cut to [`MAX_NAME_CHARS`] UTF-16 code units, and persistent IDs longer than [`MAX_PERSISTENT_ID_CHARS`]
/// are replaced with a hash of themselves, so that they still identify the device.
pub fn to_endpoints(
    devices: &[AudioDeviceInfo],
    preferred: Option<&str>,
    persistent_id: impl Fn(&AudioDeviceInfo) -> Option<String>,
) -> Vec<AudioEndpoint> {
    let preferred = preferred.filter(|preferred| devices.iter().any(|device| device.id == *preferred));
    devices
        .iter()
        .filter_map(|device| {
            let Some(id) = persistent_id(device) else {
                debug!(device = device.id, "Skipping an audio device without a persistent ID");
                return None;
            };
            Some(AudioEndpoint {
                endpoint_id: device.id.clone(),
                name: truncate_utf16(&device.name, MAX_NAME_CHARS),
                persistent_id: fit_persistent_id(id),
                is_default: match preferred {
                    Some(preferred) => device.id == preferred,
                    None => device.is_default,
                },
            })
        })
        .collect()
}

/// Returns the `{GUID}` part of a Windows MMDevice endpoint ID, such as `{0.0.0.00000000}.{GUID}`.
///
/// Windows App sends it as the persistent ID when the endpoint lacks the dedicated property.
pub fn mmdevice_guid(endpoint_id: &str) -> Option<&str> {
    let (_, guid) = endpoint_id.rsplit_once('{')?;
    let guid = endpoint_id.get(endpoint_id.len() - guid.len() - 1..)?;
    (guid.len() == 38 && guid.ends_with('}')).then_some(guid)
}

fn persistent_id(device: &AudioDeviceInfo) -> Option<String> {
    #[cfg(windows)]
    {
        // cpal device IDs are `wasapi:<MMDevice endpoint ID>`.
        let endpoint_id = device.id.strip_prefix("wasapi:")?;
        windows_endpoint::persistent_id(endpoint_id).or_else(|| mmdevice_guid(endpoint_id).map(str::to_owned))
    }
    #[cfg(not(windows))]
    {
        // CoreAudio UIDs and ALSA device names stay the same across sessions.
        Some(device.id.clone())
    }
}

fn fit_persistent_id(id: String) -> String {
    if id.encode_utf16().count() <= MAX_PERSISTENT_ID_CHARS {
        return id;
    }
    // FNV-1a, which is stable across builds and platforms, unlike the standard library hasher.
    let hash = id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{hash:016x}")
}

fn truncate_utf16(value: &str, max_units: usize) -> String {
    let mut units = 0;
    value
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= max_units
        })
        .collect()
}

fn direction(device_type: AudioDeviceType) -> Direction {
    match device_type {
        AudioDeviceType::Playback => Direction::Output,
        AudioDeviceType::Capture => Direction::Input,
    }
}

/// Playback for one `RDPAUDIO_OUTPUT_DATA` channel, switching devices when the server selects one.
#[derive(Debug)]
pub struct NativePlaybackEndpoint {
    backend: RdpsndBackend,
}

impl NativePlaybackEndpoint {
    /// Creates a playback endpoint that starts on `config.device` until the server selects another one.
    pub fn new(config: PlaybackConfig) -> Self {
        Self {
            backend: RdpsndBackend::with_config(config),
        }
    }
}

impl PlaybackEndpoint for NativePlaybackEndpoint {
    fn select_endpoint(&mut self, endpoint: &AudioEndpoint) {
        self.backend
            .select_device(DeviceSelector::Id(endpoint.endpoint_id.clone()));
    }
}

impl RdpsndClientHandler for NativePlaybackEndpoint {
    fn get_flags(&self) -> AudioFormatFlags {
        self.backend.get_flags()
    }

    fn get_formats(&self) -> &[AudioFormat] {
        self.backend.get_formats()
    }

    fn choose_formats(&self, server_formats: &[AudioFormat]) -> Vec<AudioFormat> {
        self.backend.choose_formats(server_formats)
    }

    fn wave(&mut self, format: &AudioFormat, ts: u32, data: Cow<'_, [u8]>) {
        self.backend.wave(format, ts, data);
    }

    fn playback_latency(&self) -> Duration {
        self.backend.playback_latency()
    }

    fn set_volume(&mut self, volume: VolumePdu) {
        self.backend.set_volume(volume);
    }

    fn set_pitch(&mut self, pitch: PitchPdu) {
        self.backend.set_pitch(pitch);
    }

    fn close(&mut self) {
        self.backend.close();
    }
}

/// Capture for one `RDPAUDIO_INPUT_DATA` channel, switching devices when the server selects one.
pub struct NativeCaptureEndpoint {
    backend: RdpeaiCaptureBackend,
}

impl core::fmt::Debug for NativeCaptureEndpoint {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NativeCaptureEndpoint").finish_non_exhaustive()
    }
}

impl NativeCaptureEndpoint {
    /// Creates a capture endpoint that starts on `config.device` until the server selects another one.
    pub fn new(config: CaptureConfig) -> Self {
        Self {
            backend: RdpeaiCaptureBackend::with_config(config),
        }
    }
}

impl CaptureEndpoint for NativeCaptureEndpoint {
    fn select_endpoint(&mut self, endpoint: &AudioEndpoint) {
        self.backend
            .select_device(DeviceSelector::Id(endpoint.endpoint_id.clone()));
    }
}

impl RdpeaiCaptureHandler for NativeCaptureEndpoint {
    fn supported_formats(&self) -> &[AudioFormat] {
        self.backend.supported_formats()
    }

    fn choose_formats(&self, server_formats: &[AudioFormat]) -> Vec<AudioFormat> {
        self.backend.choose_formats(server_formats)
    }

    fn open(
        &mut self,
        capture_format: &AudioFormat,
        encode_format: &AudioFormat,
        packet_size: usize,
        sink: AudioPacketSink,
    ) -> i32 {
        self.backend.open(capture_format, encode_format, packet_size, sink)
    }

    fn set_format(&mut self, encode_format: &AudioFormat, packet_size: usize) -> bool {
        self.backend.set_format(encode_format, packet_size)
    }

    fn set_format_ordered(
        &mut self,
        encode_format: &AudioFormat,
        packet_size: usize,
        confirm: &mut dyn FnMut() -> PduResult<()>,
    ) -> PduResult<bool> {
        self.backend.set_format_ordered(encode_format, packet_size, confirm)
    }

    fn close(&mut self) {
        self.backend.close();
    }
}

#[cfg(windows)]
mod windows_endpoint {
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator};
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ,
    };
    use windows::core::{GUID, HSTRING};

    /// The endpoint property Windows App sends as the persistent ID, `{9637b4b9-11ee-4c35-b43c-7b2452c993cc},1`.
    const PERSISTENT_ID_KEY: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0x9637b4b9_11ee_4c35_b43c_7b2452c993cc),
        pid: 1,
    };

    /// Reads the persistent ID property of an MMDevice endpoint.
    pub(super) fn persistent_id(endpoint_id: &str) -> Option<String> {
        // SAFETY: initializing COM on this thread has no preconditions; a thread already initialized in another
        // apartment model reports RPC_E_CHANGED_MODE, and COM stays usable.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // SAFETY: COM is initialized on this thread.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
        // SAFETY: valid enumerator and a valid wide string ID.
        let device = unsafe { enumerator.GetDevice(&HSTRING::from(endpoint_id)) }.ok()?;
        // SAFETY: valid device.
        let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
        // SAFETY: valid store and a static key.
        let value = unsafe { store.GetValue(&PERSISTENT_ID_KEY) }.ok()?;
        // SAFETY: `value` is a valid PROPVARIANT; an empty one fails the conversion.
        let string = unsafe { PropVariantToStringAlloc(&value) }.ok()?;
        // SAFETY: `string` is a valid NUL-terminated string allocated by COM.
        let id = unsafe { string.to_string() }.ok();
        // SAFETY: frees the allocation `PropVariantToStringAlloc` returned.
        unsafe { CoTaskMemFree(Some(string.0.cast_const().cast())) };
        id.filter(|id| !id.is_empty())
    }
}

/// Where the endpoints the server chose as defaults persist across sessions.
mod server_default_store {
    use crate::device::Direction;

    #[cfg(windows)]
    const KEY: &str = r"Software\Microsoft\Terminal Server Client\Default\AddIns\AudioDevice";

    #[cfg(windows)]
    fn value_name(direction: Direction) -> &'static str {
        match direction {
            Direction::Output => "DefaultRemotePlaybackDevice",
            Direction::Input => "DefaultRemoteCaptureDevice",
        }
    }

    /// Returns the device ID of the remembered default, as [`crate::list_devices`] reports it.
    #[cfg(windows)]
    pub(super) fn load(direction: Direction) -> Option<String> {
        use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
        use windows::core::HSTRING;

        let key = HSTRING::from(KEY);
        let name = HSTRING::from(value_name(direction));
        let mut buffer = [0u16; 512];
        let mut size = u32::try_from(size_of_val(&buffer)).expect("small buffer");
        // SAFETY: valid key and value names; `buffer` holds `size` writable bytes.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &key,
                &name,
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        if status.is_err() {
            return None;
        }
        let units = usize::try_from(size).ok()? / 2;
        let value = String::from_utf16_lossy(buffer.get(..units)?);
        let value = value.trim_end_matches('\0');
        // Windows App stores the MMDevice endpoint ID; cpal prefixes it with its host.
        (!value.is_empty()).then(|| format!("wasapi:{value}"))
    }

    #[cfg(windows)]
    pub(super) fn save(direction: Direction, device_id: &str) {
        use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};
        use windows::core::HSTRING;

        let Some(endpoint_id) = device_id.strip_prefix("wasapi:") else {
            return;
        };
        let key = HSTRING::from(KEY);
        let name = HSTRING::from(value_name(direction));
        let data: Vec<u16> = endpoint_id.encode_utf16().chain(Some(0)).collect();
        let Ok(size) = u32::try_from(data.len() * 2) else {
            return;
        };
        // SAFETY: valid key and value names; `data` holds `size` readable bytes.
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &key,
                &name,
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                size,
            )
        };
        if let Err(error) = status.ok() {
            tracing::warn!(%error, "Failed to remember the server's default audio device");
        }
    }

    #[cfg(not(windows))]
    pub(super) fn load(_direction: Direction) -> Option<String> {
        None
    }

    #[cfg(not(windows))]
    pub(super) fn save(_direction: Direction, _device_id: &str) {}
}
