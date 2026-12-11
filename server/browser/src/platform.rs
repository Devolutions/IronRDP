#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Linux,
    Windows,
}

impl Platform {
    pub const fn current() -> Self {
        #[cfg(target_os = "macos")]
        return Self::MacOs;
        #[cfg(target_os = "linux")]
        return Self::Linux;
        #[cfg(windows)]
        return Self::Windows;
    }

    pub const fn is_alt_system_key(self, alt_active: bool) -> bool {
        matches!(self, Self::Windows) && alt_active
    }
}
