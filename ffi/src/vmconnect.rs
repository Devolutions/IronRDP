#![allow(clippy::needless_lifetimes)] // Diplomat requires lifetimes

#[diplomat::bridge]
pub mod ffi {
    #[cfg(windows)]
    use core::fmt::Write as _;

    use diplomat_runtime::DiplomatWrite;

    use crate::connector::ffi::PduHint;
    use crate::error::ffi::IronRdpError;
    use crate::utils::ffi::VecU8;

    /// Helper utilities for Hyper-V VMConnect sessions.
    #[diplomat::opaque]
    pub struct VmConnectHelpers;

    impl VmConnectHelpers {
        /// Encodes a Hyper-V Preconnection Blob (PCB V2) for `vm_id` in Enhanced or Basic Session mode.
        pub fn encode_preconnection_blob(vm_id: &str, enhanced_mode: bool) -> Result<Box<VecU8>, Box<IronRdpError>> {
            let mode = if enhanced_mode {
                ironrdp_vmconnect::Mode::Enhanced
            } else {
                ironrdp_vmconnect::Mode::Basic
            };
            let bytes = ironrdp_vmconnect::encode_preconnection_blob(vm_id, mode)?;
            Ok(Box::new(VecU8(bytes)))
        }

        /// Reads the local Windows Terminal Server `InstanceID` for same-machine Hyper-V FBR.
        pub fn local_instance_id(write: &mut DiplomatWrite) -> Result<(), Box<IronRdpError>> {
            #[cfg(windows)]
            {
                let id = ironrdp_vmconnect::local_instance_id()?;
                write.write_str(&id)?;
                Ok(())
            }
            #[cfg(not(windows))]
            {
                let _ = write;
                Err(crate::error::WrongOSError::expected_platform("windows").into())
            }
        }
    }

    /// Native Windows current-user CredSSP sequence for Hyper-V VMConnect host authentication.
    #[diplomat::opaque_mut]
    pub struct VmConnectNativeCredssp {
        #[cfg(windows)]
        inner: Option<ironrdp_vmconnect::NativeCredsspSequence>,
        #[cfg(not(windows))]
        _marker: (),
    }

    impl VmConnectNativeCredssp {
        /// Creates a native Windows SSPI CredSSP sequence authenticating the current logon token
        /// against `Microsoft Virtual Console Service/{server_name}`.
        pub fn new(server_name: &str, server_public_key: &[u8]) -> Result<Box<Self>, Box<IronRdpError>> {
            #[cfg(windows)]
            {
                let seq = ironrdp_vmconnect::NativeCredsspSequence::new(
                    ironrdp::connector::ServerName::new(server_name),
                    server_public_key,
                )?;
                Ok(Box::new(Self { inner: Some(seq) }))
            }
            #[cfg(not(windows))]
            {
                let _ = (server_name, server_public_key);
                Err(crate::error::WrongOSError::expected_platform("windows").into())
            }
        }

        /// Releases the underlying Windows SSPI handles promptly.
        pub fn close(&mut self) {
            #[cfg(windows)]
            {
                self.inner = None;
            }
        }

        /// Advances the CredSSP sequence. Pass an empty slice for the initial client `TSRequest`,
        /// or the DER-encoded server `TSRequest` bytes on subsequent steps.
        pub fn step(&mut self, incoming: &[u8]) -> Result<Box<VecU8>, Box<IronRdpError>> {
            #[cfg(windows)]
            {
                let seq = self
                    .inner
                    .as_mut()
                    .ok_or_else(|| crate::error::ValueConsumedError::for_item("vmconnect_native_credssp"))?;
                let input = if incoming.is_empty() { None } else { Some(incoming) };
                let out = seq.step(input)?;
                Ok(Box::new(VecU8(out)))
            }
            #[cfg(not(windows))]
            {
                let _ = incoming;
                Err(crate::error::WrongOSError::expected_platform("windows").into())
            }
        }

        /// Returns whether the final `TSRequest` has been produced.
        pub fn is_finished(&self) -> bool {
            #[cfg(windows)]
            {
                self.inner
                    .as_ref()
                    .is_some_and(ironrdp_vmconnect::NativeCredsspSequence::is_finished)
            }
            #[cfg(not(windows))]
            {
                true
            }
        }

        /// Returns whether Kerberos was negotiated.
        pub fn kerberos_authenticated(&self) -> bool {
            #[cfg(windows)]
            {
                self.inner
                    .as_ref()
                    .is_some_and(ironrdp_vmconnect::NativeCredsspSequence::kerberos_authenticated)
            }
            #[cfg(not(windows))]
            {
                false
            }
        }

        /// Returns the framing hint for the next server `TSRequest`, or `None` once finished.
        pub fn next_pdu_hint<'a>(&'a self) -> Option<Box<PduHint<'a>>> {
            #[cfg(windows)]
            {
                let seq = self.inner.as_ref()?;
                if seq.is_finished() {
                    return None;
                }
                Some(Box::new(PduHint(ironrdp_vmconnect::NativeCredsspSequence::pdu_hint())))
            }
            #[cfg(not(windows))]
            {
                None
            }
        }
    }
}
