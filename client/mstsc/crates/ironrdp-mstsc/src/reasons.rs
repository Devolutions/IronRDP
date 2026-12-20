//! Plain-language explanations of why a session ended.
//!
//! The codes are the ones `IMsTscAxEvents::OnDisconnected` and `ExtendedDisconnectReason` document.
//! The control's own description, when it has one, is shown next to this wording and never replaced by it.

/// The `ExtendedDisconnectReason` values that name a specific cause.
fn explain_extended(extended: i32) -> Option<&'static str> {
    Some(match extended {
        3 => "The remote computer ended the session because it was idle for too long.",
        4 => "The remote computer ended the connection because signing in took too long.",
        5 => "Another connection to the remote computer replaced this session.",
        6 => "The remote computer ran out of memory.",
        7 => "The remote computer refused the connection.",
        8 => "The remote computer refused the connection because of its security policy.",
        9 => "Your account does not have the rights to connect to the remote computer.",
        10 => "The remote computer does not accept saved credentials. Type them again.",
        11 => "Activity on the remote computer ended the session.",
        12 => "The session ended because you signed out of the remote computer.",
        256..=267 => "The remote computer could not issue a license, so it refused the connection.",
        768 => "The remote computer rejected the credentials.",
        4096..=32767 => "The remote computer reported a protocol error. Its event log may have details.",
        _ => return None,
    })
}

/// The `OnDisconnected` reasons that name a specific cause.
fn explain_reason(reason: i32) -> Option<&'static str> {
    Some(match reason {
        3 => "The remote computer ended the session.",
        0x104 | 0x208 | 0x508 | 0x604 => "The computer name could not be found. Check the name and your network.",
        0x308 | 0x804 => "The address of the remote computer is not valid.",
        0x204 => {
            "No connection could be made to the remote computer. It may be off, unreachable or blocking remote connections."
        }
        0x108 | 0x704 => "The remote computer did not respond in time.",
        0x304 | 0x404 | 0x904 => "The connection to the remote computer was lost.",
        0x106 | 0x206 | 0x306 => "This computer ran out of memory.",
        0x408 => "An internal error stopped the connection.",
        0x406 | 0x506 | 0x606 | 0x706 | 0x906 | 0xA06 | 0xB06 | 0xC06 | 0xC08 => {
            "The connection could not be secured. The security data or encryption was not accepted."
        }
        0x808 | 0x908 => "The remote computer could not license the connection.",
        0x807 => "Signing in failed. Check the user name and password.",
        0xA07 => "The remote computer has no account with that user name.",
        0xB07 => "The account is disabled.",
        0xC07 => "The account has restrictions that prevent signing in.",
        0xD07 => "The account is locked out.",
        0xE07 => "The account has expired.",
        0xF07 => "The password has expired.",
        0x1207 => "The password must be changed before signing in.",
        0x1607 => "Policy does not allow passing your credentials to that computer.",
        0x1707 => "Policy allows passing credentials only after the computer proves its identity.",
        0x1807 => "No server could verify the account. Check the domain name and network.",
        0x1B07 => "The certificate that the remote computer sent has expired.",
        0x1C07 => "The smart card PIN was not correct.",
        0x2107 => "The remote computer does not accept saved credentials. Type them again.",
        0x2207 => "The smart card is blocked.",
        _ => return None,
    })
}

/// Explains the codes, preferring the extended reason because it is the more specific of the two.
pub(crate) fn explain(reason: i32, extended: Option<i32>) -> Option<&'static str> {
    extended.and_then(explain_extended).or_else(|| explain_reason(reason))
}

/// Whether the codes mean the user or this client ended the session, which needs no explanation.
pub(crate) fn is_requested(reason: i32, extended: Option<i32>) -> bool {
    matches!(reason, 1 | 2) || matches!((reason, extended), (0, Some(1)) | (0 | 3, Some(2 | 11 | 12)))
}

/// Whether the control ended the session itself because the local user asked it to, as its own connection bar does.
pub(crate) fn is_local_close(reason: i32, extended: Option<i32>) -> bool {
    reason == 1 || (reason == 0 && extended == Some(1))
}

