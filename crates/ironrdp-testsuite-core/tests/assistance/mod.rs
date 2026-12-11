mod encomsp;
mod invitation;
mod remdesk;
mod samples;

use std::sync::{Arc, Mutex};

use ironrdp_core::decode;
use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
use ironrdp_svc::{StaticVirtualChannel, SvcMessage};

/// Chunks `messages` as a static channel sends them, asserts that every chunk carries `CHANNEL_FLAG_SHOW_PROTOCOL`, and
/// returns the number of chunks.
fn assert_show_protocol(messages: Vec<SvcMessage>) -> usize {
    let chunks = StaticVirtualChannel::chunkify(messages).expect("chunk messages");
    for chunk in &chunks {
        let header = decode::<ChannelPduHeader>(chunk.filled()).expect("decode channel header");
        assert!(header.flags.contains(ChannelControlFlags::FLAG_SHOW_PROTOCOL));
    }
    chunks.len()
}

/// Handler that records every event it receives, shared between clones.
#[derive(Debug, Clone)]
struct Recorder<T>(Arc<Mutex<Vec<T>>>);

impl<T> Default for Recorder<T> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<T> Recorder<T> {
    fn push(&self, value: impl Into<T>) {
        self.0.lock().unwrap().push(value.into());
    }

    fn take(&self) -> Vec<T> {
        core::mem::take(&mut *self.0.lock().unwrap())
    }
}

/// FreeRDP's sample invitation password for [`samples::INCIDENT_FILE_TYPE1`].
const TYPE1_PASSWORD: &str = "Password1";
/// The PassStub of [`samples::INCIDENT_FILE_TYPE1`] encrypted with [`TYPE1_PASSWORD`], as FreeRDP's test expects.
const TYPE1_ENCRYPTED_PASS_STUB: [u8; 32] = [
    0x3c, 0x9c, 0xae, 0x0b, 0xce, 0x7a, 0xb1, 0x5c, 0x8a, 0xac, 0x01, 0xd6, 0x76, 0x04, 0x5e, 0xdf, 0x3f, 0xfa, 0xf0,
    0x92, 0xe2, 0xde, 0x36, 0x8a, 0x20, 0x17, 0xe6, 0x8a, 0x0d, 0xed, 0x7c, 0x90,
];

/// FreeRDP's sample invitation password for [`samples::INCIDENT_FILE_TYPE2`].
const TYPE2_PASSWORD: &str = "48BJQ853X3B4";
/// The PassStub of [`samples::INCIDENT_FILE_TYPE2`] encrypted with [`TYPE2_PASSWORD`], as FreeRDP's test expects.
const TYPE2_ENCRYPTED_PASS_STUB: [u8; 32] = [
    0x77, 0x7d, 0xfa, 0xae, 0x90, 0x28, 0x12, 0x4d, 0xd0, 0x2e, 0xde, 0x80, 0x14, 0x22, 0x1b, 0x4a, 0xd1, 0xf4, 0xec,
    0x13, 0x85, 0x39, 0xd7, 0x33, 0xac, 0x76, 0x78, 0x95, 0xb2, 0xd8, 0x57, 0xd9,
];

/// FreeRDP's sample invitation password for [`samples::INCIDENT_FILE_TYPE2_LONG`].
const TYPE2_LONG_PASSWORD: &str = "4X638PTVZTKZ";
/// The PassStub of [`samples::INCIDENT_FILE_TYPE2_LONG`] encrypted with [`TYPE2_LONG_PASSWORD`], as FreeRDP's test expects.
const TYPE2_LONG_ENCRYPTED_PASS_STUB: [u8; 32] = [
    0x15, 0x20, 0x04, 0x96, 0xaf, 0x33, 0xc6, 0xe0, 0x1b, 0xbf, 0x4a, 0x15, 0xc9, 0xc1, 0xb8, 0x71, 0x44, 0x3f, 0x2e,
    0x93, 0xa8, 0x82, 0x35, 0x2b, 0x24, 0x08, 0x06, 0x55, 0x16, 0x4e, 0x9d, 0x3b,
];
