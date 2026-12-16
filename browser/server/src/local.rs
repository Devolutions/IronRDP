//! Serving a client on the same machine, and keeping a browser profile to one server.
//!
//! A local client connects over a named pipe (Windows) or a Unix socket that only the user running the server can
//! open, so no port is exposed to other users or the network. The session is otherwise the same as over TCP: TLS
//! and NLA run inside the pipe, with the credentials in the artifact directory, which only that user can read.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use ironrdp_server::{ConnectionSource, IncomingConnection, TransportTls};

/// The file holding a profile's lock while a server uses the profile.
pub const LOCK_FILE: &str = "ironrdp-browser.lock";
/// The file naming the artifact directory of the server using a profile, for clients that look for it.
pub const HOST_FILE: &str = "ironrdp-browser.host.json";

/// Exclusive use of a persistent browser profile.
///
/// Chromium allows one process per profile directory. The lock makes a second server fail at once with a clear
/// message instead of inside CEF, and the host file next to it tells clients where the running server's artifact
/// directory (and so its pipe, password and certificate) is.
pub struct ProfileLock {
    // Held for the lock; the operating system releases it if the server dies.
    _file: File,
    host: PathBuf,
}

impl ProfileLock {
    pub fn acquire(profile: &Path, artifacts: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(profile)
            .with_context(|| format!("failed to create browser profile {}", profile.display()))?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(profile.join(LOCK_FILE))
            .with_context(|| format!("failed to open the lock of browser profile {}", profile.display()))?;
        let host = profile.join(HOST_FILE);
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => anyhow::bail!(
                "browser profile {} is in use by another server; {} names its artifact directory",
                profile.display(),
                host.display()
            ),
            Err(TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("failed to lock browser profile {}", profile.display()));
            }
        }
        let record = serde_json::json!({
            "artifacts": artifacts,
            "pid": std::process::id(),
        });
        std::fs::write(&host, record.to_string()).with_context(|| format!("failed to write {}", host.display()))?;
        Ok(Self { _file: file, host })
    }
}

impl Drop for ProfileLock {
    fn drop(&mut self) {
        // A stale host file is harmless, since clients check the lock first.
        let _ = std::fs::remove_file(&self.host);
    }
}

/// The endpoint a local client opens for `name`: `\\.\pipe\<name>` on Windows, the socket path itself elsewhere.
pub fn endpoint(name: &str) -> String {
    if cfg!(windows) && !name.starts_with(r"\\") {
        format!(r"\\.\pipe\{name}")
    } else {
        name.to_owned()
    }
}

#[cfg(windows)]
pub use self::windows::LocalSource;

#[cfg(unix)]
pub use self::unix::LocalSource;

#[cfg(windows)]
mod windows {
    use core::ffi::c_void;
    use core::ptr;

    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    use super::*;

    /// A security descriptor that grants the user running the server, and nobody else, access to the pipe.
    struct CurrentUserOnly(PSECURITY_DESCRIPTOR);

    // SAFETY: The descriptor is immutable once built and only read by CreateNamedPipeW.
    unsafe impl Send for CurrentUserOnly {}
    // SAFETY: As for Send.
    unsafe impl Sync for CurrentUserOnly {}

    impl CurrentUserOnly {
        fn new() -> io::Result<Self> {
            let sid = current_user_sid()?;
            // Protected DACL with one entry: generic all for this user. No inherited entries, no others.
            let sddl: Vec<u16> = format!("D:P(A;;GA;;;{sid})").encode_utf16().chain([0]).collect();
            let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
            // SAFETY: `sddl` is NUL-terminated and `descriptor` receives a LocalAlloc'd pointer freed in Drop.
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(descriptor))
        }

