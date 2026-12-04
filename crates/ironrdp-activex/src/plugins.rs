use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PluginRegistration {
    path: PathBuf,
    class_id: Option<u128>,
}

fn parse_plugin_dlls(value: &str) -> Result<Vec<PluginRegistration>> {
    if value.is_empty() {
        return Ok(Vec::new());
    }

    let mut plugins = Vec::new();
    for entry in value.split(',') {
        if !(plugins.len() < MAX_ACTIVEX_DVC_PLUGINS) || entry.is_empty() {
            return Err(Error::from_hresult(E_INVALIDARG));
        }
        let (path, class_id) = if let Some((path, class)) = entry.rsplit_once(":{") {
            let class = class
                .strip_suffix('}')
                .ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
            let class = GUID::try_from(class).map_err(|_| Error::from_hresult(E_INVALIDARG))?;
            (path, Some(class.to_u128()))
        } else {
            (entry, None)
        };
        let mut paths = validated_dvc_plugin_paths(path)?;
        if paths.len() != 1 {
            return Err(Error::from_hresult(E_INVALIDARG));
        }
        let path = paths.remove(0);
        let registration = PluginRegistration { path, class_id };
        if plugins.contains(&registration) {
            return Err(Error::from_hresult(E_INVALIDARG));
        }
        plugins.push(registration);
    }
    Ok(plugins)
}

fn put_plugin_dlls(settings: &mut CompatibilitySettings, enabled: bool, value: &str) -> Result<()> {
    if !enabled {
        return Err(Error::from_hresult(E_NOTIMPL));
    }
    if settings.connection_settings_sealed {
        return Err(Error::from_hresult(E_UNEXPECTED));
    }
    let plugins = parse_plugin_dlls(value)?;
    settings.plugin_dlls = plugins;
    Ok(())
}

pub(super) unsafe extern "system" fn advanced_put_plugin_dlls(this: *mut c_void, value: Bstr) -> HRESULT {
    let value = match string_from_bstr(value) {
        Ok(value) => value,
        Err(error) => return error.code(),
    };
    let object = unsafe { &*(this.cast::<AdvancedSettingsObject>()) };
    match put_plugin_dlls(&mut object.settings.borrow_mut(), activex_dvc_plugins_enabled(), &value) {
        Ok(()) => S_OK,
        Err(error) => error.code(),
    }
}

pub(super) fn configure_plugins(
    mut builder: ConfigBuilder,
    plugins: &[PluginRegistration],
    redirect_webauthn: bool,
) -> ConfigBuilder {
    for plugin in plugins {
        if redirect_webauthn
            && plugin
                .path
                .file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("webauthn.dll"))
        {
            tracing::warn!(dll = %plugin.path.display(), "Skipping duplicate WebAuthn DVC plugin");
            continue;
        }
        builder = match plugin.class_id {
            Some(class_id) => builder.with_dvc_plugin_class(plugin.path.clone(), class_id),
            None => builder.with_dvc_plugin(plugin.path.clone()),
        };
    }
    builder
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PathBuf {
        // The parser validates file identity, not PE contents.
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join(format!("plugin-registration-{}.dll", std::process::id()))
    }

    #[test]
    fn plugin_dlls_parses_rdm_class_and_export_registrations() {
        // oracle: RDM PluginDlls uses comma-separated DLL paths with optional :{CLSID}.
        let path = fixture();
        std::fs::write(&path, []).expect("create DLL placeholder");
        let canonical = path.canonicalize().expect("canonical DLL path");
        let class_id = 0x5d3e_2b4c_6860_462e_8e9d_0c4d_2b09_4c5f;
        let value = format!(
            "{},{path}:{{5D3E2B4C-6860-462E-8E9D-0C4D2B094C5F}}",
            path.display(),
            path = path.display()
        );
        let parsed = parse_plugin_dlls(&value).expect("parse both activation forms");
        assert_eq!(
            parsed,
            vec![
                PluginRegistration {
                    path: canonical.clone(),
                    class_id: None
                },
                PluginRegistration {
                    path: canonical,
                    class_id: Some(class_id)
                },
            ]
        );
        std::fs::remove_file(path).expect("remove DLL placeholder");
    }

    #[rstest::rstest]
    #[case::relative("legacy.dll")]
    #[case::unc(r"\\server\share\plugin.dll")]
    #[case::invalid_class(r"C:\missing\plugin.dll:{invalid}")]
    #[case::unclosed_class(r"C:\missing\plugin.dll:{5D3E2B4C-6860-462E-8E9D-0C4D2B094C5F")]
    #[case::empty_entries(",")]
    fn plugin_dlls_rejects_untrusted_paths_and_malformed_classes(#[case] value: &str) {
        // oracle: ActiveX README DVC COM plugins requires existing local absolute DLL paths.
        assert_eq!(parse_plugin_dlls(value).expect_err(value).code(), E_INVALIDARG);
    }

    #[test]
    fn plugin_dlls_put_preserves_opt_in_sealing_and_atomic_replacement() {
        // oracle: ActiveX README DVC COM plugins requires opt-in and disconnected configuration.
        let mut settings = CompatibilitySettings::default();
        assert_eq!(put_plugin_dlls(&mut settings, false, "").unwrap_err().code(), E_NOTIMPL);
        settings.connection_settings_sealed = true;
        assert_eq!(
            put_plugin_dlls(&mut settings, true, "").unwrap_err().code(),
            E_UNEXPECTED
        );
        settings.connection_settings_sealed = false;
        let registration = PluginRegistration {
            path: PathBuf::from(r"C:\selected.dll"),
            class_id: None,
        };
        settings.plugin_dlls.push(registration.clone());
        assert_eq!(
            put_plugin_dlls(&mut settings, true, "relative.dll").unwrap_err().code(),
            E_INVALIDARG
        );
        assert_eq!(settings.plugin_dlls, vec![registration]);
        put_plugin_dlls(&mut settings, true, "").expect("clear registrations");
        assert!(settings.plugin_dlls.is_empty());
    }

    #[test]
    fn plugin_dlls_config_dispatch_preserves_activation_and_skips_duplicate_webauthn() {
        // oracle: RDM distinguishes bare DLL and DLL:{CLSID}; native WebAuthn owns its channel.
        let export = PathBuf::from(r"C:\plugins\export.dll");
        let class = PathBuf::from(r"C:\plugins\MsRdpEx.dll");
        let plugins = [
            PluginRegistration {
                path: export.clone(),
                class_id: None,
            },
            PluginRegistration {
                path: class.clone(),
                class_id: Some(42),
            },
            PluginRegistration {
                path: PathBuf::from(r"C:\plugins\webauthn.dll"),
                class_id: None,
            },
        ];
        let builder = ConfigBuilder::new()
            .with_destination(Destination::from_parts("127.0.0.1", 3389))
            .with_username("test")
            .with_password("test")
            .with_client_build(10_000)
            .with_client_dir("C:\\")
            .with_client_name("IronRDP ActiveX")
            .with_platform(MajorPlatformType::WINDOWS);
        let config = configure_plugins(builder, &plugins, true)
            .build()
            .expect("build plugin configuration");
        assert_eq!(config.dvc_plugins(), &[export]);
        assert_eq!(config.dvc_plugin_classes(), &[(class, 42)]);
    }
}
