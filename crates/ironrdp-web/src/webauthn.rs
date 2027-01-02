//! Raw [MS-RDPEWA] (`WebAuthN_Channel`) dynamic virtual channel relay for native hosts.
//!
//! Browsers cannot forward arbitrary relying-party WebAuthn ceremonies because of W3C same-origin
//! `rpId` binding, so this channel is registered only when a native host supplies
//! `webauthn_callback`. Every open, data, and close event crosses to the host as raw bytes, and
//! the host replies through `webauthn_reply`.
//!
//! [MS-RDPEWA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpewa/

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures_channel::mpsc;
use ironrdp::dvc::{
    DvcChannelListener, DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor, DynamicChannelId, encode_dvc_messages,
};
use ironrdp_core::{Encode, EncodeResult, WriteCursor, ensure_size, impl_as_any};
use ironrdp_pdu::PduResult;
use ironrdp_svc::{ChannelFlags, SvcMessage};
use tracing::{debug, warn};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;

use crate::session::RdpInputEvent;

/// DVC channel name per [MS-RDPEWA].
pub(crate) const CHANNEL_NAME: &str = "WebAuthN_Channel";

/// Upper bound on a single [MS-RDPEWA] message in either direction, matching `ironrdp-rdpewa`.
const MAX_PAYLOAD_BYTES: usize = 256 * 1024;

/// Tracks which `WebAuthN_Channel` dynamic channel IDs are currently open.
///
/// The session loop checks this set before sending a `webauthn_reply`, preventing replies from
/// targeting arbitrary dynamic channels or closed channel IDs.
#[derive(Clone, Default)]
pub(crate) struct WebAuthnOpenChannels(Arc<Mutex<HashSet<u32>>>);

impl WebAuthnOpenChannels {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, HashSet<u32>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn insert(&self, channel_id: u32) {
        self.lock().insert(channel_id);
    }

    fn remove(&self, channel_id: u32) {
        self.lock().remove(&channel_id);
    }

    pub(crate) fn contains(&self, channel_id: u32) -> bool {
        self.lock().contains(&channel_id)
    }
}

/// Channel lifecycle and payload events forwarded from the server to the native host.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WebAuthnMessage {
    Open { channel_id: u32 },
    Data { channel_id: u32, data: Vec<u8> },
    Close { channel_id: u32 },
}

impl WebAuthnMessage {
    pub(crate) fn to_js(&self) -> JsValue {
        let obj = js_sys::Object::new();
        let set = |key: &str, value: JsValue| {
            let _ = js_sys::Reflect::set(&obj, &JsValue::from_str(key), &value);
        };
        match self {
            Self::Open { channel_id } => {
                set("op", JsValue::from_str("open"));
                set("channelId", JsValue::from(*channel_id));
            }
            Self::Data { channel_id, data } => {
                set("op", JsValue::from_str("data"));
                set("channelId", JsValue::from(*channel_id));
                set("data", js_sys::Uint8Array::from(data.as_slice()).into());
            }
            Self::Close { channel_id } => {
                set("op", JsValue::from_str("close"));
                set("channelId", JsValue::from(*channel_id));
            }
        }
        obj.into()
    }
}

/// Raw [MS-RDPEWA] response payload sent from the native host back to the server.
#[derive(Debug)]
pub(crate) struct WebAuthnReply {
    channel_id: u32,
    data: Vec<u8>,
}

impl WebAuthnReply {
    pub(crate) fn new(channel_id: u32, data: Vec<u8>) -> anyhow::Result<Self> {
        if data.len() > MAX_PAYLOAD_BYTES {
            return Err(anyhow::anyhow!("webauthn reply exceeds {MAX_PAYLOAD_BYTES} bytes"));
        }
        Ok(Self { channel_id, data })
    }

    pub(crate) fn channel_id(&self) -> u32 {
        self.channel_id
    }

