//! The `IMsTscAxEvents` sink that turns the control's event calls into plain values.

#![expect(
    clippy::inline_always,
    clippy::as_pointer_underscore,
    clippy::transmute_ptr_to_ptr,
    reason = "the `interface` and `implement` macros generate this code"
)]

use windows::Win32::Foundation::{DISP_E_BADPARAMCOUNT, DISP_E_UNKNOWNNAME, E_INVALIDARG, E_NOTIMPL, VARIANT_FALSE};
use windows::Win32::System::Com::{
    DISPATCH_FLAGS, DISPPARAMS, EXCEPINFO, IDispatch, IDispatch_Impl, IDispatch_Vtbl, ITypeInfo,
};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_BYREF};
use windows_core::{GUID, PCWSTR, Result, implement, interface};

const DISPID_ON_CONNECTING: i32 = 1;
const DISPID_ON_CONNECTED: i32 = 2;
const DISPID_ON_LOGIN_COMPLETE: i32 = 3;
const DISPID_ON_DISCONNECTED: i32 = 4;
const DISPID_ON_REQUEST_GO_FULL_SCREEN: i32 = 8;
const DISPID_ON_REQUEST_LEAVE_FULL_SCREEN: i32 = 9;
const DISPID_ON_FATAL_ERROR: i32 = 10;
const DISPID_ON_REMOTE_DESKTOP_SIZE_CHANGE: i32 = 12;
const DISPID_ON_REQUEST_CONTAINER_MINIMIZE: i32 = 14;
const DISPID_ON_CONFIRM_CLOSE: i32 = 15;
const DISPID_ON_AUTHENTICATION_WARNING_DISPLAYED: i32 = 18;
const DISPID_ON_LOGON_ERROR: i32 = 0x16;
const DISPID_ON_CONNECTION_BAR_PULL_DOWN: i32 = 30;
const DISPID_ON_NETWORK_STATUS_CHANGED: i32 = 32;
const DISPID_ON_AUTO_RECONNECTED: i32 = 33;
const DISPID_ON_AUTO_RECONNECTING2: i32 = 34;

/// The event dispinterface of the `MSTSCLib` control.
#[interface("336D5562-EFA8-482E-8CB3-C5C0FC7A7DB6")]
pub(crate) unsafe trait IMsTscAxEvents: IDispatch {}

/// A control event the shell reacts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event {
    Connecting,
    Connected,
    LoginComplete,
    Disconnected {
        reason: i32,
    },
    FatalError {
        code: i32,
    },
    LogonError {
        code: i32,
    },
    DesktopSizeChanged {
        width: i32,
        height: i32,
    },
    CertificateWarningShown,
    /// The control asks its container to enter full screen, because the container owns that transition.
    RequestGoFullScreen,
    RequestLeaveFullScreen,
    RequestMinimize,
    ConnectionBarPullDown,
    NetworkStatusChanged(NetworkStatus),
    /// The user asked the control to close, for example from its own connection bar, and the control waits for the container's answer.
    /// The sink has already refused on the control's behalf, so the shell decides afterwards whether to end the session.
    CloseRequested,
    Reconnecting {
        attempt: i32,
        maximum: i32,
    },
    Reconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NetworkStatus {
    pub(crate) quality: u32,
    pub(crate) bandwidth_kbps: Option<u32>,
    pub(crate) rtt_ms: Option<u32>,
}

impl NetworkStatus {
    fn from_arguments(arguments: &[VARIANT]) -> Result<Self> {
        let [rtt, bandwidth, quality] = arguments else {
            return Err(DISP_E_BADPARAMCOUNT.into());
        };
        let quality = u32::try_from(quality)?;
        if 4 < quality {
            return Err(E_INVALIDARG.into());
        }
        Ok(Self {
            quality,
            bandwidth_kbps: metric(i32::try_from(bandwidth)?)?,
            rtt_ms: metric(i32::try_from(rtt)?)?,
        })
    }

