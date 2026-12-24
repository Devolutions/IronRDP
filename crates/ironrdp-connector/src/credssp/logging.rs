use core::fmt;

use sspi::credssp::TsRequest;
use tracing::{Level, Metadata};

const NTLM_SIGNATURE: &[u8] = b"NTLMSSP\0";

/// Describes a `TSRequest` for a log: the kind and length of what it carries, never its bytes.
///
/// The NTLM or Kerberos messages, credentials, and public-key bindings in a `TSRequest` belong to the user's login, so
/// the message itself is not logged at any level.
pub struct TsRequestSummary<'a>(pub &'a TsRequest);

impl fmt::Debug for TsRequestSummary<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(request) = self;
        let mut summary = f.debug_struct("TsRequest");
        summary.field("version", &request.version);
        if let Some(token) = &request.nego_tokens {
            summary.field(
                "nego_token",
                &format_args!("{}, {} bytes", token_kind(token), token.len()),
            );
        }
        if let Some(auth_info) = &request.auth_info {
            summary.field("auth_info", &format_args!("{} bytes", auth_info.len()));
        }
        if let Some(pub_key_auth) = &request.pub_key_auth {
            summary.field("pub_key_auth", &format_args!("{} bytes", pub_key_auth.len()));
        }
        if let Some(error_code) = &request.error_code {
            summary.field("error_code", error_code);
        }
        summary.field("client_nonce", &request.client_nonce.is_some());
        summary.finish()
    }
}

/// Names the message in an SSPI token, looking through SPNEGO for an NTLM one.
fn token_kind(token: &[u8]) -> &'static str {
    let ntlm_type = token
        .windows(NTLM_SIGNATURE.len() + 1)
        .find_map(|window| window.strip_prefix(NTLM_SIGNATURE))
        .and_then(<[u8]>::first);
    match (ntlm_type, token.first()) {
        (Some(1), _) => "NTLM negotiate",
        (Some(2), _) => "NTLM challenge",
        (Some(3), _) => "NTLM authenticate",
        (None, Some(0x60)) => "GSS-API initial token",
        (None, Some(0xa0 | 0xa1)) => "SPNEGO",
        _ => "other",
    }
}

/// Whether a record of a library that IronRDP authenticates with may be logged: `false` for one that can hold login
/// messages or credentials.
///
/// An application passes this to its subscriber, for example as `tracing_subscriber::filter::filter_fn(may_log)`, next
/// to the filter its user configures.
/// IronRDP's own records need no filter.
///
/// - `sspi` 0.24 prints tokens, tickets, and the delegated credentials in its trace records, and in the arguments and
///   return values of the functions it records at debug level. Its other records stay.
/// - `tungstenite` prints the HTTP request of a gateway connection, with its `Authorization` header, at trace level.
pub fn may_log(metadata: &Metadata<'_>) -> bool {
    let of_crate = |name: &str| {
        metadata
            .target()
            .strip_prefix(name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
    };
    let level = *metadata.level();

    if of_crate("sspi") {
        let is_message = metadata.is_event() && metadata.fields().field("return").is_none();
        level <= Level::INFO || (level == Level::DEBUG && is_message)
    } else if of_crate("tungstenite") {
        level != Level::TRACE
    } else {
        true
    }
}