    pub(crate) fn from_js(value: JsValue) -> anyhow::Result<Self> {
        let obj = value
            .dyn_into::<js_sys::Object>()
            .map_err(|_| anyhow::anyhow!("webauthn reply must be an object"))?;
        let raw_id = js_sys::Reflect::get(&obj, &JsValue::from_str("channelId"))
            .map_err(|e| anyhow::anyhow!("get `channelId`: {e:?}"))?;
        let num = raw_id
            .as_f64()
            .ok_or_else(|| anyhow::anyhow!("webauthn reply `channelId` must be a number"))?;
        if !num.is_finite() || num.fract() != 0.0 || !(0.0..=f64::from(u32::MAX)).contains(&num) {
            return Err(anyhow::anyhow!("webauthn reply `channelId` must be a u32 integer"));
        }
        #[expect(
            clippy::as_conversions,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "channelId is validated as an integral value in 0..=u32::MAX"
        )]
        let channel_id = num as u32;

        let raw_data =
            js_sys::Reflect::get(&obj, &JsValue::from_str("data")).map_err(|e| anyhow::anyhow!("get `data`: {e:?}"))?;
        let array = raw_data
            .dyn_into::<js_sys::Uint8Array>()
            .map_err(|_| anyhow::anyhow!("webauthn reply `data` must be a Uint8Array"))?;
        let len = usize::try_from(array.length()).map_err(|_| anyhow::anyhow!("webauthn reply too large"))?;
        if len > MAX_PAYLOAD_BYTES {
            return Err(anyhow::anyhow!("webauthn reply exceeds {MAX_PAYLOAD_BYTES} bytes"));
        }
        Self::new(channel_id, array.to_vec())
    }

    pub(crate) fn into_messages(self) -> anyhow::Result<Vec<SvcMessage>> {
        encode_dvc_messages(
            self.channel_id,
            vec![Box::new(RawWebAuthnDvcMessage(self.data))],
            ChannelFlags::empty(),
        )
        .map_err(|e| anyhow::anyhow!("encode WebAuthn DVC message: {e}"))
    }
}

struct RawWebAuthnDvcMessage(Vec<u8>);

impl Encode for RawWebAuthnDvcMessage {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "WebAuthnRawDvcMessage"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for RawWebAuthnDvcMessage {}

/// Recreatable DRDYNVC listener for `WebAuthN_Channel` (Windows opens and closes the channel per RPC).
pub(crate) struct WebAuthnChannelListener {
    tx: mpsc::UnboundedSender<RdpInputEvent>,
    open_channels: WebAuthnOpenChannels,
}

impl WebAuthnChannelListener {
    pub(crate) fn new(tx: mpsc::UnboundedSender<RdpInputEvent>) -> (Self, WebAuthnOpenChannels) {
        let open_channels = WebAuthnOpenChannels::new();
        let listener = Self {
            tx,
            open_channels: open_channels.clone(),
        };
        (listener, open_channels)
    }
}

impl DvcChannelListener for WebAuthnChannelListener {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn create(&mut self, _channel_id: DynamicChannelId) -> Option<Box<dyn DvcClientProcessor>> {
        Some(Box::new(WebAuthnChannel {
            tx: self.tx.clone(),
            open_channels: self.open_channels.clone(),
        }))
    }
}

struct WebAuthnChannel {
    tx: mpsc::UnboundedSender<RdpInputEvent>,
    open_channels: WebAuthnOpenChannels,
}

impl_as_any!(WebAuthnChannel);

impl DvcProcessor for WebAuthnChannel {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn max_message_size(&self) -> Option<usize> {
        Some(MAX_PAYLOAD_BYTES)
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        debug!(channel_id, "WebAuthN_Channel opened");
        self.open_channels.insert(channel_id);
        if self
            .tx
            .unbounded_send(RdpInputEvent::WebAuthn(WebAuthnMessage::Open { channel_id }))
            .is_err()
        {
            warn!(channel_id, "WebAuthN_Channel open dropped: session loop gone");
        }
        Ok(Vec::new())
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        if self
            .tx
            .unbounded_send(RdpInputEvent::WebAuthn(WebAuthnMessage::Data {
                channel_id,
                data: payload.to_vec(),
            }))
            .is_err()
        {
            warn!(channel_id, "WebAuthN_Channel payload dropped: session loop gone");
        }
        Ok(Vec::new())
    }