    pub(crate) fn quality_text(self) -> &'static str {
        match self.quality {
            1 => "Poor",
            2 => "Fair",
            3 => "Good",
            4 => "Excellent",
            _ => "Not reported",
        }
    }

    pub(crate) fn description(self) -> String {
        let bandwidth = self
            .bandwidth_kbps
            .map_or_else(|| "Not reported".to_owned(), |value| format!("{value} kbps"));
        let latency = self
            .rtt_ms
            .map_or_else(|| "Not reported".to_owned(), |value| format!("{value} ms"));
        format!(
            "Connection quality: {}.\nAvailable bandwidth: {bandwidth}.\nRound-trip latency: {latency}.",
            self.quality_text()
        )
    }
}

fn metric(value: i32) -> Result<Option<u32>> {
    match value {
        -1 => Ok(None),
        value => u32::try_from(value).map(Some).map_err(|_| E_INVALIDARG.into()),
    }
}

#[implement(IMsTscAxEvents)]
pub(crate) struct EventSink {
    on_event: Box<dyn Fn(Event)>,
}

impl EventSink {
    pub(crate) fn new(on_event: impl Fn(Event) + 'static) -> Self {
        Self {
            on_event: Box::new(on_event),
        }
    }
}

#[expect(
    clippy::renamed_function_params,
    reason = "the trait uses Windows SDK parameter names, which are less readable"
)]
impl IDispatch_Impl for EventSink_Impl {
    fn GetTypeInfoCount(&self) -> Result<u32> {
        Ok(0)
    }

    fn GetTypeInfo(&self, _index: u32, _lcid: u32) -> Result<ITypeInfo> {
        Err(E_NOTIMPL.into())
    }

    fn GetIDsOfNames(
        &self,
        _riid: *const GUID,
        _names: *const PCWSTR,
        _count: u32,
        _lcid: u32,
        _dispids: *mut i32,
    ) -> Result<()> {
        Err(DISP_E_UNKNOWNNAME.into())
    }

    fn Invoke(
        &self,
        dispid: i32,
        _riid: *const GUID,
        _lcid: u32,
        _flags: DISPATCH_FLAGS,
        params: *const DISPPARAMS,
        _result: *mut VARIANT,
        _exception: *mut EXCEPINFO,
        _arg_error: *mut u32,
    ) -> Result<()> {
        // SAFETY: the caller passes a parameter block that is valid for the call, or null.
        let arguments = unsafe { params.as_ref() }.map_or(&[][..], |params| {
            if params.rgvarg.is_null() {
                &[]
            } else {
                #[expect(clippy::as_conversions, reason = "u32 to usize cannot truncate on Windows targets")]
                let count = params.cArgs as usize;
                // SAFETY: `rgvarg` holds `cArgs` initialised variants for the duration of the call.
                unsafe { core::slice::from_raw_parts(params.rgvarg, count) }
            }
        });
        // Automation lists the arguments last to first.
        let integer = |index: usize| {
            arguments
                .len()
                .checked_sub(index + 1)
                .and_then(|slot| i32::try_from(&arguments[slot]).ok())
                .unwrap_or_default()
        };

        let event = match dispid {
            DISPID_ON_CONNECTING => Event::Connecting,
            DISPID_ON_CONNECTED => Event::Connected,
            DISPID_ON_LOGIN_COMPLETE => Event::LoginComplete,
            DISPID_ON_DISCONNECTED => Event::Disconnected { reason: integer(0) },
            DISPID_ON_FATAL_ERROR => Event::FatalError { code: integer(0) },
            // Winlogon reports progress and session-choice dialogs through the same event as failures.
            DISPID_ON_LOGON_ERROR if matches!(integer(0), -5..=-2) => return Ok(()),
            DISPID_ON_LOGON_ERROR => Event::LogonError { code: integer(0) },
            DISPID_ON_REMOTE_DESKTOP_SIZE_CHANGE => Event::DesktopSizeChanged {
                width: integer(0),
                height: integer(1),
            },
            DISPID_ON_AUTHENTICATION_WARNING_DISPLAYED => Event::CertificateWarningShown,
            DISPID_ON_REQUEST_GO_FULL_SCREEN => Event::RequestGoFullScreen,
            DISPID_ON_REQUEST_LEAVE_FULL_SCREEN => Event::RequestLeaveFullScreen,
            DISPID_ON_REQUEST_CONTAINER_MINIMIZE => Event::RequestMinimize,
            DISPID_ON_CONNECTION_BAR_PULL_DOWN => Event::ConnectionBarPullDown,
            DISPID_ON_NETWORK_STATUS_CHANGED => Event::NetworkStatusChanged(NetworkStatus::from_arguments(arguments)?),
            // An answer that cannot be given leaves the control's default, which is to close without asking.
            DISPID_ON_CONFIRM_CLOSE if refuse_close(arguments) => Event::CloseRequested,
            // The arguments are the disconnect reason, network availability, the attempt and the attempt limit.
            DISPID_ON_AUTO_RECONNECTING2 => Event::Reconnecting {
                attempt: integer(2),
                maximum: integer(3),
            },
            DISPID_ON_AUTO_RECONNECTED => Event::Reconnected,
            // Events the shell does not use are accepted and dropped.
            _ => return Ok(()),
        };
        (self.on_event)(event);
        Ok(())
    }
}