/// Whether the codes mean the remote computer was never reached, so no credentials were sent to it.
pub(crate) fn is_unreached(reason: i32) -> bool {
    matches!(reason, 0x104 | 0x204 | 0x208 | 0x308 | 0x508 | 0x604 | 0x804)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_local_user_closing_the_control_is_a_local_close() {
        assert!(is_local_close(1, None));
        assert!(is_local_close(1, Some(0)));
        assert!(is_local_close(0, Some(1)));
        assert!(!is_local_close(2, Some(0)));
        assert!(!is_local_close(0, Some(2)));
        assert!(!is_local_close(3, Some(1)));
        assert!(!is_local_close(0, None));
    }

    #[test]
    fn a_local_or_remote_user_ending_the_session_is_not_a_failure() {
        assert!(is_requested(1, None));
        assert!(is_requested(2, Some(0)));
        assert!(is_requested(0, Some(1)));
        assert!(!is_requested(3, Some(0)));
        assert!(!is_requested(0, Some(0)));
        assert!(!is_requested(0x108, None));
    }

    #[test]
    fn server_logoff_returns_to_the_dialog_without_a_failure() {
        // oracle: spec ExtendedDisconnectReasonCode
        assert!(is_requested(3, Some(12)));
        assert!(is_requested(0, Some(12)));
        assert!(is_requested(2, Some(12)));
        assert!(!is_local_close(3, Some(12)));
        assert!(!is_local_close(0, Some(12)));
        assert!(!is_local_close(2, Some(12)));
    }

    #[test]
    fn genuine_failures_are_not_user_requested_disconnects() {
        // oracle: mutant classifying an unknown or failed disconnect as a requested logoff
        assert!(!is_requested(0, None));
        assert!(!is_requested(0, Some(0)));
        assert!(!is_requested(3, Some(0)));
        assert!(!is_requested(3, Some(3)));
        assert!(!is_requested(3, Some(9)));
        assert!(!is_requested(0x904, Some(12)));
        assert!(!is_requested(0x807, Some(12)));
        assert!(!is_requested(0x1B07, Some(12)));
    }

    #[test]
    fn only_failures_to_reach_the_computer_leave_saved_credentials_trusted() {
        // oracle: spec IMsTscAxEvents::OnDisconnected reason codes
        for unreached in [0x104, 0x204, 0x208, 0x308, 0x508, 0x604, 0x804] {
            assert!(is_unreached(unreached), "{unreached:#x}");
        }
        // The IronRDP control reports a rejected CredSSP sign-in without a reason.
        for reached in [0, 3, 0x108, 0x807, 0x904, 0x2107] {
            assert!(!is_unreached(reached), "{reached:#x}");
        }
    }

    #[test]
    fn the_extended_reason_wins_over_the_reason() {
        let replaced = explain(3, Some(5)).expect("extended reason 5 is documented");
        assert!(replaced.contains("replaced"));
        let by_server = explain(3, Some(0)).expect("reason 3 is documented");
        assert!(by_server.contains("ended the session"));
    }

    #[test]
    fn documented_reasons_are_explained_and_unknown_ones_are_not() {
        assert!(explain(0x807, None).is_some_and(|text| text.contains("user name and password")));
        assert!(explain(0x108, Some(0)).is_some());
        assert_eq!(explain(0, Some(0)), None);
        assert_eq!(explain(0x5555, None), None);
    }

    #[test]
    fn remote_requested_disconnects_are_not_local_window_closes() {
        // oracle: reference crates/ironrdp-pdu/src/rdp/server_error_info.rs ProtocolIndependentCode.
        for (name, extended) in [
            ("administrative_logoff", 2),
            ("server_user_disconnect", 11),
            ("user_logoff", 12),
        ] {
            for reason in [0, 3] {
                assert!(is_requested(reason, Some(extended)), "{name}: reason={reason}");
                assert!(!is_local_close(reason, Some(extended)), "{name}: reason={reason}");
            }
        }
    }

    #[test]
    fn server_error_info_failures_are_not_clean_signouts() {
        // oracle: reference crates/ironrdp-pdu/src/rdp/server_error_info.rs server and licensing failure codes.
        // oracle: mutant classifying an unrecognized extended failure as a clean signout.
        for (name, extended) in [
            ("fresh_credentials_required", 10),
            ("adjacent_to_logoff", 13),
            ("driver_not_ready", 15),
            ("dwm_crash", 16),
            ("driver_failure", 17),
            ("driver_interface_failure", 18),
            ("winlogon_crash", 23),
            ("csrss_crash", 24),
            ("server_shutdown", 25),
            ("server_reboot", 26),
            ("license_server_missing", 257),
            ("protocol_failure", 0x112F),
            ("unknown", i32::MAX),
            ("invalid_signed", i32::MIN),
        ] {
            for reason in [0, 3] {
                assert!(!is_requested(reason, Some(extended)), "{name}: reason={reason}");
                assert!(!is_local_close(reason, Some(extended)), "{name}: reason={reason}");
            }
        }
    }

    #[test]
    fn failed_primary_reasons_are_not_hidden_by_clean_extended_codes() {
        // oracle: mutant hiding a failed connection behind a stale user-requested extended disconnect code.
        for (cause, reason) in [
            ("name_not_found", 0x104),
            ("connection_refused", 0x204),
            ("timeout", 0x108),
            ("transport_lost", 0x904),
            ("authentication", 0x807),
            ("certificate_expired", 0x1B07),
        ] {
            for (end, extended) in [
                ("api_disconnect", 1),
                ("administrative_logoff", 2),
                ("server_user_disconnect", 11),
                ("user_logoff", 12),
            ] {
                assert!(!is_requested(reason, Some(extended)), "{cause}: {end}");
                assert!(!is_local_close(reason, Some(extended)), "{cause}: {end}");
            }
        }
    }
}
