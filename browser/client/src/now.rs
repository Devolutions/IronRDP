//! The client end of NOW-BROWSER's tab class: asks the server to leave the tab strip and toolbar to this window, follows
//! every tab's state, and sends what the user does with the chrome as tab commands.
//!
//! The client opens the channel with its capability set. A server that grants NOW_BROWSER_CAP_TAB_CLIENT_CHROME
//! draws only the page; one that does not, or that never opens the channel, keeps drawing its own chrome, and the
//! window then shows the remote desktop alone.

use std::sync::{Arc, Mutex};

use ironrdp_client::rdp::{RdpInputEvent, RdpInputSender};
use ironrdp_core::{Encode, EncodeResult, WriteCursor, ensure_size, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::PduResult;
use ironrdp_svc::ChannelFlags;
use now_browser_pdu::now_proto_pdu::ironrdp_core as now_core;
use now_browser_pdu::{
    NowBrowserCapsetMsg, NowBrowserMessage, NowBrowserTabCaps, NowBrowserTabCommandMsg, NowBrowserTabStateMsg,
};

/// The four-byte size and the class, type and flags in front of every NOW-BROWSER message body.
const HEADER_SIZE: usize = 8;

/// What the window learns from the channel.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// The server answered the capabilities: whether this window draws the chrome.
    Chrome(bool),
    /// A tab's state, with the fields that changed since its last state.
    Tab(NowBrowserTabStateMsg),
    /// A tab went away.
    Closed(u32),
    /// Every tab follows anew: forget them all.
    Resync,
    /// The channel closed: the server draws the chrome again.
    Gone,
}

/// Where the processor hands what the server says.
pub type Deliver = Arc<dyn Fn(Update) + Send + Sync>;

/// The tab capabilities this window asks for.
pub const CAPS: NowBrowserTabCaps = NowBrowserTabCaps::CLIENT_CHROME.union(NowBrowserTabCaps::STATE);

/// The window's handle on the channel: it sends tab commands while the channel is open.
#[derive(Clone, Default)]
pub struct Link {
    channel: Arc<Mutex<Option<u32>>>,
}

impl Link {
    /// The processor the session registers, which hands what the server says to `deliver`.
    pub fn processor(&self, deliver: Arc<dyn Fn(Update) + Send + Sync>) -> Processor {
        Processor {
            channel: Arc::clone(&self.channel),
            deliver,
            buffer: Vec::new(),
            asked: None,
        }
    }

    /// Sends `command` to the server, or drops it when the channel is closed.
    pub fn send(&self, input: &RdpInputSender, command: NowBrowserTabCommandMsg) {
        let Some(channel_id) = *self.channel.lock().expect("channel lock poisoned") else {
            tracing::debug!("Tab command dropped: the browser channel is closed");
            return;
        };
        let result = encode(&NowBrowserMessage::TabCommand(command))
            .and_then(|message| Ok(encode_dvc_messages(channel_id, vec![message], ChannelFlags::empty())?))
            .and_then(|messages| {
                input
                    .try_send(RdpInputEvent::SendDvcMessages { channel_id, messages })
                    .map_err(|error| anyhow::anyhow!("{error}"))
            });
        if let Err(error) = result {
            tracing::warn!(error = format!("{error:#}"), "Tab command could not be sent");
        }
    }
}

/// The dynamic channel processor for NOW-BROWSER.
pub struct Processor {
    channel: Arc<Mutex<Option<u32>>>,
    deliver: Arc<dyn Fn(Update) + Send + Sync>,
    /// Bytes of a message split across DVC messages.
    buffer: Vec<u8>,
    /// The capabilities sent, until the server answers them.
    asked: Option<NowBrowserCapsetMsg>,
}

impl_as_any!(Processor);

