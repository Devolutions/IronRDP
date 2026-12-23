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
    for entry in value.split(',').map(str::trim) {
        if MAX_ACTIVEX_DVC_PLUGINS <= plugins.len() || entry.is_empty() {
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
        let path = resolve_plugin_dll_path(path)?;
        let registration = PluginRegistration { path, class_id };
        if plugins.contains(&registration) {
            return Err(Error::from_hresult(E_INVALIDARG));
        }
        plugins.push(registration);
    }
    Ok(plugins)
}

fn resolve_plugin_dll_path(path: &str) -> Result<PathBuf> {
    if !path.contains(['\\', '/', ':']) {
        if let Some(resolved) = search_bare_dll_path(path) {
            let mut paths = validated_dvc_plugin_paths(&resolved.to_string_lossy())?;
            if paths.len() == 1 {
                return Ok(paths.remove(0));
            }
        }
        return Err(Error::from_hresult(E_INVALIDARG));
    }

    let mut paths = validated_dvc_plugin_paths(path)?;
    if paths.len() != 1 {
        return Err(Error::from_hresult(E_INVALIDARG));
    }
    Ok(paths.remove(0))
}

fn search_bare_dll_path(name: &str) -> Option<PathBuf> {
    use windows::Win32::Storage::FileSystem::SearchPathW;

    if name.is_empty()
        || name.contains("..")
        || !Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
    {
        return None;
    }
    let wide_name = name.encode_utf16().chain(core::iter::once(0)).collect::<Vec<_>>();
    let mut buffer = vec![0u16; 260];
    loop {
        // SAFETY: `wide_name` is NUL-terminated and `buffer` is valid writable storage for its length.
        let len = unsafe {
            SearchPathW(
                PCWSTR::null(),
                PCWSTR(wide_name.as_ptr()),
                PCWSTR::null(),
                Some(&mut buffer),
                None,
            )
        } as usize;
        if len == 0 {
            return None;
        }
        if len < buffer.len() {
            return String::from_utf16(&buffer[..len]).ok().map(PathBuf::from);
        }
        buffer.resize(len + 1, 0);
    }
}

fn put_plugin_dlls(settings: &mut CompatibilitySettings, value: &str) -> Result<()> {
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
    match put_plugin_dlls(&mut object.settings.borrow_mut(), &value) {
        Ok(()) => S_OK,
        Err(error) => error.code(),
    }
}

const DEFAULT_ADDINS_SUBKEY: &str = r"Software\Microsoft\Terminal Server Client\Default\AddIns";

struct RegKeyGuard(windows::Win32::System::Registry::HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an open HKEY acquired from `RegOpenKeyExW`.
        unsafe {
            let _ = windows::Win32::System::Registry::RegCloseKey(self.0);
        }
    }
}