    fn close(&mut self, channel_id: u32) {
        debug!(channel_id, "WebAuthN_Channel closed");
        self.open_channels.remove(channel_id);
        let _ = self
            .tx
            .unbounded_send(RdpInputEvent::WebAuthn(WebAuthnMessage::Close { channel_id }));
    }
}

impl DvcClientProcessor for WebAuthnChannel {}

#[cfg(test)]
mod tests {
    use super::*;

    fn next_webauthn_message(rx: &mut mpsc::UnboundedReceiver<RdpInputEvent>) -> WebAuthnMessage {
        match rx.try_recv().expect("queued event") {
            RdpInputEvent::WebAuthn(message) => message,
            _ => panic!("expected WebAuthn event"),
        }
    }

    #[test]
    fn listener_exposes_ms_rdpewa_channel_name_and_payload_limit() {
        // oracle: spec MS-RDPEWA §1 / ironrdp-rdpewa CHANNEL_NAME and 256 KiB server limit.
        let (tx, _rx) = mpsc::unbounded();
        let (mut listener, _) = WebAuthnChannelListener::new(tx);

        assert_eq!(listener.channel_name(), "WebAuthN_Channel");
        let channel = listener.create(1).expect("listener creates channel processor");
        assert_eq!(channel.channel_name(), "WebAuthN_Channel");
        assert_eq!(channel.max_message_size(), Some(256 * 1024));
    }

    #[test]
    fn channel_lifecycle_emits_events_and_tracks_open_channels() {
        // oracle: concurrent WebAuthN_Channel opens must remain tracked independently until each closes.
        let (tx, mut rx) = mpsc::unbounded();
        let (mut listener, open_channels) = WebAuthnChannelListener::new(tx);

        let mut first = listener.create(10).expect("first channel");
        let mut second = listener.create(20).expect("second channel");

        assert!(first.start(10).expect("start first").is_empty());
        assert!(second.start(20).expect("start second").is_empty());
        assert!(open_channels.contains(10));
        assert!(open_channels.contains(20));

        assert!(first.process(10, &[1, 2, 3]).expect("process first").is_empty());
        first.close(10);
        assert!(!open_channels.contains(10));
        assert!(open_channels.contains(20));

        assert_eq!(next_webauthn_message(&mut rx), WebAuthnMessage::Open { channel_id: 10 });
        assert_eq!(next_webauthn_message(&mut rx), WebAuthnMessage::Open { channel_id: 20 });
        assert_eq!(
            next_webauthn_message(&mut rx),
            WebAuthnMessage::Data {
                channel_id: 10,
                data: vec![1, 2, 3],
            }
        );
        assert_eq!(
            next_webauthn_message(&mut rx),
            WebAuthnMessage::Close { channel_id: 10 }
        );

        second.close(20);
        assert!(!open_channels.contains(20));
        assert_eq!(
            next_webauthn_message(&mut rx),
            WebAuthnMessage::Close { channel_id: 20 }
        );
    }

    #[test]
    fn reply_encodes_single_and_fragmented_dvc_messages() {
        // oracle: DRDYNVC splits payloads larger than MAX_DATA_SIZE across multiple SVC messages.
        let small = WebAuthnReply::new(7, vec![0xaa; 16]).expect("small reply");
        assert_eq!(small.channel_id(), 7);
        assert_eq!(small.into_messages().expect("encode small").len(), 1);

        let large = WebAuthnReply::new(7, vec![0xbb; 4096]).expect("large reply");
        assert!(large.into_messages().expect("encode large").len() > 1);
    }