impl IMsTscAxEvents_Impl for EventSink_Impl {}

/// Answers `false` to the control's `OnConfirmClose`, whose only argument is a boolean passed by reference.
///
/// The answer must be written during the call, because the control reads it as soon as the call returns and the pointer is not valid afterwards.
/// Returns whether the answer was written.
fn refuse_close(arguments: &[VARIANT]) -> bool {
    let Some(argument) = arguments.first() else {
        return false;
    };
    // SAFETY: every variant starts with the type tag, and the tag is checked before the pointer member is read.
    let header = unsafe { &argument.Anonymous.Anonymous };
    if header.vt != VT_BOOL | VT_BYREF {
        return false;
    }
    // SAFETY: a by-reference boolean variant holds a pointer to the caller's boolean, or null.
    let pointer = unsafe { header.Anonymous.pboolVal };
    // SAFETY: the pointer is null or valid for the duration of the call, and nothing else accesses the boolean during it.
    let answer = unsafe { pointer.as_mut() };
    answer.is_some_and(|answer| {
        *answer = VARIANT_FALSE;
        true
    })
}

#[cfg(test)]
mod tests {
    use core::cell::RefCell;
    use core::mem::ManuallyDrop;
    use core::ptr;
    use std::rc::Rc;

    use windows::Win32::Foundation::{VARIANT_BOOL, VARIANT_TRUE};
    use windows::Win32::System::Com::DISPATCH_METHOD;
    use windows::Win32::System::Variant::{VARIANT_0, VARIANT_0_0, VARIANT_0_0_0};
    use windows_core::{BSTR, ComObject, Interface as _};

    use super::*;

