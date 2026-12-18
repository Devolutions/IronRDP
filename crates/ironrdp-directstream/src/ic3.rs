//! IC3 (Microsoft calling service) parameters of the DirectStream login.
//!
//! The DirectStream stack logs in to the calling service with an Entra ID token, the client MRI from
//! orchestration, and a service ring; it then places a call to the session host's target identifier.
//! The call signalling itself (conversation service, push channel, SDP offer and answer) belongs to the
//! Microsoft calling stack and is described, as far as it was recovered, in `PROTOCOL.md`.

/// Application identifier of the resource the IC3 login token is issued for.
pub const TOKEN_RESOURCE_APP_ID: &str = "4fe8abb6-4ddf-4e5e-b2f2-d9409f2a9706";

/// Ring used when neither a registry override nor the service configuration names one.
pub const DEFAULT_RING: &str = "ring1";

/// Rewrites the AVD gateway claims hint so the token it yields targets the IC3 resource.
///
/// The hint has the form `Claims:Authority=...;Client=...;Resource=...;Site=...`.
/// The `Resource=` element, up to the next `;` or the end, becomes `Resource=` followed by [`TOKEN_RESOURCE_APP_ID`];
/// a hint without a `Resource=` element is returned unchanged.
pub fn token_claims_hint(gateway_claims_hint: &str) -> String {
    const RESOURCE: &str = "Resource=";

    let Some((before, resource_and_rest)) = gateway_claims_hint.split_once(RESOURCE) else {
        return gateway_claims_hint.to_owned();
    };
    let mut out = String::with_capacity(gateway_claims_hint.len() + TOKEN_RESOURCE_APP_ID.len());
    out.push_str(before);
    out.push_str(RESOURCE);
    out.push_str(TOKEN_RESOURCE_APP_ID);
    if let Some((_, rest)) = resource_and_rest.split_once(';') {
        out.push(';');
        out.push_str(rest);
    }
    out
}

/// Chooses the IC3 ring: a non-empty registry override wins, then a non-empty service value, then [`DEFAULT_RING`].
pub fn select_ring<'a>(registry_override: Option<&'a str>, service: Option<&'a str>) -> &'a str {
    registry_override
        .filter(|ring| !ring.is_empty())
        .or_else(|| service.filter(|ring| !ring.is_empty()))
        .unwrap_or(DEFAULT_RING)
}
