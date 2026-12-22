#![allow(unused_crate_dependencies)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ironrdp_mstsgu::http_auth::{AuthStep, GatewayHttpAuth, basic_authorization, split_auth_challenge};
use ironrdp_mstsgu::{GwSmartCardCredentials, GwSspiBackend};
use rstest::rstest;
use sspi::ntlm::NtlmConfig;
use sspi::{
    AuthIdentity, AuthIdentityBuffers, BufferType, CredentialUse, Credentials, CredentialsBuffers, DataRepresentation,
    ErrorKind, Negotiate, NegotiateConfig, Ntlm, SecurityBuffer, SecurityStatus, ServerRequestFlags, Sspi as _,
    SspiImpl as _, Username,
};

// The library target runs no tests, so this target runs the unit tests of the module.
#[path = "../src/channel_binding.rs"]
mod channel_binding;

fn smart_card_credentials() -> GwSmartCardCredentials {
    GwSmartCardCredentials {
        username: "alice@contoso.com".to_owned(),
        pin: "sensitive-pin".to_owned(),
        certificate: b"sensitive-certificate".to_vec(),
        private_key: Some(b"sensitive-private-key".to_vec()),
        reader_name: "Reader 0".to_owned(),
        card_name: Some("Card".to_owned()),
        container_name: Some("Container".to_owned()),
        csp_name: Some("Provider".to_owned()),
    }
}

#[test]
fn split_auth_challenge_parses_schemes() {
    assert_eq!(split_auth_challenge("NTLM TlRMTVNTUA==", "NTLM"), Some("TlRMTVNTUA=="));
    assert_eq!(split_auth_challenge("ntlm", "NTLM"), Some(""));
    assert_eq!(split_auth_challenge("Negotiate abc", "Negotiate"), Some("abc"));
    assert_eq!(
        split_auth_challenge("Basic realm=\"rdg\"", "Basic"),
        Some("realm=\"rdg\"")
    );
    assert_eq!(split_auth_challenge("Digest qop=auth", "NTLM"), None);
}

#[test]
fn basic_authorization_format() {
    let value = basic_authorization("user", "pass");
    assert_eq!(value, "Basic dXNlcjpwYXNz");
}

#[test]
fn negotiate_type1_from_challenge() {
    let (auth, step) = GatewayHttpAuth::from_challenges(
        GwSspiBackend::Sspi,
        r"CONTOSO\alice",
        "secret",
        None,
        Some("HTTP/rdg.contoso.com".to_owned()),
        &["Negotiate"],
    )
    .expect("negotiate init");
    let auth = auth.expect("negotiate backend");
    assert_eq!(auth.scheme(), "Negotiate");
    match step {
        AuthStep::Continue(header) => {
            assert!(header.starts_with("Negotiate "));
            assert!(header.len() > "Negotiate ".len());
        }
        other => panic!("expected Continue, got {other:?}"),
    }
}

#[test]
fn ntlm_type1_from_challenge() {
    let (auth, step) =
        GatewayHttpAuth::from_challenges(GwSspiBackend::Sspi, r"CONTOSO\alice", "secret", None, None, &["NTLM"])
            .expect("ntlm init");
    let auth = auth.expect("ntlm backend");
    assert_eq!(auth.scheme(), "NTLM");
    match step {
        AuthStep::Continue(header) => {
            assert!(header.starts_with("NTLM "));
            assert!(header.len() > "NTLM ".len());
        }
        other => panic!("expected Continue, got {other:?}"),
    }
}

#[test]
fn try_basic_when_only_basic_offered() {
    // oracle: mutant disabling Basic for a supported backend along with an unavailable one.
    let (auth, step) = GatewayHttpAuth::from_challenges(
        GwSspiBackend::default(),
        "alice",
        "secret",
        None,
        None,
        &["Basic realm=\"RDG\""],
    )
    .expect("basic");
    assert!(auth.is_none());
    assert!(matches!(step, AuthStep::TryBasic));
}

#[test]
fn prefer_negotiate_over_ntlm() {
    let (auth, _) = GatewayHttpAuth::from_challenges(
        GwSspiBackend::Sspi,
        "alice",
        "secret",
        None,
        None,
        &["NTLM", "Negotiate", "Basic realm=\"x\""],
    )
    .expect("init");
    assert_eq!(auth.expect("negotiate backend").scheme(), "Negotiate");
}

