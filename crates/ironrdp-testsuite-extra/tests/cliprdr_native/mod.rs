#[cfg(target_os = "linux")]
mod data_control;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod live;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_live;

/// Directory under the system temporary directory, removed on drop.
#[cfg(windows)]
struct TempDir(std::path::PathBuf);

#[cfg(windows)]
impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("ironrdp-cliprdr-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(windows)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// oracle: mutant inverting or miswiring ClipboardSyncPolicy default or direction predicates.
#[test]
fn sync_policy_default_and_direction_predicates() {
    use ironrdp_cliprdr_native::ClipboardSyncPolicy;

    assert_eq!(ClipboardSyncPolicy::default(), ClipboardSyncPolicy::Bidirectional);

    let cases = [
        (ClipboardSyncPolicy::Disabled, false, false),
        (ClipboardSyncPolicy::LocalToRemote, true, false),
        (ClipboardSyncPolicy::RemoteToLocal, false, true),
        (ClipboardSyncPolicy::Bidirectional, true, true),
    ];
    for (policy, local_to_remote, remote_to_local) in cases {
        assert_eq!(policy.allows_local_to_remote(), local_to_remote, "{policy:?}");
        assert_eq!(policy.allows_remote_to_local(), remote_to_local, "{policy:?}");
    }
}
