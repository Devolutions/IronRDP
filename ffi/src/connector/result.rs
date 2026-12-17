#[diplomat::bridge]
pub mod ffi {
    use diplomat_runtime::DiplomatWrite;
    use ironrdp::pdu::rdp::server_redirection::{CbU32StringNullIncluded, redirection_text};

    use crate::connector::config::ffi::DesktopSize;
    use crate::error::ValueConsumedError;
    use crate::error::ffi::IronRdpError;
    use crate::utils::ffi::{OptionalUsize, VecU8};

    #[diplomat::opaque]
    pub struct Written(pub ironrdp::connector::Written);

    pub enum WrittenType {
        Size,
        Nothing,
    }

    impl Written {
        #[diplomat::attr(auto, getter = "written_type")]
        pub fn get_written_type(&self) -> WrittenType {
            match &self.0 {
                ironrdp::connector::Written::Size(_) => WrittenType::Size,
                ironrdp::connector::Written::Nothing => WrittenType::Nothing,
            }
        }

        #[diplomat::attr(auto, getter = "size")]
        pub fn get_size(&self) -> Box<OptionalUsize> {
            match &self.0 {
                ironrdp::connector::Written::Size(size) => Box::new(OptionalUsize(Some(size.get()))),
                ironrdp::connector::Written::Nothing => Box::new(OptionalUsize(None)),
            }
        }
    }

    #[diplomat::attr(dotnet, manually_disposable)]
    #[diplomat::opaque_mut]
    pub struct ConnectionResult(
        pub(crate) Option<ironrdp::connector::ConnectionResult>,
        pub(crate) Option<std::sync::Arc<crate::audio::AudioShared>>,
    );

    impl ConnectionResult {
        #[diplomat::attr(auto, getter = "io_channel_id")]
        pub fn get_io_channel_id(&self) -> Result<u16, Box<IronRdpError>> {
            Ok(self
                .0
                .as_ref()
                .ok_or_else(|| ValueConsumedError::for_item("ConnectionResult"))?
                .io_channel_id)
        }

        #[diplomat::attr(auto, getter = "user_channel_id")]
        pub fn get_user_channel_id(&self) -> Result<u16, Box<IronRdpError>> {
            Ok(self
                .0
                .as_ref()
                .ok_or_else(|| ValueConsumedError::for_item("ConnectionResult"))?
                .user_channel_id)
        }

        #[diplomat::attr(auto, getter = "share_id")]
        pub fn get_share_id(&self) -> Result<u32, Box<IronRdpError>> {
            Ok(self
                .0
                .as_ref()
                .ok_or_else(|| ValueConsumedError::for_item("ConnectionResult"))?
                .share_id)
        }

        #[diplomat::attr(auto, getter = "desktop_size")]
        pub fn get_desktop_size(&self) -> Result<Box<DesktopSize>, Box<IronRdpError>> {
            Ok(Box::new(DesktopSize(
                self.0
                    .as_ref()
                    .ok_or_else(|| ValueConsumedError::for_item("ConnectionResult"))?
                    .desktop_size,
            )))
        }

        #[diplomat::attr(auto, getter = "enable_server_pointer")]
        pub fn get_enable_server_pointer(&self) -> Result<bool, Box<IronRdpError>> {
            Ok(self
                .0
                .as_ref()
                .ok_or_else(|| ValueConsumedError::for_item("ConnectionResult"))?
                .enable_server_pointer)
        }

        #[diplomat::attr(auto, getter = "pointer_software_rendering")]
        pub fn get_pointer_software_rendering(&self) -> Result<bool, Box<IronRdpError>> {
            Ok(self
                .0
                .as_ref()
                .ok_or_else(|| ValueConsumedError::for_item("ConnectionResult"))?
                .pointer_software_rendering)
        }
    }

    /// A Server Redirection PDU (MS-RDPBCGR 2.2.13.1): the server asked the client to reconnect elsewhere.
    ///
    /// Reconnect to the target, sending `load_balance_info` as the X.224 routing token, `session_id` as the
    /// redirected session ID of the GCC Client Cluster Data, and `password` as the Client Info password.
    #[diplomat::opaque]
    pub struct ServerRedirection(pub ironrdp::pdu::rdp::server_redirection::ServerRedirectionPdu);

    impl ServerRedirection {
        #[diplomat::attr(auto, getter = "session_id")]
        pub fn get_session_id(&self) -> u32 {
            self.0.session_id
        }

        /// The `RedirFlags` field.
        #[diplomat::attr(auto, getter = "flags")]
        pub fn get_flags(&self) -> u32 {
            self.0.wire_flags().bits()
        }

        /// Writes the target FQDN, or nothing when the PDU has none.
        /// Returns an error for invalid UTF-16 before the first null.
        pub fn get_target_fqdn(&self, writeable: &mut DiplomatWrite) -> Result<(), Box<IronRdpError>> {
            write_optional(writeable, self.0.target_fqdn.as_ref())
        }