    fn variant_bool_byref(value: &mut VARIANT_BOOL) -> VARIANT {
        VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                    vt: VT_BOOL | VT_BYREF,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: VARIANT_0_0_0 {
                        pboolVal: ptr::from_mut(value),
                    },
                }),
            },
        }
    }

    fn invoke(sink: &IDispatch, arguments: &mut [VARIANT]) -> Result<()> {
        invoke_event(sink, DISPID_ON_CONFIRM_CLOSE, arguments)
    }

    fn invoke_event(sink: &IDispatch, dispid: i32, arguments: &mut [VARIANT]) -> Result<()> {
        let params = DISPPARAMS {
            rgvarg: arguments.as_mut_ptr(),
            rgdispidNamedArgs: ptr::null_mut(),
            cArgs: u32::try_from(arguments.len()).expect("a few arguments"),
            cNamedArgs: 0,
        };
        // SAFETY: the parameter block and its arguments outlive the call, and the optional outputs are null.
        unsafe {
            sink.Invoke(
                dispid,
                &GUID::zeroed(),
                0,
                DISPATCH_METHOD,
                &raw const params,
                None,
                None,
                None,
            )
        }
    }

    fn sink(events: &Rc<RefCell<Vec<Event>>>) -> IDispatch {
        let events = Rc::clone(events);
        let sink: IMsTscAxEvents =
            ComObject::new(EventSink::new(move |event| events.borrow_mut().push(event))).to_interface();
        sink.cast().expect("the event interface is a dispatch interface")
    }

    #[test]
    fn logon_progress_does_not_turn_a_clean_disconnect_into_an_error() {
        // oracle: spec IMsTscAxEvents::OnLogonError §Parameters defines -2 through -5 as Winlogon progress.
        let events = Rc::new(RefCell::new(Vec::new()));
        let sink = sink(&events);
        for code in [-2, -3, -4, -5] {
            invoke_event(&sink, DISPID_ON_LOGON_ERROR, &mut [VARIANT::from(code)]).unwrap();
        }
        invoke_event(&sink, DISPID_ON_LOGIN_COMPLETE, &mut []).unwrap();

        assert_eq!(*events.borrow(), [Event::LoginComplete]);
    }

    #[test]
    fn logon_failures_keep_their_numeric_codes() {
        // oracle: spec IMsTscAxEvents::OnLogonError §Parameters distinguishes failures from arbitration progress.
        let events = Rc::new(RefCell::new(Vec::new()));
        let sink = sink(&events);
        for code in [-7, -6, -1, 0, 1, 2, 3, -1_073_741_715] {
            events.borrow_mut().clear();
            invoke_event(&sink, DISPID_ON_LOGON_ERROR, &mut [VARIANT::from(code)]).unwrap();
            assert_eq!(*events.borrow(), [Event::LogonError { code }]);
        }
        // oracle: mutant dropping an unrecognized code from the documented non-exhaustive list.
        events.borrow_mut().clear();
        invoke_event(&sink, DISPID_ON_LOGON_ERROR, &mut [VARIANT::from(-8)]).unwrap();
        assert_eq!(*events.borrow(), [Event::LogonError { code: -8 }]);
    }

    #[test]
    fn network_status_preserves_com_order_and_unknown_measurements() {
        // oracle: spec IMsTscAxEvents::OnNetworkStatusChanged §Syntax; DISPPARAMS §Members.
        let events = Rc::new(RefCell::new(Vec::new()));
        let sink = sink(&events);
        invoke_event(
            &sink,
            32,
            &mut [VARIANT::from(42i32), VARIANT::from(16000i32), VARIANT::from(3u32)],
        )
        .unwrap();
        invoke_event(
            &sink,
            32,
            &mut [VARIANT::from(-1i32), VARIANT::from(-1i32), VARIANT::from(0u32)],
        )
        .unwrap();
        assert_eq!(
            *events.borrow(),
            [
                Event::NetworkStatusChanged(NetworkStatus {
                    quality: 3,
                    bandwidth_kbps: Some(16000),
                    rtt_ms: Some(42)
                }),
                // oracle: reference mstscax.dll 10.0.26100.8875 CBBar::SetQualityLevel uses zero for unknown quality.
                // oracle: mutant replacing the -1 metric sentinel with a measured zero.
                Event::NetworkStatusChanged(NetworkStatus {
                    quality: 0,
                    bandwidth_kbps: None,
                    rtt_ms: None
                }),
            ]
        );
    }

    #[test]
    fn malformed_network_status_cannot_become_a_good_connection() {
        // oracle: spec IMsTscAxEvents::OnNetworkStatusChanged §Syntax requires three arguments.
        let events = Rc::new(RefCell::new(Vec::new()));
        let sink = sink(&events);
        assert!(invoke_event(&sink, 32, &mut [VARIANT::from(-1i32)]).is_err());
        // oracle: reference mstscax.dll 10.0.26100.8875 CBBar::SetQualityLevel accepts only 0..=4.
        assert!(
            invoke_event(
                &sink,
                32,
                &mut [VARIANT::from(1i32), VARIANT::from(1i32), VARIANT::from(5u32)]
            )
            .is_err()
        );
        // oracle: mutant accepting a negative metric other than the -1 sentinel.
        assert!(
            invoke_event(
                &sink,
                32,
                &mut [VARIANT::from(-2i32), VARIANT::from(1i32), VARIANT::from(1u32)]
            )
            .is_err()
        );
        assert!(events.borrow().is_empty());
    }

    #[test]
    fn connection_bar_pull_down_reaches_the_host_without_arguments() {
        // oracle: reference mstscax.dll 10.0.26100.8875 OnCoreApiConnectionBarPullDown sends parameterless DISPID 30.
        let events = Rc::new(RefCell::new(Vec::new()));
        invoke_event(&sink(&events), 30, &mut []).unwrap();
        assert_eq!(*events.borrow(), [Event::ConnectionBarPullDown]);
    }

    #[test]
    fn confirm_close_is_refused_during_the_call_and_reported_to_the_shell() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let mut allow_close = VARIANT_TRUE;
        let mut arguments = [variant_bool_byref(&mut allow_close)];

        invoke(&sink(&events), &mut arguments).expect("the sink accepts the event");

        assert_eq!(allow_close, VARIANT_FALSE);
        assert_eq!(*events.borrow(), [Event::CloseRequested]);
    }

    #[test]
    fn confirm_close_without_an_answer_slot_is_left_to_the_control() {
        let events = Rc::new(RefCell::new(Vec::new()));

        invoke(&sink(&events), &mut []).expect("the sink accepts the event");

        assert!(events.borrow().is_empty());
    }

    #[test]
    fn network_status_accepts_each_documented_quality_level() {
        // oracle: reference mstscax.dll 10.0.26100.8875 CBBar::SetQualityLevel accepts 0..=4, with zero unknown.
        for (name, quality) in [
            ("unknown", 0u32),
            ("poor", 1),
            ("fair", 2),
            ("good", 3),
            ("excellent", 4),
        ] {
            let events = Rc::new(RefCell::new(Vec::new()));
            invoke_event(
                &sink(&events),
                32,
                &mut [VARIANT::from(23i32), VARIANT::from(1700i32), VARIANT::from(quality)],
            )
            .expect(name);

            assert_eq!(
                *events.borrow(),
                [Event::NetworkStatusChanged(NetworkStatus {
                    quality,
                    bandwidth_kbps: Some(1700),
                    rtt_ms: Some(23),
                })],
                "{name}"
            );
        }
    }

    #[test]
    fn network_status_keeps_zero_and_independently_unknown_metrics() {
        // oracle: spec IMsTscAxEvents::OnNetworkStatusChanged Syntax; DISPPARAMS Members.
        // oracle: mutant conflating measured zero with the -1 sentinel or clearing both metrics for one unknown value.
        for (name, rtt, bandwidth, expected_rtt, expected_bandwidth) in [
            ("both_zero", 0, 0, Some(0), Some(0)),
            ("unknown_rtt_zero_bandwidth", -1, 0, None, Some(0)),
            ("zero_rtt_unknown_bandwidth", 0, -1, Some(0), None),
            ("unknown_rtt_known_bandwidth", -1, 1700, None, Some(1700)),
            ("known_rtt_unknown_bandwidth", 23, -1, Some(23), None),
            (
                "maximum_signed_metrics",
                i32::MAX,
                i32::MAX,
                Some(2_147_483_647),
                Some(2_147_483_647),
            ),
        ] {
            let events = Rc::new(RefCell::new(Vec::new()));
            invoke_event(
                &sink(&events),
                32,
                &mut [VARIANT::from(rtt), VARIANT::from(bandwidth), VARIANT::from(4u32)],
            )
            .expect(name);

            assert_eq!(
                *events.borrow(),
                [Event::NetworkStatusChanged(NetworkStatus {
                    quality: 4,
                    bandwidth_kbps: expected_bandwidth,
                    rtt_ms: expected_rtt,
                })],
                "{name}"
            );
        }
    }

    #[test]
    fn network_status_rejects_missing_and_extra_arguments() {
        // oracle: spec IMsTscAxEvents::OnNetworkStatusChanged Syntax requires exactly three arguments.
        let events = Rc::new(RefCell::new(Vec::new()));
        let sink = sink(&events);
        for (name, mut arguments) in [
            ("none", Vec::new()),
            ("missing_quality", vec![VARIANT::from(23i32), VARIANT::from(1700i32)]),
            (
                "extra",
                vec![
                    VARIANT::from(99i32),
                    VARIANT::from(23i32),
                    VARIANT::from(1700i32),
                    VARIANT::from(4u32),
                ],
            ),
        ] {
            let error = invoke_event(&sink, 32, &mut arguments).expect_err(name);
            assert_eq!(error.code(), DISP_E_BADPARAMCOUNT, "{name}");
            assert_eq!(*events.borrow(), Vec::<Event>::new(), "{name}");
        }
    }

    #[test]
    fn invalid_network_values_do_not_replace_the_last_report() {
        // oracle: reference mstscax.dll 10.0.26100.8875 CBBar::SetQualityLevel rejects quality outside 0..=4.
        // oracle: mutant emitting a replacement report for nonnumeric data or a negative metric other than -1.
        let events = Rc::new(RefCell::new(Vec::new()));
        let sink = sink(&events);
        let known = Event::NetworkStatusChanged(NetworkStatus {
            quality: 3,
            bandwidth_kbps: Some(16000),
            rtt_ms: Some(42),
        });
        invoke_event(
            &sink,
            32,
            &mut [VARIANT::from(42i32), VARIANT::from(16000i32), VARIANT::from(3u32)],
        )
        .expect("initial report");

        for (name, mut arguments) in [
            (
                "negative_bandwidth",
                [VARIANT::from(1i32), VARIANT::from(-2i32), VARIANT::from(1u32)],
            ),
            (
                "minimum_bandwidth",
                [VARIANT::from(1i32), VARIANT::from(i32::MIN), VARIANT::from(1u32)],
            ),
            (
                "negative_rtt",
                [VARIANT::from(-2i32), VARIANT::from(1i32), VARIANT::from(1u32)],
            ),
            (
                "minimum_rtt",
                [VARIANT::from(i32::MIN), VARIANT::from(1i32), VARIANT::from(1u32)],
            ),
            (
                "negative_quality",
                [VARIANT::from(1i32), VARIANT::from(1i32), VARIANT::from(-1i32)],
            ),
            (
                "maximum_unsigned_quality",
                [VARIANT::from(1i32), VARIANT::from(1i32), VARIANT::from(u32::MAX)],
            ),
            (
                "nonnumeric_bandwidth",
                [
                    VARIANT::from(1i32),
                    VARIANT::from(BSTR::from("invalid")),
                    VARIANT::from(1u32),
                ],
            ),
            (
                "nonnumeric_rtt",
                [
                    VARIANT::from(BSTR::from("invalid")),
                    VARIANT::from(1i32),
                    VARIANT::from(1u32),
                ],
            ),
            (
                "nonnumeric_quality",
                [
                    VARIANT::from(1i32),
                    VARIANT::from(1i32),
                    VARIANT::from(BSTR::from("invalid")),
                ],
            ),
        ] {
            assert!(invoke_event(&sink, 32, &mut arguments).is_err(), "{name}");
            assert_eq!(*events.borrow(), [known], "{name}");
        }

        invoke_event(
            &sink,
            32,
            &mut [VARIANT::from(-1i32), VARIANT::from(-1i32), VARIANT::from(0u32)],
        )
        .expect("valid report after rejected data");
        assert_eq!(
            *events.borrow(),
            [
                known,
                Event::NetworkStatusChanged(NetworkStatus {
                    quality: 0,
                    bandwidth_kbps: None,
                    rtt_ms: None,
                }),
            ]
        );
    }

    #[test]
    fn reconnection_events_preserve_attempt_bounds_between_quality_reports() {
        // oracle: spec IMsTscAxEvents::OnAutoReconnecting2 Syntax; DISPPARAMS Members.
        let events = Rc::new(RefCell::new(Vec::new()));
        let sink = sink(&events);
        for (dispid, mut arguments) in [
            (
                32,
                vec![VARIANT::from(9i32), VARIANT::from(4096i32), VARIANT::from(2u32)],
            ),
            (
                34,
                vec![
                    VARIANT::from(7i32),
                    VARIANT::from(2i32),
                    VARIANT::from(true),
                    VARIANT::from(0x904i32),
                ],
            ),
            (33, Vec::new()),
            (
                32,
                vec![VARIANT::from(-1i32), VARIANT::from(-1i32), VARIANT::from(0u32)],
            ),
        ] {
            invoke_event(&sink, dispid, &mut arguments).expect("event accepted");
        }

        assert_eq!(
            *events.borrow(),
            [
                Event::NetworkStatusChanged(NetworkStatus {
                    quality: 2,
                    bandwidth_kbps: Some(4096),
                    rtt_ms: Some(9),
                }),
                Event::Reconnecting { attempt: 2, maximum: 7 },
                Event::Reconnected,
                Event::NetworkStatusChanged(NetworkStatus {
                    quality: 0,
                    bandwidth_kbps: None,
                    rtt_ms: None,
                }),
            ]
        );
    }
}