        fn attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).expect("small struct"),
                lpSecurityDescriptor: self.0,
                bInheritHandle: 0,
            }
        }
    }

    impl Drop for CurrentUserOnly {
        fn drop(&mut self) {
            // SAFETY: The pointer came from ConvertStringSecurityDescriptorToSecurityDescriptorW.
            unsafe { LocalFree(self.0 as HLOCAL) };
        }
    }

    /// The string form (S-1-5-...) of the SID of the user running this process.
    fn current_user_sid() -> io::Result<String> {
        let mut token: HANDLE = ptr::null_mut();
        // SAFETY: The pseudo handle of the current process needs no closing; `token` is closed below.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let result = (|| {
            let mut length = 0u32;
            // SAFETY: Asking for the size only, with no buffer.
            unsafe { GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut length) };
            // u64 elements keep the buffer aligned for TOKEN_USER.
            let mut buffer = vec![0u64; usize::try_from(length).expect("u32 fits usize").div_ceil(8)];
            // SAFETY: The buffer holds at least `length` bytes.
            let ok = unsafe {
                GetTokenInformation(
                    token,
                    TokenUser,
                    buffer.as_mut_ptr().cast::<c_void>(),
                    length,
                    &mut length,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: GetTokenInformation filled the aligned buffer with a TOKEN_USER.
            let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
            let mut text: *mut u16 = ptr::null_mut();
            // SAFETY: The SID points into `buffer`, alive here; `text` is LocalAlloc'd and freed below.
            if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `text` is a NUL-terminated wide string.
            let sid = unsafe {
                let length = (0..).take_while(|&i| *text.add(i) != 0).count();
                String::from_utf16_lossy(core::slice::from_raw_parts(text, length))
            };
            // SAFETY: Allocated by ConvertSidToStringSidW.
            unsafe { LocalFree(text as HLOCAL) };
            Ok(sid)
        })();
        // SAFETY: Opened above.
        unsafe { CloseHandle(token) };
        result
    }

    /// Named pipe connections from the user running the server, on this machine only.
    pub struct LocalSource {
        name: String,
        security: CurrentUserOnly,
        next: NamedPipeServer,
    }

    impl LocalSource {
        pub fn bind(name: &str) -> io::Result<Self> {
            let security = CurrentUserOnly::new()?;
            let next = create(name, &security, true)?;
            Ok(Self {
                name: name.to_owned(),
                security,
                next,
            })
        }
    }

    fn create(name: &str, security: &CurrentUserOnly, first: bool) -> io::Result<NamedPipeServer> {
        let mut attributes = security.attributes();
        // SAFETY: `attributes` and the descriptor it points to outlive the call.
        unsafe {
            ServerOptions::new()
                // Fails if another process already serves this name, so a client cannot be handed to it.
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(name, (&raw mut attributes).cast::<c_void>())
        }
    }

    #[async_trait::async_trait]
    impl ConnectionSource for LocalSource {
        type Stream = NamedPipeServer;

        async fn accept(&mut self) -> io::Result<Option<IncomingConnection<NamedPipeServer>>> {
            // Cancel safe: a dropped wait leaves the instance in `self.next`, where a client that connected in
            // the meantime is found by the next wait.
            self.next.connect().await?;
            // If the next instance cannot be made, the connected one stays in `self.next` and is returned by the
            // next call, whose wait completes at once.
            let fresh = create(&self.name, &self.security, false)?;
            let connected = core::mem::replace(&mut self.next, fresh);
            Ok(Some(IncomingConnection::new(connected, TransportTls::Managed, None)))
        }
    }
}

#[cfg(unix)]
mod unix {
    use std::os::unix::fs::PermissionsExt as _;

    use tokio::net::{UnixListener, UnixStream};

    use super::*;

    /// Unix socket connections; the socket file is readable and writable by the user running the server only.
    pub struct LocalSource {
        listener: UnixListener,
    }

    impl LocalSource {
        pub fn bind(path: &str) -> io::Result<Self> {
            let listener = UnixListener::bind(path)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
            Ok(Self { listener })
        }
    }

    #[async_trait::async_trait]
    impl ConnectionSource for LocalSource {
        type Stream = UnixStream;

        async fn accept(&mut self) -> io::Result<Option<IncomingConnection<UnixStream>>> {
            // UnixListener::accept is cancel safe.
            let (stream, _) = self.listener.accept().await?;
            Ok(Some(IncomingConnection::new(stream, TransportTls::Managed, None)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: Chromium allows one process per profile directory; a second server on the same profile must fail with
    // the host file named
    // mutant: no lock, so a second server starts CEF on a profile in use
    #[test]
    fn a_profile_serves_one_server_at_a_time() {
        let profile = tempfile::tempdir().expect("profile");
        let artifacts = tempfile::tempdir().expect("artifacts");
        let first = ProfileLock::acquire(profile.path(), artifacts.path()).expect("first lock");
        let host: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(profile.path().join(HOST_FILE)).expect("host file"))
                .expect("host json");
        assert_eq!(host["artifacts"], serde_json::json!(artifacts.path()));

        let error = ProfileLock::acquire(profile.path(), artifacts.path())
            .err()
            .expect("second lock refused");
        assert!(error.to_string().contains(HOST_FILE));

        drop(first);
        assert!(!profile.path().join(HOST_FILE).exists());
        ProfileLock::acquire(profile.path(), artifacts.path()).expect("lock after release");
    }

    // oracle: a local client opens \\.\pipe\<name> on Windows and the socket path elsewhere
    // mutant: the bare name used as a pipe path
    #[test]
    fn endpoints_name_the_platform_object() {
        if cfg!(windows) {
            assert_eq!(endpoint("rbi-1"), r"\\.\pipe\rbi-1");
            assert_eq!(endpoint(r"\\.\pipe\rbi-1"), r"\\.\pipe\rbi-1");
        } else {
            assert_eq!(endpoint("/run/user/1000/rbi.sock"), "/run/user/1000/rbi.sock");
        }
    }
}
