mod client;
mod pdu;
mod server;

use ironrdp_assistance::encomsp::pdu::{EncomspOrder, UnicodeString, decode_orders};
use ironrdp_svc::SvcMessage;

fn unicode(value: &str) -> UnicodeString {
    UnicodeString::try_from(value).expect("string within the UNICODE_STRING limit")
}

/// Decodes the orders of each message a static channel processor returned, without channel framing.
fn decoded(messages: &[SvcMessage]) -> Vec<Vec<EncomspOrder>> {
    messages
        .iter()
        .map(|message| {
            let bytes = message.encode_unframed_pdu().expect("encode SVC message");
            decode_orders(&bytes).expect("decode orders")
        })
        .collect()
}