fn read_reg_string(
    root: windows::Win32::System::Registry::HKEY,
    subkey: &HSTRING,
    value_name: PCWSTR,
) -> Option<String> {
    use windows::Win32::System::Registry::{RRF_RT_REG_SZ, RegGetValueW};

    let mut size = 0u32;
    let status = unsafe { RegGetValueW(root, subkey, value_name, RRF_RT_REG_SZ, None, None, Some(&mut size)) };
    if status.is_err() || size == 0 {
        return None;
    }
    let mut buffer = vec![0u16; usize::try_from(size).ok()?.div_ceil(2)];
    let status = unsafe {
        RegGetValueW(
            root,
            subkey,
            value_name,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status.is_err() {
        return None;
    }
    let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(buffer.len());
    let text = String::from_utf16(&buffer[..length]).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn resolve_clsid_inproc_server(class_id: &GUID) -> Option<PathBuf> {
    use windows::Win32::System::Registry::HKEY_CLASSES_ROOT;

    let subkey = HSTRING::from(format!(r"CLSID\{{{class_id:?}}}\InprocServer32"));
    let server = read_reg_string(HKEY_CLASSES_ROOT, &subkey, PCWSTR::null())?;
    resolve_plugin_dll_path(&server).ok()
}

fn resolve_registry_addin_entry(raw_name: &str) -> Option<PluginRegistration> {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(inner) = trimmed.strip_prefix('{').and_then(|rest| rest.strip_suffix('}'))
        && let Ok(guid) = GUID::try_from(inner)
    {
        let path = resolve_clsid_inproc_server(&guid)?;
        return Some(PluginRegistration {
            path,
            class_id: Some(guid.to_u128()),
        });
    }
    let path = resolve_plugin_dll_path(trimmed).ok()?;
    Some(PluginRegistration { path, class_id: None })
}

/// Discovers DVC plugins registered under `HKCU` and `HKLM\Software\Microsoft\Terminal Server Client\Default\AddIns`.
pub(super) fn discover_default_addins() -> Vec<PluginRegistration> {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_ENUMERATE_SUB_KEYS, KEY_QUERY_VALUE, RegEnumKeyExW,
        RegOpenKeyExW,
    };

    let mut discovered = Vec::new();
    let root_subkey = HSTRING::from(DEFAULT_ADDINS_SUBKEY);
    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let mut handle = HKEY::default();
        let opened = unsafe {
            RegOpenKeyExW(
                hive,
                &root_subkey,
                Some(0),
                KEY_ENUMERATE_SUB_KEYS | KEY_QUERY_VALUE,
                &mut handle,
            )
        };
        if opened.is_err() {
            continue;
        }
        let _guard = RegKeyGuard(handle);
        let mut index = 0u32;
        loop {
            let mut name_buf = [0u16; 260];
            let mut name_len = name_buf.len() as u32;
            let status = unsafe {
                RegEnumKeyExW(
                    handle,
                    index,
                    Some(windows_core::PWSTR(name_buf.as_mut_ptr())),
                    &mut name_len,
                    None,
                    None,
                    None,
                    None,
                )
            };
            if status.is_err() {
                break;
            }
            index += 1;
            let Ok(child_name) = String::from_utf16(&name_buf[..(name_len as usize)]) else {
                continue;
            };
            let child_subkey = HSTRING::from(format!(r"{DEFAULT_ADDINS_SUBKEY}\{child_name}"));
            let Some(raw_name) = read_reg_string(hive, &child_subkey, w!("Name")) else {
                continue;
            };
            match resolve_registry_addin_entry(&raw_name) {
                Some(registration) => {
                    if !discovered.contains(&registration) && discovered.len() < MAX_ACTIVEX_DVC_PLUGINS {
                        discovered.push(registration);
                    }
                }
                None => {
                    tracing::warn!(addin = %child_name, name = %raw_name, "Skipping unresolvable Default\\AddIns entry");
                }
            }
        }
    }
    discovered
}

pub(super) fn configure_plugins(
    mut builder: ConfigBuilder,
    plugins: &[PluginRegistration],
    registry_plugins: &[PluginRegistration],
    session_id: Option<u128>,
    wts_plugin: Option<*mut c_void>,
    redirect_webauthn: bool,
) -> ConfigBuilder {
    if let Some(plugin_object) = wts_plugin {
        // SAFETY: `plugin_object` is a live COM `IUnknown` owned by the control's `Capture`.
        builder = unsafe { builder.with_dvc_plugin_object(plugin_object) };
    }
    let mut registered = Vec::new();
    for plugin in plugins.iter().chain(registry_plugins.iter()) {
        if wts_plugin.is_some() && session_id.is_some() && plugin.class_id == session_id {
            // RDM registers in-process DVC plugins with SetWTSPluginObject and also passes
            // `{MsRdpExDllPath}:{sessionId}` in PluginDlls. Because IronRDP handles the in-process
            // plugin object directly, skip calling MsRdpEx.dll's class factory for that session ID.
            continue;
        }
        if redirect_webauthn
            && plugin
                .path
                .file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("webauthn.dll"))
        {
            tracing::warn!(dll = %plugin.path.display(), "Skipping duplicate WebAuthn DVC plugin");
            continue;
        }
        if registered.contains(plugin) {
            continue;
        }
        registered.push(plugin.clone());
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
    #[case::relative(r"sub\legacy.dll")]
    #[case::missing_bare("ironrdp_nonexistent_plugin_test.dll")]
    #[case::unc(r"\\server\share\plugin.dll")]
    #[case::invalid_class(r"C:\missing\plugin.dll:{invalid}")]
    #[case::unclosed_class(r"C:\missing\plugin.dll:{5D3E2B4C-6860-462E-8E9D-0C4D2B094C5F")]
    #[case::empty_entries(",")]
    fn plugin_dlls_rejects_untrusted_paths_and_malformed_classes(#[case] value: &str) {
        // oracle: ActiveX README DVC COM plugins requires existing local absolute DLL paths.
        assert_eq!(parse_plugin_dlls(value).expect_err(value).code(), E_INVALIDARG);
    }

    #[test]
    fn plugin_dlls_put_preserves_sealing_and_atomic_replacement() {
        // oracle: reference mstscax.dll CMstscAdvSettings::put_PluginDlls accepts plugins by default while disconnected.
        let mut settings = CompatibilitySettings {
            connection_settings_sealed: true,
            ..Default::default()
        };
        assert_eq!(put_plugin_dlls(&mut settings, "").unwrap_err().code(), E_UNEXPECTED);
        settings.connection_settings_sealed = false;
        let registration = PluginRegistration {
            path: PathBuf::from(r"C:\selected.dll"),
            class_id: None,
        };
        settings.plugin_dlls.push(registration.clone());
        assert_eq!(
            put_plugin_dlls(&mut settings, r"sub\relative.dll").unwrap_err().code(),
            E_INVALIDARG
        );
        assert_eq!(settings.plugin_dlls, vec![registration]);
        put_plugin_dlls(&mut settings, "").expect("clear registrations");
        assert!(settings.plugin_dlls.is_empty());
    }

    #[test]
    fn plugin_dlls_resolves_bare_system_dll_name() {
        // oracle: reference mstscax.dll put_PluginDlls and RDM pass bare system DLL names such as WebAuthn.dll.
        let parsed = parse_plugin_dlls("kernel32.dll").expect("resolve system DLL by bare name");
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].path.is_absolute());
        assert!(
            parsed[0]
                .path
                .file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("kernel32.dll"))
        );
        assert_eq!(parsed[0].class_id, None);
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
        let config = configure_plugins(builder, &plugins, &[], None, None, true)
            .build()
            .expect("build plugin configuration");
        assert_eq!(config.dvc_plugins(), &[export]);
        assert_eq!(config.dvc_plugin_classes(), &[(class, 42)]);
        assert_eq!(config.dvc_plugin_object_count(), 0);
    }

    #[test]
    fn plugin_dlls_routes_session_class_to_in_process_wts_plugin() {
        // oracle: RDM pairs SetWTSPluginObject with PluginDlls = "{MsRdpExDllPath}:{sessionId}".
        let session_id = 0x5d3e_2b4c_6860_462e_8e9d_0c4d_2b09_4c5f;
        let control: IUnknown = Control::new().into();
        let plugins = [PluginRegistration {
            path: PathBuf::from(r"C:\plugins\MsRdpEx.dll"),
            class_id: Some(session_id),
        }];
        let registry = [
            PluginRegistration {
                path: PathBuf::from(r"C:\plugins\addin.dll"),
                class_id: None,
            },
            PluginRegistration {
                path: PathBuf::from(r"C:\plugins\addin.dll"),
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
        let config = configure_plugins(
            builder,
            &plugins,
            &registry,
            Some(session_id),
            Some(control.as_raw()),
            true,
        )
        .build()
        .expect("build plugin configuration with in-process WTS plugin");
        assert!(config.dvc_plugin_classes().is_empty());
        assert_eq!(config.dvc_plugins(), &[PathBuf::from(r"C:\plugins\addin.dll")]);
        assert_eq!(config.dvc_plugin_object_count(), 1);
    }
}
