//! RemoteApp ([MS-RDPERP]): programs that run on the server and show as their own windows.
//!
//! The `remote_app` extension starts a session in RemoteApp mode with a program, over the RAIL static channel
//! ([`ironrdp_rail::client::RailClient`]).
//! The server's windows are composed onto the session's one canvas ([`desktop::RailDesktop`]).
//! The windows a taskbar would list go to the `rail_windows_callback`.
//! `rail_window_command` restores, minimizes, maximizes, closes or activates one, since a minimized window has no
//! other way back.
//!
//! [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/

pub(crate) mod desktop;
pub(crate) mod move_size;

use anyhow::Context as _;
use ironrdp::pdu::rdp::capability_sets::RailSupportLevel;
use ironrdp_rail::client::{RailClient, RailInputEvent};
use ironrdp_rail::pdu::{
    ActivatePdu, ClientStatusPdu, ExecutePdu, ExecuteResult, ExecuteResultPdu, SystemCommand, SystemCommandPdu,
};
use wasm_bindgen::{JsCast as _, JsValue};

use self::desktop::ListedWindow;

/// How long after the server's RAIL handshake the queued launches and window commands are released.
/// The client does not observe desktop synchronization, so it waits as `ironrdp-client` does.
pub(crate) const RELEASE_AFTER_HANDSHAKE_MS: u32 = 250;

/// The RAIL Client Status flags a RemoteApp session reports ([MS-RDPERP] 2.2.2.2.2 Client Information PDU).
/// They are the ones `RailClient` reports by default, and two more.
/// `ALLOW_LOCAL_MOVE_SIZE`, since windows are moved and resized on the client ([`move_size`]).
/// `WINDOW_RESIZE_MARGIN`, since a local move or resize reports a window's rectangle with its resize margins.
/// Without it the server need not send them, and a move or resize lands short by them.
///
/// [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/
const CLIENT_STATUS_FLAGS: u32 = ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE
    | ClientStatusPdu::WINDOW_RESIZE_MARGIN
    | ClientStatusPdu::Z_ORDER_SYNC
    | ClientStatusPdu::POWER_DISPLAY_REQUEST
    | ClientStatusPdu::BIDIRECTIONAL_CLOAK;

/// The RemoteApp support a RemoteApp session advertises ([MS-RDPERP] 2.2.1.1.1 Remote Programs Capability Set).
/// `HANDSHAKE_EX_SUPPORTED` lets the server answer with a HandshakeEx PDU (2.2.2.2.3).
/// Its flags report Enhanced RemoteApp (`HIDEF`) and the extended system parameters the client may send.
/// The RAIL channel answers it as it answers a Handshake PDU.
///
/// [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/
pub(crate) const REMOTE_APP_SUPPORT_LEVEL: RailSupportLevel =
    RailSupportLevel::SUPPORTED.union(RailSupportLevel::HANDSHAKE_EX_SUPPORTED);

/// The RAIL channel of a RemoteApp session, for a client of `client_build` with a `width` by `height` desktop.
pub(crate) fn channel(client_build: u32, width: u16, height: u16) -> RailClient {
    RailClient::new(client_build, width, height).with_client_status_flags(CLIENT_STATUS_FLAGS)
}

/// A program to start in RemoteApp mode, from the value of the `remote_app` extension or of `rail_execute`.
/// The value is `{ program, arguments?, workingDirectory? }`.
pub(crate) fn parse_remote_app(value: &JsValue) -> anyhow::Result<ExecutePdu> {
    let object = value
        .dyn_ref::<js_sys::Object>()
        .context("expected { program, arguments, workingDirectory }")?;
    let program = string_property(object, "program")?.context("`program` is required")?;
    anyhow::ensure!(!program.is_empty(), "`program` is empty");
    Ok(ExecutePdu {
        flags: 0,
        executable: program,
        working_directory: string_property(object, "workingDirectory")?.unwrap_or_default(),
        arguments: string_property(object, "arguments")?.unwrap_or_default(),
    })
}

fn string_property(object: &js_sys::Object, key: &str) -> anyhow::Result<Option<String>> {
    let value = js_sys::Reflect::get(object, &JsValue::from_str(key))
        .map_err(|error| anyhow::anyhow!("get property `{key}`: {error:?}"))?;
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    value
        .as_string()
        .map(Some)
        .with_context(|| format!("`{key}` must be a string"))
}

/// What the page asks of a RemoteApp session.
#[derive(Debug)]
pub(crate) enum RailCommand {
    /// Another program in the same session.
    Execute(ExecutePdu),
    /// A command for one of the server's windows.
    Window(RailInputEvent),
}

