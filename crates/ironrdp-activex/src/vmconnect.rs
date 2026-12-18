use super::*;
use ironrdp_client::config::VmConnectMode;

#[derive(Clone, Debug)]
pub(super) struct VmConnectSettings {
    pub(super) pcb: String,
    target: Option<(String, VmConnectMode)>,
    negotiate_security_layer: bool,
    pub(super) framebuffer_redirection: bool,
}

impl Default for VmConnectSettings {
    fn default() -> Self {
        Self {
            pcb: String::new(),
            target: None,
            negotiate_security_layer: true,
            framebuffer_redirection: false,
        }
    }
}

impl VmConnectSettings {
    pub(super) fn set_pcb(&mut self, value: &str) -> Result<()> {
        if value.is_empty() {
            self.target = None;
            self.pcb.clear();
            return Ok(());
        }
        let (id, mode) = match value.strip_suffix(";EnhancedMode=1") {
            Some(id) => (id, VmConnectMode::Enhanced),
            None => (value, VmConnectMode::Basic),
        };
        let id = id.strip_prefix('{').and_then(|id| id.strip_suffix('}')).unwrap_or(id);
        // The VM selector is a GUID, not an arbitrary preconnection routing payload.
        GUID::try_from(id).map_err(|_| Error::from_hresult(E_INVALIDARG))?;
        self.target = Some((id.to_owned(), mode));
        self.pcb = value.to_owned();
        Ok(())
    }

    pub(super) fn enabled(&self) -> bool {
        self.target.is_some()
    }

    pub(super) fn set_negotiate_security_layer(&mut self, value: bool) {
        self.negotiate_security_layer = value;
    }

    pub(super) fn negotiate_security_layer(&self) -> bool {
        self.negotiate_security_layer
    }

    pub(super) fn apply(&self, builder: ConfigBuilder, current_user: bool) -> Result<ConfigBuilder> {
        match &self.target {
            Some((id, mode)) => {
                if self.negotiate_security_layer {
                    return Err(Error::new(
                        E_INVALIDARG,
                        "VMConnect requires NegotiateSecurityLayer=false",
                    ));
                }
                Ok(builder
                    .with_vmconnect_mode(id.clone(), *mode)
                    .with_vmconnect_current_user(current_user)
                    .with_vmconnect_framebuffer_redirection(self.framebuffer_redirection))
            }
            None if !self.negotiate_security_layer || self.framebuffer_redirection => Err(Error::new(
                E_NOTIMPL,
                "pre-X.224 security and framebuffer redirection require a VMConnect PCB",
            )),
            None => Ok(builder),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcb_selects_basic_and_enhanced_console_modes() {
        // oracle: reference RDM SetRdpHyperV uses a VM GUID and the optional ;EnhancedMode=1 suffix.
        let mut settings = VmConnectSettings::default();
        let id = "01234567-89ab-cdef-0123-456789abcdef";
        settings.set_pcb(id).unwrap();
        assert!(matches!(settings.target, Some((_, VmConnectMode::Basic))));
        settings.set_pcb(&format!("{id};EnhancedMode=1")).unwrap();
        assert!(matches!(settings.target, Some((_, VmConnectMode::Enhanced))));
        assert!(settings.set_pcb(&format!("{id};EnhancedMode=2")).is_err());
        settings.set_pcb("").unwrap();
        assert!(!settings.enabled());
    }

    #[test]
    fn vmconnect_settings_reach_the_client_configuration() {
        // oracle: reference RDM SetRdpHyperV requests pre-X.224 security, the console mode, and port 2179.
        let mut settings = VmConnectSettings::default();
        let id = "01234567-89ab-cdef-0123-456789abcdef";
        settings.set_pcb(&format!("{id};EnhancedMode=1")).unwrap();
        settings.set_negotiate_security_layer(false);
        let builder = ConfigBuilder::new()
            .with_destination(Destination::new("localhost").unwrap())
            .with_client_build(1)
            .with_client_name("client")
            .with_client_dir("C:\\")
            .with_platform(MajorPlatformType::WINDOWS);
        let config = settings.apply(builder, true).unwrap().build().unwrap();
        assert_eq!(config.vm_id(), Some(id));
        assert_eq!(config.vmconnect_mode(), Some(VmConnectMode::Enhanced));
        assert_eq!(config.destination().port(), 2179);
        assert!(config.vmconnect_current_user());
        assert!(!config.vmconnect_framebuffer_redirection());
    }

    #[test]
    fn ordinary_rdp_cannot_disable_security_layer_negotiation() {
        // oracle: reference ordinary RDP uses X.224 security negotiation, unlike the Hyper-V console.
        let mut settings = VmConnectSettings::default();
        settings.set_negotiate_security_layer(false);
        assert_eq!(
            settings.apply(ConfigBuilder::new(), false).err().unwrap().code(),
            E_NOTIMPL
        );
    }
}
