//! Credentials the embedding application supplies at connect time.
//!
//! The application supplies them, usually by asking the user.
//! It is asked once, before the connection starts; a rejected or invalid answer ends the connection.

use anyhow::Context as _;
use iron_remote_desktop::IronErrorKind;
use ironrdp::connector::Credentials;
use tracing::debug;
use wasm_bindgen::{JsCast as _, JsValue};
use wasm_bindgen_futures::JsFuture;

use crate::error::IronError;

/// What the session logs on with.
pub(crate) struct Logon {
    pub(crate) credentials: Credentials,
    pub(crate) domain: Option<String>,
    /// Whether the server logs on with the Client Info credentials instead of showing its logon screen.
    ///
    /// Without CredSSP, the server uses the Client Info credentials only when INFO_AUTOLOGON is set ([2.2.1.11.1.1] "Info Packet (TS_INFO_PACKET)").
    ///
    /// [2.2.1.11.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/732394f5-e2b5-4ac5-8a0a-35345386b0d1
    pub(crate) autologon: bool,
    /// The KDC proxy URL the application issued for the entered domain, when it uses one.
    pub(crate) kdc_proxy_url: Option<String>,
}

impl Logon {
    /// Decides what the session logs on with, asking the application through `callback` when it supplies the credentials.
    ///
    /// `credssp` is whether the session offers CredSSP.
    pub(crate) async fn resolve(
        entra_auth: bool,
        callback: Option<&js_sys::Function>,
        credssp: bool,
    ) -> Result<Self, IronError> {
        let callback = match (entra_auth, callback) {
            (true, Some(_)) => {
                return Err(anyhow::Error::msg("Microsoft Entra ID sign-in excludes the credentials callback").into());
            }
            (false, Some(callback)) => callback,
            // With Microsoft Entra ID sign-in, the server takes the user from the access token.
            (true, None) => return Ok(Self::default()),
            // CredSSP authenticates before the session exists, so without credentials the connection would only fail later at the server.
            (false, None) if credssp => {
                return Err(anyhow::Error::msg("CredSSP requires the credentials_callback extension").into());
            }
            // The user signs in on the Windows logon screen.
            (false, None) => return Ok(Self::default()),
        };

        debug!("Requesting credentials from the application");

        let logon = request_credentials(callback).await?;

        // A server offered CredSSP may still select TLS, as xrdp does, and then shows its logon screen unless
        // AUTOLOGON is set; a server that selects CredSSP has already authenticated the user with these credentials.
        Ok(Self {
            autologon: true,
            ..logon
        })
    }
}

impl Default for Logon {
    fn default() -> Self {
        Self {
            credentials: Credentials::UsernamePassword {
                username: String::new(),
                password: String::new(),
            },
            domain: None,
            autologon: false,
            kdc_proxy_url: None,
        }
    }
}

/// Describes a value the application passed or threw without its contents, which may hold the credentials.
///
/// Returns the message of an `Error`, and the type of anything else.
pub(crate) fn describe_js_value(value: &JsValue) -> String {
    match value.dyn_ref::<js_sys::Error>() {
        Some(error) => String::from(error.message()),
        None => format!("a value of type {}", value.js_typeof().as_string().unwrap_or_default()),
    }
}

/// Asks the application for credentials through `callback`, returning them without AUTOLOGON.
async fn request_credentials(callback: &js_sys::Function) -> Result<Logon, IronError> {
    let credentials = async {
        let returned = callback
            .call1(&JsValue::NULL, &JsValue::from_str("username-and-password"))
            .map_err(|e| anyhow::Error::msg(format!("credentials callback threw: {}", describe_js_value(&e))))?;

        // A prompt waits for the user, so a promise is the usual return value; `Promise.resolve` passes a plain value through.
        let resolved = JsFuture::from(js_sys::Promise::resolve(&returned))
            .await
            .map_err(|e| anyhow::Error::msg(format!("credentials callback rejected: {}", describe_js_value(&e))))?;

        parse_credentials(&resolved)
    };

    credentials
        .await
        .map_err(|error| IronError::from(error).with_kind(IronErrorKind::LogonFailure))
}