        /// Writes the target NetBIOS name, or nothing when the PDU has none.
        /// Returns an error for invalid UTF-16 before the first null.
        pub fn get_target_netbios_name(&self, writeable: &mut DiplomatWrite) -> Result<(), Box<IronRdpError>> {
            write_optional(writeable, self.0.target_netbios_name.as_ref())
        }

        /// Writes the target IP address, or nothing when the PDU has none.
        /// Returns an error for invalid UTF-16 before the first null.
        pub fn get_target_net_address(&self, writeable: &mut DiplomatWrite) -> Result<(), Box<IronRdpError>> {
            write_optional(writeable, self.0.target_net_address.as_ref())
        }

        #[diplomat::attr(auto, getter = "target_net_addresses_count")]
        pub fn get_target_net_addresses_count(&self) -> usize {
            self.0.target_net_addresses.as_ref().map_or(0, Vec::len)
        }

        /// Writes the IP address at `index` of the `TargetNetAddresses` field.
        /// Returns an error for invalid UTF-16 before the first null.
        pub fn get_target_net_addresses_at(
            &self,
            index: usize,
            writeable: &mut DiplomatWrite,
        ) -> Result<(), Box<IronRdpError>> {
            let address = self
                .0
                .target_net_addresses
                .as_ref()
                .and_then(|addresses| addresses.get(index))
                .ok_or("target net address index out of range")?;
            write_optional(writeable, Some(address))
        }

        /// Writes the user name, or nothing when the PDU has none.
        /// Returns an error for invalid UTF-16 before the first null.
        pub fn get_username(&self, writeable: &mut DiplomatWrite) -> Result<(), Box<IronRdpError>> {
            write_optional(writeable, self.0.username.as_ref())
        }

        /// Writes the domain, or nothing when the PDU has none.
        /// Returns an error for invalid UTF-16 before the first null.
        pub fn get_domain(&self, writeable: &mut DiplomatWrite) -> Result<(), Box<IronRdpError>> {
            write_optional(writeable, self.0.domain.as_ref())
        }

        /// A copy of the load-balancing information, empty when the PDU has none.
        #[diplomat::attr(auto, getter = "load_balance_info")]
        pub fn get_load_balance_info(&self) -> Box<VecU8> {
            VecU8::from_bytes(self.0.load_balance_info.as_deref().unwrap_or_default())
        }

        /// A copy of the password or password cookie, empty when the PDU has none.
        #[diplomat::attr(auto, getter = "password")]
        pub fn get_password(&self) -> Box<VecU8> {
            VecU8::from_bytes(self.0.password.as_deref().unwrap_or_default())
        }

        /// A copy of the DER-encoded certificate of the target, empty when the PDU has none.
        #[diplomat::attr(auto, getter = "target_certificate")]
        pub fn get_target_certificate(&self) -> Box<VecU8> {
            VecU8::from_bytes(
                self.0
                    .target_certificate
                    .as_ref()
                    .and_then(|container| container.certificate_der())
                    .unwrap_or_default(),
            )
        }
    }

    fn write_optional(
        writeable: &mut DiplomatWrite,
        value: Option<&CbU32StringNullIncluded>,
    ) -> Result<(), Box<IronRdpError>> {
        use core::fmt::Write as _;

        if let Some(value) = value {
            let text = redirection_text(value).map_err(|_| "invalid UTF-16 in redirection")?;
            writeable.write_str(&text).map_err(|_| "failed to write string")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use diplomat_runtime::rust_interop::RustWriteVec;
    use ironrdp::pdu::rdp::server_redirection::{CbU32StringNullIncluded, ServerRedirectionPdu};

    use super::ffi::ServerRedirection;

    fn read_username(units: Option<Vec<u16>>) -> (bool, Vec<u8>) {
        let redirect = ServerRedirection(ServerRedirectionPdu {
            username: units.map(CbU32StringNullIncluded::from_wire_units),
            ..ServerRedirectionPdu::default()
        });
        let mut output = RustWriteVec::with_capacity(8);
        // SAFETY: The getter only writes to this buffer and never swaps the DiplomatWrite.
        let result = redirect.get_username(unsafe { output.borrow_mut() });
        (result.is_ok(), output.borrow().as_bytes().to_vec())
    }

    // oracle: mutant rejecting an absent username or writing a placeholder
    #[test]
    fn absent_username_writes_nothing() {
        assert_eq!(read_username(None), (true, Vec::new()));
    }

    // oracle: mutant replacing an unpaired surrogate or writing output on failure
    #[test]
    fn invalid_username_fails_without_output() {
        assert_eq!(read_username(Some(vec![0xd800])), (false, Vec::new()));
    }

    // oracle: spec MS-RDPBCGR §2.2.13.1
    // oracle: mutant validating padding after the first null
    #[test]
    fn username_getter_returns_the_visible_prefix() {
        assert_eq!(read_username(Some(vec![0x41, 0, 0xd800])), (true, b"A".to_vec()));
    }
}