impl Processor {
    /// Applies one message from the server and returns the replies.
    fn handle(&mut self, message: NowBrowserMessage) -> Vec<NowBrowserMessage> {
        match message {
            NowBrowserMessage::Capset(reply) => {
                let Some(asked) = self.asked.take() else {
                    tracing::warn!("Browser channel capabilities arrived twice");
                    return Vec::new();
                };
                let granted = match asked.check_reply(&reply) {
                    Ok(()) => reply.tab_caps().contains(NowBrowserTabCaps::CLIENT_CHROME),
                    Err(error) => {
                        tracing::warn!(%error, "Browser channel reply is not one this client can use");
                        false
                    }
                };
                tracing::info!(server = %reply.client_name, tabs = ?reply.tab_caps(), "Browser channel negotiated");
                (self.deliver)(Update::Chrome(granted));
                Vec::new()
            }
            NowBrowserMessage::TabState(state) => {
                (self.deliver)(Update::Tab(state));
                Vec::new()
            }
            NowBrowserMessage::TabClosed(closed) => {
                (self.deliver)(Update::Closed(closed.tab_id));
                Vec::new()
            }
            NowBrowserMessage::Resync(_) => {
                (self.deliver)(Update::Resync);
                Vec::new()
            }
            NowBrowserMessage::Heartbeat(heartbeat) => vec![NowBrowserMessage::Heartbeat(heartbeat)],
            NowBrowserMessage::Close(_) => {
                self.gone();
                Vec::new()
            }
            other => {
                tracing::debug!(message = ?other, "Ignored browser channel message");
                Vec::new()
            }
        }
    }

    fn gone(&mut self) {
        if self.channel.lock().expect("channel lock poisoned").take().is_some() {
            (self.deliver)(Update::Gone);
        }
        self.asked = None;
        self.buffer.clear();
    }
}

impl DvcProcessor for Processor {
    fn channel_name(&self) -> &str {
        now_browser_pdu::CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        *self.channel.lock().expect("channel lock poisoned") = Some(channel_id);
        self.buffer.clear();
        let capset =
            NowBrowserCapsetMsg::new(concat!("Devolutions Browser ", env!("CARGO_PKG_VERSION"))).with_tab_caps(CAPS);
        self.asked = Some(capset.clone());
        tracing::debug!(channel_id, "Browser channel opened");
        encode(&NowBrowserMessage::Capset(capset))
            .map(|message| vec![message])
            .map_err(|error| ironrdp_pdu::pdu_other_err!("NowBrowserMessage", source: std::io::Error::other(error.to_string())))
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.buffer.extend_from_slice(payload);
        let mut replies = Vec::new();
        loop {
            match take_message(&mut self.buffer) {
                Ok(Some(message)) => replies.extend(self.handle(message)),
                Ok(None) => break,
                Err(error) => {
                    // A server this client cannot follow keeps its own chrome.
                    tracing::warn!(error = format!("{error:#}"), "Malformed browser channel message");
                    self.gone();
                    break;
                }
            }
        }
        replies
            .iter()
            .map(|message| {
                encode(message).map_err(|error| {
                    ironrdp_pdu::pdu_other_err!("NowBrowserMessage", source: std::io::Error::other(error.to_string()))
                })
            })
            .collect()
    }

    fn close(&mut self, _channel_id: u32) {
        tracing::debug!("Browser channel closed");
        self.gone();
    }
}

impl DvcClientProcessor for Processor {}

fn encode(message: &NowBrowserMessage) -> anyhow::Result<DvcMessage> {
    let bytes = now_core::encode_vec(message).map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(Box::new(Raw(bytes)))
}

/// Removes and decodes the first whole message of `buffer`, if it holds one.
fn take_message(buffer: &mut Vec<u8>) -> anyhow::Result<Option<NowBrowserMessage>> {
    use now_core::Decode as _;

    let Some(size) = buffer.get(..4) else {
        return Ok(None);
    };
    let size = u32::from_le_bytes(size.try_into().expect("four bytes"));
    anyhow::ensure!(
        size <= now_browser_pdu::DEFAULT_MAX_MESSAGE_SIZE,
        "message of {size} bytes is too large"
    );
    let total = HEADER_SIZE + usize::try_from(size)?;
    if buffer.len() < total {
        return Ok(None);
    }
    let message = NowBrowserMessage::decode(&mut now_core::ReadCursor::new(&buffer[..total]));
    buffer.drain(..total);
    message.map(Some).map_err(|error| anyhow::anyhow!("{error}"))
}