fn parse_credentials(value: &JsValue) -> anyhow::Result<Logon> {
    if !value.is_object() {
        anyhow::bail!("credentials callback must return an object");
    }

    // An empty field from a form left blank counts as left out.
    let username = string_field(value, "username")?
        .filter(|username| !username.is_empty())
        .context("credentials callback returned no username")?;
    let password = string_field(value, "password")?
        .filter(|password| !password.is_empty())
        .context("credentials callback returned no password")?;

    Ok(Logon {
        credentials: Credentials::UsernamePassword { username, password },
        domain: string_field(value, "domain")?.filter(|domain| !domain.is_empty()),
        autologon: false,
        kdc_proxy_url: string_field(value, "kdcProxyUrl")?.filter(|url| !url.is_empty()),
    })
}

/// Reads `key` from `object`, treating an absent, null, or undefined field as `None`.
fn string_field(object: &JsValue, key: &str) -> anyhow::Result<Option<String>> {
    let value = js_sys::Reflect::get(object, &JsValue::from_str(key))
        .map_err(|e| anyhow::Error::msg(format!("couldn't read credential {key}: {}", describe_js_value(&e))))?;

    if value.is_null() || value.is_undefined() {
        return Ok(None);
    }

    value
        .as_string()
        .map(Some)
        .with_context(|| format!("credential {key} must be a string"))
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;

    use super::*;

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn entra_id_sends_no_credentials() {
        // oracle: mutant sending credentials or AUTOLOGON during Entra ID sign-in, where the server takes the user from the token.
        let Some(Ok(logon)) = Logon::resolve(true, None, true).now_or_never() else {
            panic!("Entra ID sign-in needs no callback");
        };

        let Credentials::UsernamePassword { username, password } = &logon.credentials else {
            panic!("password credentials");
        };
        assert!(username.is_empty() && password.is_empty());
        assert_eq!(logon.domain, None);
        assert!(!logon.autologon);
    }

    #[cfg(target_arch = "wasm32")]
    fn credentials_callback() -> js_sys::Function {
        js_sys::Function::new_no_args("return { username: 'alice', password: 'secret', domain: 'CONTOSO' };")
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    async fn entra_id_excludes_a_callback() {
        // oracle: mutant asking for credentials during Entra ID sign-in, where the server takes the user from the token.
        let Err(error) = Logon::resolve(true, Some(&credentials_callback()), true).await else {
            panic!("Entra ID sign-in rejects a credentials callback");
        };

        assert_eq!(
            iron_remote_desktop::IronError::backtrace(&error),
            "Microsoft Entra ID sign-in excludes the credentials callback"
        );
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    async fn callback_credentials_without_credssp_log_on_automatically() {
        // oracle: mutant leaving AUTOLOGON off, so the server shows its logon screen although the application supplied credentials (MS-RDPBCGR 2.2.1.11.1.1 defines what INFO_AUTOLOGON does).
        let Ok(logon) = Logon::resolve(false, Some(&credentials_callback()), false).await else {
            panic!("the callback supplies credentials");
        };

        assert!(logon.autologon);
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    async fn callback_credentials_with_credssp_log_on_automatically() {
        // oracle: reference FreeRDP/FreeRDP@5998385dcc75:libfreerdp/core/connection.c sets AUTOLOGON with a password when the server selects TLS, which a server offered CredSSP may do.
        let Ok(logon) = Logon::resolve(false, Some(&credentials_callback()), true).await else {
            panic!("the callback supplies credentials");
        };

        assert!(logon.autologon);
    }

    #[cfg(target_arch = "wasm32")]
    fn object(fields: &[(&str, JsValue)]) -> JsValue {
        let object = js_sys::Object::new();
        for (key, value) in fields {
            js_sys::Reflect::set(&object, &JsValue::from_str(key), value).expect("set a field on a plain object");
        }
        object.into()
    }

    /// Returns the message `parse_credentials` rejects `value` with.
    #[cfg(target_arch = "wasm32")]
    fn rejection(value: &JsValue) -> String {
        match parse_credentials(value) {
            Ok(_) => panic!("expected the credentials to be rejected"),
            Err(error) => format!("{error:#}"),
        }
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn reads_the_returned_credentials() {
        // oracle: mutant swapping or dropping the returned username, password, domain, or KDC proxy URL.
        let returned = parse_credentials(&object(&[
            ("username", JsValue::from_str("alice")),
            ("password", JsValue::from_str("secret")),
            ("domain", JsValue::from_str("CONTOSO")),
            (
                "kdcProxyUrl",
                JsValue::from_str("https://gateway.example.test/jet/KdcProxy/token"),
            ),
        ]))
        .expect("complete credentials");

        let Credentials::UsernamePassword { username, password } = &returned.credentials else {
            panic!("password credentials");
        };
        assert_eq!((username.as_str(), password.as_str()), ("alice", "secret"));
        assert_eq!(returned.domain.as_deref(), Some("CONTOSO"));
        assert_eq!(
            returned.kdc_proxy_url.as_deref(),
            Some("https://gateway.example.test/jet/KdcProxy/token")
        );
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn domain_and_kdc_proxy_url_are_optional() {
        // oracle: mutant rejecting credentials without a domain or a KDC proxy URL, which a local account has neither of.
        let returned = parse_credentials(&object(&[
            ("username", JsValue::from_str("alice")),
            ("password", JsValue::from_str("secret")),
        ]))
        .expect("credentials without a domain");

        assert_eq!(returned.domain, None);
        assert_eq!(returned.kdc_proxy_url, None);
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn empty_domain_and_kdc_proxy_url_count_as_left_out() {
        // oracle: mutant passing on empty strings, which a form left blank returns for fields the user has none of.
        let returned = parse_credentials(&object(&[
            ("username", JsValue::from_str("alice")),
            ("password", JsValue::from_str("secret")),
            ("domain", JsValue::from_str("")),
            ("kdcProxyUrl", JsValue::from_str("")),
        ]))
        .expect("credentials with empty optional fields");

        assert_eq!(returned.domain, None);
        assert_eq!(returned.kdc_proxy_url, None);
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn non_string_kdc_proxy_url_is_rejected() {
        // oracle: mutant dropping a mistyped KDC proxy URL, which sends Kerberos without the proxy and without telling the application.
        let mistyped = object(&[
            ("username", JsValue::from_str("alice")),
            ("password", JsValue::from_str("secret")),
            ("kdcProxyUrl", JsValue::from_f64(1234.0)),
        ]);

        assert_eq!(rejection(&mistyped), "credential kdcProxyUrl must be a string");
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn non_object_result_is_rejected() {
        // oracle: mutant connecting with empty credentials when the callback resolved to nothing.
        for value in [JsValue::NULL, JsValue::UNDEFINED, JsValue::from_str("alice")] {
            assert_eq!(rejection(&value), "credentials callback must return an object");
        }
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn missing_or_non_string_username_is_rejected() {
        // oracle: mutant defaulting an absent or mistyped username to an empty string.
        let missing = object(&[("password", JsValue::from_str("secret"))]);
        let mistyped = object(&[
            ("username", JsValue::from_f64(1234.0)),
            ("password", JsValue::from_str("secret")),
        ]);

        assert_eq!(rejection(&missing), "credentials callback returned no username");
        assert_eq!(rejection(&mistyped), "credential username must be a string");
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn missing_or_non_string_password_is_rejected() {
        // oracle: mutant defaulting an absent or mistyped password to an empty string.
        let missing = object(&[("username", JsValue::from_str("alice"))]);
        let mistyped = object(&[
            ("username", JsValue::from_str("alice")),
            ("password", JsValue::from_f64(1234.0)),
        ]);

        assert_eq!(rejection(&missing), "credentials callback returned no password");
        assert_eq!(rejection(&mistyped), "credential password must be a string");
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn empty_username_or_password_is_rejected() {
        // oracle: mutant connecting with a blank login form, which fails only later at the server, or logs on with empty credentials without CredSSP.
        let empty_username = object(&[
            ("username", JsValue::from_str("")),
            ("password", JsValue::from_str("secret")),
        ]);
        let empty_password = object(&[
            ("username", JsValue::from_str("alice")),
            ("password", JsValue::from_str("")),
        ]);

        assert_eq!(rejection(&empty_username), "credentials callback returned no username");
        assert_eq!(rejection(&empty_password), "credentials callback returned no password");
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn non_string_domain_is_rejected() {
        // oracle: mutant dropping a mistyped domain, which logs on to the wrong domain without telling the application.
        let mistyped = object(&[
            ("username", JsValue::from_str("alice")),
            ("password", JsValue::from_str("secret")),
            ("domain", JsValue::from_f64(1234.0)),
        ]);

        assert_eq!(rejection(&mistyped), "credential domain must be a string");
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test::wasm_bindgen_test]
    fn description_leaves_out_object_contents() {
        // oracle: mutant formatting the value with `Debug`, which prints a plain object, credentials included.
        let credentials = object(&[("password", JsValue::from_str("secret"))]);

        assert!(!describe_js_value(&credentials).contains("secret"));
    }
}
