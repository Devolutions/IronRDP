#[cfg(not(windows))]
use ironrdp_dvc_com_plugin as _;

#[cfg(windows)]
mod windows_tests {
    use std::path::PathBuf;

    use ironrdp_core as _;
    use ironrdp_dvc as _;
    use ironrdp_dvc_com_plugin::load_dvc_plugin_listeners_with_class;
    use ironrdp_pdu as _;
    use ironrdp_svc as _;
    use tracing as _;
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows_core as _;

    fn system_library() -> PathBuf {
        let mut buffer = vec![0u16; 32768];
        // SAFETY: The buffer is writable for its entire declared length.
        let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) };
        let length = usize::try_from(length).expect("system directory length fits usize");
        assert!(0 < length && length < buffer.len());
        PathBuf::from(String::from_utf16(&buffer[..length]).expect("system directory UTF-16")).join("kernel32.dll")
    }

    #[test]
    fn explicit_clsid_requires_the_selected_dlls_class_factory() {
        // oracle: PluginDlls DLL:{CLSID} calls that DLL's DllGetClassObject, not COM registration.
        let error = load_dvc_plugin_listeners_with_class(&system_library(), Some(0), || Box::new(|_, _| Ok(())))
            .err()
            .expect("kernel32 is not a DVC COM server");
        assert!(format!("{error:?}").contains("DllGetClassObject export not found"));
    }

    #[test]
    fn bare_dll_requires_dvc_export_and_does_not_accept_static_addins() {
        // oracle: The DVC DLL host requires VirtualChannelGetInstance, never VirtualChannelEntry.
        let error = load_dvc_plugin_listeners_with_class(&system_library(), None, || Box::new(|_, _| Ok(())))
            .err()
            .expect("kernel32 is not a DVC export plugin");
        assert!(format!("{error:?}").contains("VirtualChannelGetInstance export not found"));
    }
}
