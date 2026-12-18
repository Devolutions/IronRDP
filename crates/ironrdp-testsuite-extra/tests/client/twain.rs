//! The client's TWAIN channel glue: responses a worker thread sends after the handler returned reach the session
//! only while the channel instance that asked for them is open.

use ironrdp_client::rdp::RdpInputEvent;
use ironrdp_dvc::DvcProcessor;
use ironrdp_rdptwain::TwainHandler;
use ironrdp_rdptwain::twain::{Operation, TWRC_SUCCESS, TwainRequest, TwainResponse};
use ironrdp_rdptwain_native::TwainResponder;
use ironrdp_svc::SvcMessage;
use tokio::sync::mpsc::Receiver;
use tokio::sync::mpsc::error::TryRecvError;

const CHANNEL_ID: u32 = 7;

/// Answers every request later, as the worker thread of the native backends does.
struct AnswersLater;

impl TwainHandler for AnswersLater {
    fn handle_request(&mut self, _channel_id: u32, _request: TwainRequest) -> Option<TwainResponse> {
        None
    }
}

fn twain_channel() -> (Box<dyn DvcProcessor>, Receiver<RdpInputEvent>, TwainResponder) {
    let mut responder = None;
    let (channel, input) = ironrdp_client::__test_twain_channel(|instance_responder| {
        responder = Some(instance_responder);
        Box::new(AnswersLater)
    });
    (channel, input, responder.unwrap())
}

fn status_response() -> TwainResponse {
    TwainResponse {
        return_code: TWRC_SUCCESS,
        body: ironrdp_rdptwain::twain::ResponseBody::empty(Operation::Status),
    }
}

fn unframed(messages: &[SvcMessage]) -> Vec<Vec<u8>> {
    messages
        .iter()
        .map(|message| message.encode_unframed_pdu().unwrap())
        .collect()
}

/// What the session does with the next queued input event.
#[derive(Debug, PartialEq)]
enum Sent {
    Messages(u32, Vec<Vec<u8>>),
    Dropped,
    OtherEvent,
}

fn sent_by_the_session(input: &mut Receiver<RdpInputEvent>) -> Sent {
    match input.try_recv().unwrap() {
        RdpInputEvent::SendDvcInstanceMessages(messages) => match messages.__test_into_open() {
            Some((channel_id, messages)) => Sent::Messages(channel_id, unframed(&messages)),
            None => Sent::Dropped,
        },
        _ => Sent::OtherEvent,
    }
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdptwain/PROTOCOL.md §Channel PDUs, where the client answers a request with a TWAIN message on the channel that carried it
#[test]
fn a_later_response_reaches_the_session_on_the_channel_that_asked() {
    let (mut channel, mut input, responder) = twain_channel();
    channel.start(CHANNEL_ID).unwrap();

    responder(CHANNEL_ID, status_response());

    let expected = ironrdp_rdptwain::encode_response(CHANNEL_ID, &status_response()).unwrap();
    assert_eq!(
        sent_by_the_session(&mut input),
        Sent::Messages(CHANNEL_ID, unframed(&expected))
    );
}

// oracle: regression a deferred response of a closed instance must not reach a later instance that reuses the channel ID (#2766 review)
#[test]
fn a_response_after_close_is_dropped_before_it_reaches_the_session() {
    let (mut channel, mut input, responder) = twain_channel();
    channel.start(CHANNEL_ID).unwrap();

    channel.close(CHANNEL_ID);
    responder(CHANNEL_ID, status_response());

    assert!(matches!(input.try_recv(), Err(TryRecvError::Empty)));
}

// oracle: regression a response queued before its instance closed must not reach a later instance that reuses the channel ID (#2766 review)
#[test]
fn a_response_queued_before_close_is_dropped_by_the_session() {
    let (mut channel, mut input, responder) = twain_channel();
    channel.start(CHANNEL_ID).unwrap();

    responder(CHANNEL_ID, status_response());
    channel.close(CHANNEL_ID);

    assert_eq!(sent_by_the_session(&mut input), Sent::Dropped);
}

// oracle: regression a processor dropped without a close marks its instance closed too (#2766 review)
#[test]
fn a_response_queued_before_the_instance_is_dropped_is_dropped_by_the_session() {
    let (mut channel, mut input, responder) = twain_channel();
    channel.start(CHANNEL_ID).unwrap();

    responder(CHANNEL_ID, status_response());
    drop(channel);

    assert_eq!(sent_by_the_session(&mut input), Sent::Dropped);
}