/// A window command, from the value of `rail_window_command`, `{ windowId, command }`.
/// The command is `activate`, `restore`, `minimize`, `maximize` or `close` ([MS-RDPERP] 2.2.2.6.1 Client Activate PDU
/// and 2.2.2.6.3 Client System Command PDU).
///
/// [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/
pub(crate) fn parse_window_command(value: &JsValue) -> anyhow::Result<RailInputEvent> {
    let object = value
        .dyn_ref::<js_sys::Object>()
        .context("expected { windowId, command }")?;
    let window_id = js_sys::Reflect::get(object, &JsValue::from_str("windowId"))
        .ok()
        .and_then(|id| id.as_f64())
        .filter(|id| id.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(id))
        .context("`windowId` must be a window ID")?;
    #[expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "validated as an integer in the u32 range"
    )]
    let window_id = window_id as u32;
    let command = string_property(object, "command")?.context("`command` is required")?;
    let system_command = |command| RailInputEvent::SystemCommand(SystemCommandPdu { window_id, command });
    Ok(match command.as_str() {
        "activate" => RailInputEvent::Activate(ActivatePdu {
            window_id,
            enabled: true,
        }),
        "restore" => system_command(SystemCommand::Restore),
        "minimize" => system_command(SystemCommand::Minimize),
        "maximize" => system_command(SystemCommand::Maximize),
        "close" => system_command(SystemCommand::Close),
        other => anyhow::bail!("unknown window command `{other}`"),
    })
}

/// The window list as the `rail_windows_callback` receives it: `[{ id, title, state, active }]`.
pub(crate) fn window_list_to_js(windows: &[ListedWindow]) -> JsValue {
    let list = js_sys::Array::new();
    for window in windows {
        let entry = js_sys::Object::new();
        set(&entry, "id", &JsValue::from(window.id));
        set(&entry, "title", &JsValue::from_str(&window.title));
        set(&entry, "state", &JsValue::from_str(window.state.as_str()));
        set(&entry, "active", &JsValue::from_bool(window.active));
        list.push(&entry);
    }
    list.into()
}

/// A launch's result as the `rail_execute_result_callback` receives it, `{ program, result, code }`.
/// The result is `ok`, `hookNotLoaded`, `decodeFailed`, `notInAllowList`, `fileNotFound`, `fail` or `sessionLocked`
/// ([MS-RDPERP] 2.2.2.3.2 Server Execute Result PDU), and the code is the server's raw result.
///
/// [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/
pub(crate) fn execute_result_to_js(result: &ExecuteResultPdu) -> JsValue {
    let name = match result.result {
        ExecuteResult::Ok => "ok",
        ExecuteResult::HookNotLoaded => "hookNotLoaded",
        ExecuteResult::DecodeFailed => "decodeFailed",
        ExecuteResult::NotInAllowlist => "notInAllowList",
        ExecuteResult::FileNotFound => "fileNotFound",
        ExecuteResult::Fail => "fail",
        ExecuteResult::SessionLocked => "sessionLocked",
    };
    let entry = js_sys::Object::new();
    set(&entry, "program", &JsValue::from_str(&result.executable));
    set(&entry, "result", &JsValue::from_str(name));
    set(&entry, "code", &JsValue::from(result.raw_result));
    entry.into()
}

fn set(object: &js_sys::Object, key: &str, value: &JsValue) {
    // Setting a property on a plain object cannot fail.
    let _ = js_sys::Reflect::set(object, &JsValue::from_str(key), value);
}

#[cfg(test)]
mod support_level_tests {
    use super::*;

    // oracle: spec MS-RDPERP §2.2.1.1.1 - TS_RAIL_LEVEL_HANDSHAKE_EX_SUPPORTED advertises the HandshakeEx PDU, and
    // MUST be 0 when TS_RAIL_LEVEL_SUPPORTED is.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_remote_app_session_offers_the_handshake_ex_pdu() {
        assert!(
            REMOTE_APP_SUPPORT_LEVEL.contains(RailSupportLevel::SUPPORTED | RailSupportLevel::HANDSHAKE_EX_SUPPORTED)
        );
    }
}

// These tests read and write JavaScript values.
#[cfg(test)]
#[cfg(target_arch = "wasm32")]
mod tests {
    use wasm_bindgen_test::wasm_bindgen_test;

    use super::*;

    fn object(entries: &[(&str, JsValue)]) -> JsValue {
        let object = js_sys::Object::new();
        for (key, value) in entries {
            set(&object, key, value);
        }
        object.into()
    }

