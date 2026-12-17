//! The client end of NOW-BROWSER: asks the server to leave the tab strip and toolbar to this window, follows every
//! tab's state, sends what the user does with the chrome as tab commands, and takes the questions pages ask.
//!
//! The client opens the channel with its capability set. A server that grants NOW_BROWSER_CAP_TAB_CLIENT_CHROME
//! draws only the page; one that does not, or that never opens the channel, keeps drawing its own chrome, and the
//! window then shows the remote desktop alone. A server that grants prompt capabilities hands this window the
//! questions of those kinds, which it answers; the others stay in the server's bottom bar. Status text, find in page,
//! tabs' history and the downloads each come with their own capability.

use std::sync::{Arc, Mutex};

use ironrdp_client::rdp::{RdpInputEvent, RdpInputSender};
use ironrdp_core::{Encode, EncodeResult, WriteCursor, ensure_size, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::PduResult;
use ironrdp_svc::ChannelFlags;
use now_browser_pdu::now_proto_pdu::ironrdp_core as now_core;
use now_browser_pdu::{
    NowBrowserCapsetMsg, NowBrowserDecision, NowBrowserDownloadAction, NowBrowserDownloadActionMsg,
    NowBrowserDownloadCaps, NowBrowserDownloadStateMsg, NowBrowserMessage, NowBrowserPromptAnswer,
    NowBrowserPromptCaps, NowBrowserPromptReqMsg, NowBrowserPromptRspMsg, NowBrowserTabCaps, NowBrowserTabCommandMsg,
    NowBrowserTabFindResultMsg, NowBrowserTabHistoryReqMsg, NowBrowserTabHistoryRspMsg, NowBrowserTabStateMsg,
};

/// The four-byte size and the class, type and flags in front of every NOW-BROWSER message body.
const HEADER_SIZE: usize = 8;

/// What the server leaves to the window, as it answered the capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Granted {
    /// The window draws the tab strip and toolbar.
    pub chrome: bool,
    /// The window shows each tab's status text.
    pub status_text: bool,
    /// The window finds in pages.
    pub find: bool,
    /// The window shows tabs' history.
    pub history: bool,
    /// The window lists the downloads.
    pub downloads: bool,
    /// The window goes fullscreen with the page.
    pub fullscreen: bool,
}

impl Granted {
    fn new(tabs: NowBrowserTabCaps, downloads: NowBrowserDownloadCaps) -> Self {
        Self {
            chrome: tabs.contains(NowBrowserTabCaps::CLIENT_CHROME),
            status_text: tabs.contains(NowBrowserTabCaps::STATUS_TEXT),
            find: tabs.contains(NowBrowserTabCaps::FIND),
            history: tabs.contains(NowBrowserTabCaps::HISTORY),
            downloads: downloads.contains(NowBrowserDownloadCaps::STATE),
            fullscreen: tabs.contains(NowBrowserTabCaps::FULLSCREEN),
        }
    }
}

/// What the window learns from the channel.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// The server answered the capabilities with what it leaves to this window.
    Joined(Granted),
    /// A tab's state, with the fields that changed since its last state.
    Tab(NowBrowserTabStateMsg),
    /// A tab went away.
    Closed(u32),
    /// Every tab follows anew: forget them all.
    Resync,
    /// A page asks a question, which the window answers with [`Link::answer`].
    Prompt(Box<NowBrowserPromptReqMsg>),
    /// The question with this request identifier is no longer asked.
    PromptGone(u32),
    /// A tab's status text, such as a hovered link's target; empty hides it.
    StatusText { tab: u32, text: String },
    /// How find in page goes in a tab.
    Found(NowBrowserTabFindResultMsg),
    /// The answer to [`Link::history`].
    History(NowBrowserTabHistoryRspMsg),
    /// A download's state, whole.
    Download(Box<NowBrowserDownloadStateMsg>),
    /// A download left the list.
    DownloadGone(u32),
    /// A tab's page entered fullscreen, or left it when `entered` is false; `origin` names the site, for the hint.
    Fullscreen { tab: u32, entered: bool, origin: String },
    /// The channel closed: the server draws the chrome again, and takes back the questions it handed over.
    Gone,
}

/// Where the processor hands what the server says.
pub type Deliver = Arc<dyn Fn(Update) + Send + Sync>;

/// The tab capabilities a window that draws the chrome asks for: with it the status text, find in page and history.
pub const CHROME_CAPS: NowBrowserTabCaps = NowBrowserTabCaps::CLIENT_CHROME
    .union(NowBrowserTabCaps::STATE)
    .union(NowBrowserTabCaps::FULLSCREEN)
    .union(NowBrowserTabCaps::STATUS_TEXT)
    .union(NowBrowserTabCaps::FIND)
    .union(NowBrowserTabCaps::HISTORY);