    #[test]
    fn reply_rejects_payload_over_limit() {
        // oracle: mutant accepting replies larger than MAX_PAYLOAD_BYTES (256 KiB).
        assert!(WebAuthnReply::new(7, vec![0; MAX_PAYLOAD_BYTES]).is_ok());
        assert!(WebAuthnReply::new(7, vec![0; MAX_PAYLOAD_BYTES + 1]).is_err());
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use wasm_bindgen_test::wasm_bindgen_test;

    use super::*;

    fn field(value: &JsValue, name: &str) -> JsValue {
        js_sys::Reflect::get(value, &JsValue::from_str(name)).expect("read field")
    }

    fn keys(value: &JsValue) -> Vec<String> {
        let mut names: Vec<_> = js_sys::Object::keys(value.unchecked_ref::<js_sys::Object>())
            .iter()
            .map(|key| key.as_string().expect("string key"))
            .collect();
        names.sort();
        names
    }

    fn reply_object(channel_id: JsValue, data: JsValue) -> JsValue {
        let obj = js_sys::Object::new();
        js_sys::Reflect::set(&obj, &JsValue::from_str("channelId"), &channel_id).expect("set channelId");
        js_sys::Reflect::set(&obj, &JsValue::from_str("data"), &data).expect("set data");
        obj.into()
    }

    #[wasm_bindgen_test]
    fn to_js_formats_open_data_and_close_events() {
        // oracle: mutant renaming discriminators or fields in the webauthn_callback contract.
        let open = WebAuthnMessage::Open { channel_id: 7 }.to_js();
        assert_eq!(keys(&open), ["channelId", "op"]);
        assert_eq!(field(&open, "op"), "open");
        assert_eq!(field(&open, "channelId"), 7);

        let data = WebAuthnMessage::Data {
            channel_id: 7,
            data: vec![1, 2, 3],
        }
        .to_js();
        assert_eq!(keys(&data), ["channelId", "data", "op"]);
        assert_eq!(field(&data, "op"), "data");
        assert_eq!(field(&data, "channelId"), 7);
        let bytes = field(&data, "data")
            .dyn_into::<js_sys::Uint8Array>()
            .expect("Uint8Array data");
        assert_eq!(bytes.to_vec(), vec![1, 2, 3]);

        let close = WebAuthnMessage::Close { channel_id: 7 }.to_js();
        assert_eq!(keys(&close), ["channelId", "op"]);
        assert_eq!(field(&close, "op"), "close");
        assert_eq!(field(&close, "channelId"), 7);
    }

    #[wasm_bindgen_test]
    fn from_js_validates_reply_contract() {
        // oracle: mutant accepting non-objects, invalid channelId integers, non-Uint8Array data, or oversized payloads.
        let valid_data = js_sys::Uint8Array::from(&[9u8, 8, 7][..]);
        let parsed =
            WebAuthnReply::from_js(reply_object(JsValue::from(42u32), valid_data.into())).expect("valid reply");
        assert_eq!(parsed.channel_id(), 42);
        assert_eq!(parsed.data, vec![9, 8, 7]);

        let empty = || js_sys::Uint8Array::new_with_length(0).into();
        assert!(WebAuthnReply::from_js(JsValue::NULL).is_err());
        assert!(WebAuthnReply::from_js(reply_object(JsValue::from(-1i32), empty())).is_err());
        assert!(WebAuthnReply::from_js(reply_object(JsValue::from_f64(1.5), empty())).is_err());
        assert!(WebAuthnReply::from_js(reply_object(JsValue::from_f64(f64::NAN), empty())).is_err());
        assert!(WebAuthnReply::from_js(reply_object(JsValue::from_f64(f64::from(u32::MAX) + 1.0), empty())).is_err());
        assert!(WebAuthnReply::from_js(reply_object(JsValue::from(1u32), JsValue::from_str("nope"))).is_err());

        let oversized_len = u32::try_from(MAX_PAYLOAD_BYTES + 1).expect("fits in u32");
        let oversized = js_sys::Uint8Array::new_with_length(oversized_len);
        assert!(WebAuthnReply::from_js(reply_object(JsValue::from(1u32), oversized.into())).is_err());
    }
}