    fn get(object: &JsValue, key: &str) -> JsValue {
        js_sys::Reflect::get(object, &JsValue::from_str(key)).unwrap()
    }

    // oracle: spec MS-RDPERP §2.2.2.3.1 - ExeOrFile, WorkingDir and Arguments of the Client Execute PDU.
    #[wasm_bindgen_test]
    fn a_remote_app_names_the_program_its_arguments_and_its_working_directory() {
        let execute = parse_remote_app(&object(&[
            ("program", "||notepad".into()),
            ("arguments", "readme.txt".into()),
            ("workingDirectory", "C:\\Users".into()),
        ]))
        .unwrap();

        assert_eq!(execute.executable, "||notepad");
        assert_eq!(execute.arguments, "readme.txt");
        assert_eq!(execute.working_directory, "C:\\Users");
    }

    // oracle: spec MS-RDPERP §2.2.2.3.1 - WorkingDir and Arguments are optional, ExeOrFile is not.
    #[wasm_bindgen_test]
    fn a_remote_app_needs_a_program_and_nothing_else() {
        let execute = parse_remote_app(&object(&[("program", "notepad.exe".into())])).unwrap();
        assert_eq!(execute.arguments, "");
        assert_eq!(execute.working_directory, "");

        assert!(parse_remote_app(&object(&[])).is_err());
        assert!(parse_remote_app(&object(&[("program", "".into())])).is_err());
        assert!(parse_remote_app(&object(&[("program", 7.into())])).is_err());
        assert!(parse_remote_app(&"notepad.exe".into()).is_err());
    }

    // oracle: spec MS-RDPERP §2.2.2.6.1 (Client Activate PDU) and §2.2.2.6.3 (Client System Command PDU).
    #[wasm_bindgen_test]
    fn each_window_command_is_the_pdu_a_taskbar_sends() {
        let command = |name: &str| parse_window_command(&object(&[("windowId", 42.into()), ("command", name.into())]));
        let system_command = |command| RailInputEvent::SystemCommand(SystemCommandPdu { window_id: 42, command });

        assert_eq!(
            command("activate").unwrap(),
            RailInputEvent::Activate(ActivatePdu {
                window_id: 42,
                enabled: true
            })
        );
        assert_eq!(command("restore").unwrap(), system_command(SystemCommand::Restore));
        assert_eq!(command("minimize").unwrap(), system_command(SystemCommand::Minimize));
        assert_eq!(command("maximize").unwrap(), system_command(SystemCommand::Maximize));
        assert_eq!(command("close").unwrap(), system_command(SystemCommand::Close));
        assert!(command("move").is_err());
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.1 - a window ID is a 32-bit unsigned integer.
    #[wasm_bindgen_test]
    fn a_window_command_needs_a_32_bit_window_id() {
        let command = |id: JsValue| parse_window_command(&object(&[("windowId", id), ("command", "close".into())]));

        assert!(command(JsValue::from(f64::from(u32::MAX))).is_ok());
        assert!(command(JsValue::from(f64::from(u32::MAX) + 1.0)).is_err());
        assert!(command(JsValue::from(-1)).is_err());
        assert!(command(JsValue::from(1.5)).is_err());
        assert!(command("1".into()).is_err());
    }

    // oracle: spec MS-RDPERP §2.2.2.3.2 for what each ExecResult means.
    // oracle: reference web-client/iron-remote-desktop-rdp/src/main.ts names each one in `RemoteAppExecuteResult`.
    #[wasm_bindgen_test]
    fn a_launch_result_is_named_after_the_server_s_answer() {
        for (result, name) in [
            (ExecuteResult::Ok, "ok"),
            (ExecuteResult::HookNotLoaded, "hookNotLoaded"),
            (ExecuteResult::DecodeFailed, "decodeFailed"),
            (ExecuteResult::NotInAllowlist, "notInAllowList"),
            (ExecuteResult::FileNotFound, "fileNotFound"),
            (ExecuteResult::Fail, "fail"),
            (ExecuteResult::SessionLocked, "sessionLocked"),
        ] {
            let js = execute_result_to_js(&ExecuteResultPdu {
                flags: 0,
                result,
                raw_result: 0x8007_0002,
                executable: "notepad.exe".to_owned(),
            });

            assert_eq!(get(&js, "result").as_string().as_deref(), Some(name));
            assert_eq!(get(&js, "code").as_f64(), Some(f64::from(0x8007_0002u32)));
            assert_eq!(get(&js, "program").as_string().as_deref(), Some("notepad.exe"));
        }
    }
}