/// One NOW-BROWSER message, encoded.
struct Raw(Vec<u8>);

impl Encode for Raw {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.0.len());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "NowBrowserMessage"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for Raw {}

#[cfg(test)]
mod tests {
    use now_browser_pdu::NowBrowserResyncMsg;

    use super::*;

    fn bytes(message: &DvcMessage) -> Vec<u8> {
        let mut bytes = vec![0; message.size()];
        message.encode(&mut WriteCursor::new(&mut bytes)).expect("encode");
        bytes
    }

    fn processor() -> (Link, Processor, Arc<Mutex<Vec<Update>>>) {
        let link = Link::default();
        let updates = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&updates);
        let processor = link.processor(Arc::new(move |update| seen.lock().unwrap().push(update)));
        (link, processor, updates)
    }

    fn server_reply(caps: NowBrowserTabCaps) -> Vec<u8> {
        let server = NowBrowserCapsetMsg::new("ironrdp-browser").with_tab_caps(caps);
        let client = NowBrowserCapsetMsg::new("Devolutions Browser").with_tab_caps(CAPS);
        let reply = client.negotiate(&server).expect("negotiate");
        now_core::encode_vec(&NowBrowserMessage::Capset(reply)).expect("encode")
    }

    // oracle: NOW-BROWSER capability negotiation: the client sends its capability set first, and the server's reply
    // holds the flags both sides support; NOW_BROWSER_CAP_TAB_CLIENT_CHROME then means the client draws the chrome
    // mutant: the client claiming the chrome without the server's grant, or keeping it after the channel closed
    #[test]
    fn the_window_draws_the_chrome_only_when_the_server_grants_it() {
        let (link, mut processor, updates) = processor();
        let started = processor.start(9).expect("start");
        let mut sent = bytes(&started[0]);
        let NowBrowserMessage::Capset(capset) = take_message(&mut sent).expect("decode").expect("whole") else {
            panic!("expected the capabilities first");
        };
        assert_eq!(capset.tab_caps(), CAPS);
        assert!(
            capset.prompt_caps().is_empty(),
            "prompts stay in the server's bottom bar"
        );
        assert_eq!(*link.channel.lock().unwrap(), Some(9));

        processor
            .process(9, &server_reply(NowBrowserTabCaps::STATE))
            .expect("reply");
        assert_eq!(updates.lock().unwrap().as_slice(), [Update::Chrome(false)]);

        let (_link, mut processor, updates) = processor_with_grant();
        processor.close(9);
        assert_eq!(updates.lock().unwrap().as_slice(), [Update::Chrome(true), Update::Gone]);
    }

    fn processor_with_grant() -> (Link, Processor, Arc<Mutex<Vec<Update>>>) {
        let (link, mut processor, updates) = processor();
        processor.start(9).expect("start");
        processor.process(9, &server_reply(CAPS)).expect("reply");
        (link, processor, updates)
    }

    // oracle: NOW_BROWSER_TAB_STATE_MSG and NOW_BROWSER_TAB_CLOSED_MSG reach the window; a message may arrive split
    // across DVC messages
    // mutant: a split message dropped, or a resync not passed on
    #[test]
    fn tab_states_reach_the_window_whole() {
        let (_link, mut processor, updates) = processor_with_grant();
        let mut state = NowBrowserTabStateMsg::new(now_browser_pdu::NowBrowserContext {
            tab_id: 4,
            document_id: 0,
        });
        "Example".clone_into(&mut state.title);
        let encoded = now_core::encode_vec(&NowBrowserMessage::TabState(state.clone())).expect("encode");
        processor.process(9, &encoded[..7]).expect("first part");
        processor.process(9, &encoded[7..]).expect("second part");
        let resync = now_core::encode_vec(&NowBrowserMessage::Resync(NowBrowserResyncMsg)).expect("encode");
        processor.process(9, &resync).expect("resync");
        assert_eq!(
            updates.lock().unwrap().as_slice(),
            [Update::Chrome(true), Update::Tab(state), Update::Resync]
        );
    }
}