/// The download capabilities a window that lists downloads asks for.
pub const DOWNLOAD_CAPS: NowBrowserDownloadCaps = NowBrowserDownloadCaps::STATE;

/// The prompt capabilities a window that answers questions asks for: the kinds the server hands over.
pub const PROMPT_CAPS: NowBrowserPromptCaps = NowBrowserPromptCaps::PERMISSION
    .union(NowBrowserPromptCaps::JS_DIALOG)
    .union(NowBrowserPromptCaps::HTTP_AUTH);

/// The window's handle on the channel: it sends tab commands and answers while the channel is open.
#[derive(Clone)]
pub struct Link {
    channel: Arc<Mutex<Option<u32>>>,
    tab_caps: NowBrowserTabCaps,
    prompt_caps: NowBrowserPromptCaps,
    download_caps: NowBrowserDownloadCaps,
}

impl Default for Link {
    fn default() -> Self {
        Self::new(CHROME_CAPS, PROMPT_CAPS, DOWNLOAD_CAPS)
    }
}

impl Link {
    /// A link that asks the server for these capabilities.
    pub fn new(
        tab_caps: NowBrowserTabCaps,
        prompt_caps: NowBrowserPromptCaps,
        download_caps: NowBrowserDownloadCaps,
    ) -> Self {
        Self {
            channel: Arc::default(),
            tab_caps,
            prompt_caps,
            download_caps,
        }
    }

    /// The processor the session registers, which hands what the server says to `deliver`.
    pub fn processor(&self, deliver: Deliver) -> Processor {
        Processor {
            channel: Arc::clone(&self.channel),
            tab_caps: self.tab_caps,
            prompt_caps: self.prompt_caps,
            download_caps: self.download_caps,
            deliver,
            buffer: Vec::new(),
            asked: None,
        }
    }

    /// Sends `command` to the server, or drops it when the channel is closed.
    pub fn send(&self, input: &RdpInputSender, command: NowBrowserTabCommandMsg) {
        self.send_message(input, NowBrowserMessage::TabCommand(command));
    }

    /// Answers the question with request identifier `request_id`, or drops the answer when the channel is closed.
    pub fn answer(
        &self,
        input: &RdpInputSender,
        request_id: u32,
        decision: NowBrowserDecision,
        answer: &NowBrowserPromptAnswer,
    ) {
        match NowBrowserPromptRspMsg::new(request_id, decision, answer) {
            Ok(response) => self.send_message(input, NowBrowserMessage::PromptRsp(response)),
            Err(error) => tracing::warn!(%error, request_id, "Prompt answer could not be encoded"),
        }
    }

    /// Asks for tab `tab_id`'s history, which comes back as [`Update::History`] with `request_id`.
    pub fn history(&self, input: &RdpInputSender, request_id: u32, tab_id: u32) {
        self.send_message(
            input,
            NowBrowserMessage::TabHistoryReq(NowBrowserTabHistoryReqMsg::new(request_id, tab_id)),
        );
    }

    /// Asks the server to act on download `download_id`.
    pub fn download(&self, input: &RdpInputSender, download_id: u32, action: NowBrowserDownloadAction) {
        self.send_message(
            input,
            NowBrowserMessage::DownloadAction(NowBrowserDownloadActionMsg::new(download_id, action)),
        );
    }

    fn send_message(&self, input: &RdpInputSender, message: NowBrowserMessage) {
        let Some(channel_id) = *self.channel.lock().expect("channel lock poisoned") else {
            tracing::debug!("Browser channel message dropped: the channel is closed");
            return;
        };
        let result = encode(&message)
            .and_then(|message| Ok(encode_dvc_messages(channel_id, vec![message], ChannelFlags::empty())?))
            .and_then(|messages| {
                input
                    .try_send(RdpInputEvent::SendDvcMessages { channel_id, messages })
                    .map_err(|error| anyhow::anyhow!("{error}"))
            });
        if let Err(error) = result {
            tracing::warn!(
                error = format!("{error:#}"),
                "Browser channel message could not be sent"
            );
        }
    }
}