#[test]
fn combined_www_authenticate_prefers_negotiate() {
    let (auth, step) = GatewayHttpAuth::from_challenges(
        GwSspiBackend::Sspi,
        "alice",
        "secret",
        None,
        None,
        &[r#"Negotiate, NTLM, Basic realm="RDG""#],
    )
    .expect("init");
    assert_eq!(auth.expect("negotiate backend").scheme(), "Negotiate");
    assert!(matches!(step, AuthStep::Continue(_)));
}

#[test]
fn quoted_comma_in_basic_realm_is_one_challenge() {
    let (auth, step) = GatewayHttpAuth::from_challenges(
        GwSspiBackend::Sspi,
        "alice",
        "secret",
        None,
        None,
        &[r#"Basic realm="a, b""#],
    )
    .expect("basic");
    assert!(auth.is_none());
    assert!(matches!(step, AuthStep::TryBasic));
}

#[test]
fn smart_card_debug_redacts_secrets() {
    let debug = format!("{:?}", smart_card_credentials());
    assert!(!debug.contains("alice@contoso.com"));
    assert!(!debug.contains("sensitive-pin"));
    assert!(!debug.contains("sensitive-certificate"));
    assert!(!debug.contains("sensitive-private-key"));
}

#[cfg(not(all(windows, feature = "native-sspi")))]
#[test]
fn unavailable_windows_sspi_does_not_fall_back_to_sspi_or_basic() {
    // oracle: regression #2880 reported Basic fallback when Windows SSPI is unavailable.
    for challenges in [&["NTLM", "Basic"][..], &["Basic"]] {
        let Err(error) =
            GatewayHttpAuth::from_challenges(GwSspiBackend::Windows, "alice", "secret", None, None, challenges)
        else {
            panic!("unavailable Windows SSPI accepted {challenges:?}");
        };

        assert!(matches!(error.kind(), ironrdp_mstsgu::GwErrorKind::UnsupportedFeature));
    }
}

#[test]
fn windows_smart_card_rejects_a_private_key_in_memory() {
    // oracle: mutant accepting an in-memory private key that Windows SSPI cannot use.
    let smart_card = smart_card_credentials();
    let result = GatewayHttpAuth::from_challenges(
        GwSspiBackend::Windows,
        "alice",
        "password",
        Some(&smart_card),
        None,
        &["Negotiate"],
    );
    let Err(error) = result else {
        panic!("the Windows SSPI cannot use a private key from memory");
    };
    let error = error.to_string();

    assert!(error.contains("private key"));
    assert!(!error.contains("sensitive-private-key"));
}

#[cfg(not(feature = "smartcard"))]
#[test]
fn smart_card_without_feature_is_an_explicit_error() {
    let smart_card = smart_card_credentials();
    let result = GatewayHttpAuth::from_challenges(
        GwSspiBackend::Sspi,
        "alice",
        "password",
        Some(&smart_card),
        None,
        &["Negotiate"],
    );
    let Err(error) = result else {
        panic!("smart-card authentication needs its feature");
    };
    let error = error.to_string();

    assert!(error.contains("smart-card"));
    assert!(error.contains("smartcard"));
    assert!(!error.contains("sensitive-pin"));
    assert!(!error.contains("sensitive-certificate"));
    assert!(!error.contains("sensitive-private-key"));
}

#[cfg(feature = "smartcard")]
#[test]
fn smart_card_requires_username() {
    let mut smart_card = smart_card_credentials();
    smart_card.username.clear();
    let result = GatewayHttpAuth::from_challenges(
        GwSspiBackend::Sspi,
        "alice",
        "password",
        Some(&smart_card),
        None,
        &["Negotiate"],
    );
    let Err(error) = result else {
        panic!("smart-card authentication requires a username");
    };

    assert!(error.to_string().contains("username"));
}

#[cfg(feature = "smartcard")]
#[test]
fn smart_card_requires_negotiate() {
    let smart_card = smart_card_credentials();
    let result = GatewayHttpAuth::from_challenges(
        GwSspiBackend::Sspi,
        "alice",
        "password",
        Some(&smart_card),
        None,
        &["NTLM"],
    );
    let Err(error) = result else {
        panic!("smart-card authentication requires Negotiate");
    };
    let error = error.to_string();

    assert!(error.contains("Negotiate"));
    assert!(!error.contains("sensitive-pin"));
    assert!(!error.contains("sensitive-certificate"));
    assert!(!error.contains("sensitive-private-key"));
}

#[cfg(feature = "smartcard")]
#[test]
fn smart_card_rejects_malformed_negotiate_token() {
    let smart_card = smart_card_credentials();
    let result = GatewayHttpAuth::from_challenges(
        GwSspiBackend::Sspi,
        "alice",
        "password",
        Some(&smart_card),
        None,
        &["Negotiate !"],
    );
    let Err(error) = result else {
        panic!("malformed Negotiate token must fail before PKINIT initialization");
    };
    let error = error.to_string();

    assert!(error.contains("decode negotiate challenge"));
    assert!(!error.contains("sensitive-pin"));
    assert!(!error.contains("sensitive-certificate"));
    assert!(!error.contains("sensitive-private-key"));
}

#[cfg(feature = "smartcard")]
#[test]
fn smart_card_recognizes_combined_negotiate_challenge() {
    let smart_card = smart_card_credentials();
    let result = GatewayHttpAuth::from_challenges(
        GwSspiBackend::Sspi,
        "alice",
        "password",
        Some(&smart_card),
        None,
        &[r#"NTLM, Negotiate !, Basic realm="RDG""#],
    );
    let Err(error) = result else {
        panic!("malformed Negotiate token must fail before PKINIT initialization");
    };
    let error = error.to_string();

    assert!(error.contains("decode negotiate challenge"));
    assert!(!error.contains("sensitive-pin"));
    assert!(!error.contains("sensitive-certificate"));
    assert!(!error.contains("sensitive-private-key"));
}

const GATEWAY_TLS: &[u8] = b"tls-server-end-point:gateway connection";
const OTHER_TLS: &[u8] = b"tls-server-end-point:a relay's connection";

/// The gateway's side of a sign-in: an SSPI acceptor that checks the binding of its own TLS connection.
#[expect(clippy::large_enum_variant, reason = "one short-lived value per test")]
enum Gateway {
    Ntlm(Ntlm, Option<AuthIdentityBuffers>),
    Negotiate(Negotiate, Option<CredentialsBuffers>),
}

impl Gateway {
    fn identity() -> AuthIdentity {
        AuthIdentity {
            username: Username::parse(r"CONTOSO\alice").expect("valid test account"),
            password: "secret".to_owned().into(),
        }
    }

    fn ntlm() -> Self {
        let mut ntlm = Ntlm::new();
        let credentials = ntlm
            .acquire_credentials_handle()
            .with_credential_use(CredentialUse::Inbound)
            .with_auth_data(&Self::identity())
            .execute(&mut ntlm)
            .expect("acquire gateway credentials")
            .credentials_handle;
        Self::Ntlm(ntlm, credentials)
    }

    fn negotiate() -> Self {
        let config = NegotiateConfig::new(
            Box::new(NtlmConfig::new("GATEWAY".to_owned())),
            Some("ntlm".to_owned()),
            "GATEWAY".to_owned(),
        );
        let mut negotiate = Negotiate::new_server(config, vec![Self::identity()]).expect("negotiate server");
        let credentials = negotiate
            .acquire_credentials_handle()
            .with_credential_use(CredentialUse::Inbound)
            .with_auth_data(&Credentials::AuthIdentity(Self::identity()))
            .execute(&mut negotiate)
            .expect("acquire gateway credentials")
            .credentials_handle;
        Self::Negotiate(negotiate, credentials)
    }

    /// Accepts one client token on a TLS connection whose binding is `tls`.
    fn accept(&mut self, token: &[u8], tls: &[u8]) -> sspi::Result<(Vec<u8>, SecurityStatus)> {
        // SEC_CHANNEL_BINDINGS with empty initiator and acceptor addresses, then the application data at offset 32.
        let mut bindings = Vec::new();
        for field in [
            0u32,                                             // dwInitiatorAddrType
            0,                                                // cbInitiatorLength
            0,                                                // dwInitiatorOffset
            0,                                                // dwAcceptorAddrType
            0,                                                // cbAcceptorLength
            0,                                                // dwAcceptorOffset
            u32::try_from(tls.len()).expect("short binding"), // cbApplicationDataLength
            32,                                               // dwApplicationDataOffset
        ] {
            bindings.extend_from_slice(&field.to_le_bytes());
        }
        bindings.extend_from_slice(tls);

        let mut input = [
            SecurityBuffer::new(token.to_vec(), BufferType::Token),
            SecurityBuffer::new(bindings, BufferType::ChannelBindings),
        ];
        let mut output = [SecurityBuffer::new(Vec::new(), BufferType::Token)];
        let flags = ServerRequestFlags::ALLOCATE_MEMORY;
        let status = match self {
            Self::Ntlm(ntlm, credentials) => {
                let builder = ntlm
                    .accept_security_context()
                    .with_credentials_handle(credentials)
                    .with_context_requirements(flags)
                    .with_target_data_representation(DataRepresentation::Native)
                    .with_input(&mut input)
                    .with_output(&mut output);
                ntlm.accept_security_context_impl(builder)?.resolve_to_result()?.status
            }
            Self::Negotiate(negotiate, credentials) => {
                let builder = negotiate
                    .accept_security_context()
                    .with_credentials_handle(credentials)
                    .with_context_requirements(flags)
                    .with_target_data_representation(DataRepresentation::Native)
                    .with_input(&mut input)
                    .with_output(&mut output);
                negotiate
                    .accept_security_context_impl(builder)?
                    .resolve_with_default_network_client()?
                    .status
            }
        };
        let [reply] = output;
        Ok((reply.buffer, status))
    }
}

/// The client's token in an authorization header, if this step sends one.
fn token(step: &AuthStep, scheme: &str) -> Option<Vec<u8>> {
    let AuthStep::Continue(header) = step else {
        return None;
    };
    let encoded = split_auth_challenge(header, scheme).expect("header names the scheme");
    Some(STANDARD.decode(encoded).expect("base64 token"))
}

/// Signs a client bound to `GATEWAY_TLS` in on a gateway connection whose binding is `gateway_tls`.
fn sign_in(scheme: &str, mut gateway: Gateway, gateway_tls: &[u8]) -> sspi::Result<()> {
    let (auth, mut step) = GatewayHttpAuth::from_challenges_with_channel_binding(
        GwSspiBackend::Sspi,
        r"CONTOSO\alice",
        "secret",
        None,
        None,
        Some(GATEWAY_TLS),
        &[scheme],
    )
    .expect("client init");
    let mut auth = auth.expect("client backend");
    assert_eq!(auth.scheme(), scheme);

    for _ in 0..4 {
        let token = token(&step, scheme).expect("the client has a token to send");
        let (reply, status) = gateway.accept(&token, gateway_tls)?;
        if reply.is_empty() || status == SecurityStatus::Ok {
            return Ok(());
        }
        let challenge = format!("{scheme} {}", STANDARD.encode(&reply));
        step = auth.step_www_authenticate(&[challenge.as_str()]).expect("client step");
        if matches!(step, AuthStep::Complete) {
            return Ok(());
        }
    }
    Err(sspi::Error::new(ErrorKind::OutOfSequence, "the sign-in did not finish"))
}

// oracle: reference sspi 0.24.0 NTLM and Negotiate acceptors
#[rstest]
#[case::ntlm("NTLM", Gateway::ntlm())]
#[case::negotiate("Negotiate", Gateway::negotiate())]
fn a_bound_token_signs_in_on_its_own_connection(#[case] scheme: &str, #[case] gateway: Gateway) {
    sign_in(scheme, gateway, GATEWAY_TLS).expect("sign-in on the same TLS connection");
}

// oracle: spec MS-NLMP §3.2.5.1.2
// oracle: reference sspi 0.24.0 NTLM and Negotiate acceptors
#[rstest]
#[case::ntlm("NTLM", Gateway::ntlm())]
#[case::negotiate("Negotiate", Gateway::negotiate())]
fn a_bound_token_is_refused_on_another_connection(#[case] scheme: &str, #[case] gateway: Gateway) {
    let error = sign_in(scheme, gateway, OTHER_TLS).expect_err("sign-in on another TLS connection");

    assert_eq!(error.error_type, ErrorKind::BadBindings, "{error}");
}