/// The dynamic channel processor for NOW-BROWSER.
pub struct Processor {
    channel: Arc<Mutex<Option<u32>>>,
    tab_caps: NowBrowserTabCaps,
    prompt_caps: NowBrowserPromptCaps,
    download_caps: NowBrowserDownloadCaps,
    deliver: Deliver,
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
                    Ok(()) => Granted::new(reply.tab_caps(), reply.download_caps()),
                    Err(error) => {
                        tracing::warn!(%error, "Browser channel reply is not one this client can use");
                        Granted::default()
                    }
                };
                tracing::info!(
                    server = %reply.client_name,
                    tabs = ?reply.tab_caps(),
                    prompts = ?reply.prompt_caps(),
                    downloads = ?reply.download_caps(),
                    "Browser channel negotiated"
                );
                (self.deliver)(Update::Joined(granted));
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
            NowBrowserMessage::PromptReq(request) => {
                (self.deliver)(Update::Prompt(Box::new(request)));
                Vec::new()
            }
            NowBrowserMessage::PromptCancel(cancel) => {
                (self.deliver)(Update::PromptGone(cancel.request_id));
                Vec::new()
            }
            NowBrowserMessage::TabStatusText(status) => {
                (self.deliver)(Update::StatusText {
                    tab: status.tab_id,
                    text: status.text,
                });
                Vec::new()
            }
            NowBrowserMessage::TabFindResult(found) => {
                (self.deliver)(Update::Found(found));
                Vec::new()
            }
            NowBrowserMessage::TabHistoryRsp(history) => {
                (self.deliver)(Update::History(history));
                Vec::new()
            }
            NowBrowserMessage::DownloadState(download) => {
                (self.deliver)(Update::Download(Box::new(download)));
                Vec::new()
            }
            NowBrowserMessage::TabFullscreen(fullscreen) => {
                (self.deliver)(Update::Fullscreen {
                    tab: fullscreen.context.tab_id,
                    entered: fullscreen
                        .flags
                        .contains(now_browser_pdu::NowBrowserFullscreenFlags::ENTERED),
                    origin: fullscreen.origin.display,
                });
                Vec::new()
            }
            NowBrowserMessage::DownloadRemoved(removed) => {
                (self.deliver)(Update::DownloadGone(removed.download_id));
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
        let capset = NowBrowserCapsetMsg::new(concat!("Devolutions Browser ", env!("CARGO_PKG_VERSION")))
            .with_tab_caps(self.tab_caps)
            .with_prompt_caps(self.prompt_caps)
            .with_download_caps(self.download_caps);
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
        let server = NowBrowserCapsetMsg::new("ironrdp-browser")
            .with_tab_caps(caps)
            .with_prompt_caps(PROMPT_CAPS)
            .with_download_caps(DOWNLOAD_CAPS);
        let client = NowBrowserCapsetMsg::new("Devolutions Browser")
            .with_tab_caps(CHROME_CAPS)
            .with_prompt_caps(PROMPT_CAPS)
            .with_download_caps(DOWNLOAD_CAPS);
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
        assert_eq!(capset.tab_caps(), CHROME_CAPS);
        assert_eq!(capset.prompt_caps(), PROMPT_CAPS);
        assert_eq!(capset.download_caps(), DOWNLOAD_CAPS);
        assert_eq!(*link.channel.lock().unwrap(), Some(9));

        processor
            .process(9, &server_reply(NowBrowserTabCaps::STATE | NowBrowserTabCaps::FIND))
            .expect("reply");
        assert_eq!(
            updates.lock().unwrap().as_slice(),
            [Update::Joined(Granted {
                chrome: false,
                find: true,
                downloads: true,
                ..Granted::default()
            })]
        );

        let (_link, mut processor, updates) = processor_with_grant();
        processor.close(9);
        assert_eq!(updates.lock().unwrap().as_slice(), [Update::Joined(ALL), Update::Gone]);
    }

    const ALL: Granted = Granted {
        chrome: true,
        status_text: true,
        find: true,
        history: true,
        downloads: true,
        fullscreen: true,
    };

    fn processor_with_grant() -> (Link, Processor, Arc<Mutex<Vec<Update>>>) {
        let (link, mut processor, updates) = processor();
        processor.start(9).expect("start");
        processor.process(9, &server_reply(CHROME_CAPS)).expect("reply");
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
            [Update::Joined(ALL), Update::Tab(state), Update::Resync]
        );
    }

    // oracle: NOW-BROWSER Prompt class: the client asks only for the prompt kinds it shows, and the server's
    // NOW_BROWSER_PROMPT_REQ_MSG and NOW_BROWSER_PROMPT_CANCEL_MSG reach the window
    // mutant: a window that leaves prompts to the server still asking for them, or a withdrawn question kept
    #[test]
    fn questions_reach_the_window_that_asked_for_them() {
        let link = Link::new(
            NowBrowserTabCaps::STATE,
            NowBrowserPromptCaps::empty(),
            NowBrowserDownloadCaps::empty(),
        );
        let mut processor = link.processor(Arc::new(|_| {}));
        let mut sent = bytes(&processor.start(3).expect("start")[0]);
        let NowBrowserMessage::Capset(capset) = take_message(&mut sent).expect("decode").expect("whole") else {
            panic!("expected the capabilities first");
        };
        assert_eq!(capset.tab_caps(), NowBrowserTabCaps::STATE);
        assert!(capset.prompt_caps().is_empty());

        let (_link, mut processor, updates) = processor_with_grant();
        let request = NowBrowserPromptReqMsg::new(
            12,
            now_browser_pdu::NowBrowserContext {
                tab_id: 4,
                document_id: 0,
            },
            now_browser_pdu::NowBrowserOrigin::new("https://example.com".to_owned(), "example.com".to_owned()),
            "example.com says: Proceed?".to_owned(),
            now_browser_pdu::NowBrowserPromptPayload::JsDialog {
                dialog: now_browser_pdu::NowBrowserJsDialog::Confirm,
                message: "Proceed?".to_owned(),
                default_value: String::new(),
            },
        );
        let cancel = now_browser_pdu::NowBrowserPromptCancelMsg {
            request_id: 12,
            reason: now_browser_pdu::NowBrowserCancelReason::NAVIGATION,
        };
        let mut bytes = now_core::encode_vec(&NowBrowserMessage::PromptReq(request.clone())).expect("encode");
        bytes.extend(now_core::encode_vec(&NowBrowserMessage::PromptCancel(cancel)).expect("encode"));
        processor.process(9, &bytes).expect("process");
        assert_eq!(
            updates.lock().unwrap().as_slice(),
            [
                Update::Joined(ALL),
                Update::Prompt(Box::new(request)),
                Update::PromptGone(12)
            ]
        );
    }

    // oracle: NOW_BROWSER_TAB_STATUS_TEXT_MSG, NOW_BROWSER_TAB_FIND_RESULT_MSG, NOW_BROWSER_TAB_HISTORY_RSP_MSG,
    // NOW_BROWSER_DOWNLOAD_STATE_MSG and NOW_BROWSER_DOWNLOAD_REMOVED_MSG reach the window; history requests and
    // download actions go out as NOW_BROWSER_TAB_HISTORY_REQ_MSG and NOW_BROWSER_DOWNLOAD_ACTION_MSG
    // mutant: one of the messages dropped, or a removal reported for another download
    #[test]
    fn status_find_history_and_downloads_reach_the_window() {
        let (_link, mut processor, updates) = processor_with_grant();
        let found = NowBrowserTabFindResultMsg::new(4, 3, 1, now_browser_pdu::NowBrowserRect::new(1, 2, 3, 4));
        let history = NowBrowserTabHistoryRspMsg::new(
            7,
            0,
            vec![now_browser_pdu::NowBrowserHistoryEntry::new(
                0,
                "One",
                "https://one.test/",
            )],
        )
        .expect("history");
        let download = NowBrowserDownloadStateMsg::new(
            5,
            "file.zip",
            now_browser_pdu::NowBrowserOrigin::new(now_browser_pdu::NowBrowserOrigin::OPAQUE, ""),
        );
        let mut bytes = Vec::new();
        for message in [
            NowBrowserMessage::TabStatusText(now_browser_pdu::NowBrowserTabStatusTextMsg::new(4, "https://a.test/")),
            NowBrowserMessage::TabFindResult(found),
            NowBrowserMessage::TabHistoryRsp(history.clone()),
            NowBrowserMessage::DownloadState(download.clone()),
            NowBrowserMessage::DownloadRemoved(now_browser_pdu::NowBrowserDownloadRemovedMsg { download_id: 5 }),
            NowBrowserMessage::TabFullscreen(now_browser_pdu::NowBrowserTabFullscreenMsg::new(
                now_browser_pdu::NowBrowserContext {
                    tab_id: 4,
                    document_id: 0,
                },
                now_browser_pdu::NowBrowserFullscreenFlags::ENTERED,
                now_browser_pdu::NowBrowserOrigin::new("https://a.test", "a.test"),
            )),
        ] {
            bytes.extend(now_core::encode_vec(&message).expect("encode"));
        }
        processor.process(9, &bytes).expect("process");
        assert_eq!(
            updates.lock().unwrap().as_slice(),
            [
                Update::Joined(ALL),
                Update::StatusText {
                    tab: 4,
                    text: "https://a.test/".to_owned()
                },
                Update::Found(found),
                Update::History(history),
                Update::Download(Box::new(download)),
                Update::DownloadGone(5),
                Update::Fullscreen {
                    tab: 4,
                    entered: true,
                    origin: "a.test".to_owned()
                },
            ]
        );
    }
}
