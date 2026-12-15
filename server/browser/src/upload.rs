//! Uploads to web pages of files from the drives an RDP client redirects.
//!
//! The server opens client files to read them, sharing read and write access with the client's programs, and stages a
//! copy in the browser profile that the page's file chooser then gets. It only writes a client file the user saves
//! through the file panel, at the place and under the name chosen there.

#[cfg(feature = "runtime")]
pub mod runtime;

/// How much the uploads of a connection may copy from the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub file_bytes: u64,
    pub session_bytes: u64,
    /// The most files one upload takes.
    pub files: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            file_bytes: 1024 * 1024 * 1024,
            session_bytes: 4 * 1024 * 1024 * 1024,
            files: 100,
        }
    }
}

impl Limits {
    pub fn validate(self) -> anyhow::Result<Self> {
        anyhow::ensure!(0 < self.file_bytes, "upload file limit must be positive");
        anyhow::ensure!(
            self.file_bytes <= self.session_bytes,
            "upload session limit must not be smaller than the file limit"
        );
        anyhow::ensure!(
            (1..=1000).contains(&self.files),
            "upload file count limit must be 1..=1000"
        );
        Ok(self)
    }
}

/// Whether a folder listing may show an entry the client named `name`: one name, not a path or a link to the folder
/// itself or its parent.
pub fn listed_name(name: &str) -> bool {
    !name.is_empty()
        && name.encode_utf16().count() <= 255
        && !matches!(name, "." | "..")
        && !name.chars().any(|ch| ch.is_control() || matches!(ch, '/' | '\\'))
}

/// The client path of `path`'s components from a drive's root, as RDPDR requests name it.
pub fn wire_path(path: &[String]) -> String {
    path.iter().map(|component| format!("\\{component}")).collect()
}

/// The pattern that lists everything in the folder at `path`.
pub fn query_pattern(path: &[String]) -> String {
    format!("{}\\*", wire_path(path))
}

/// A name to stage the client file `name` under, which this host's file system can hold and which the page then
/// sees: characters Windows reserves become `_`, trailing dots and spaces go, and reserved device names get a `_`
/// in front.
pub fn staging_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let cleaned = cleaned.trim_end_matches(['.', ' ']);
    if cleaned.is_empty() {
        return "upload".to_owned();
    }
    if reserved_name(cleaned) {
        format!("_{cleaned}")
    } else {
        cleaned.to_owned()
    }
}

/// Whether Windows keeps `name` for a device, such as `CON` or `com1.txt`.
pub fn reserved_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listings_take_single_names_only() {
        assert!(listed_name("report.pdf"));
        assert!(listed_name(".profile"));
        for name in ["", ".", "..", "a\\b", "a/b", "bell\u{7}"] {
            assert!(!listed_name(name), "{name:?}");
        }
        assert!(!listed_name(&"x".repeat(256)));
    }

    #[test]
    fn paths_join_from_the_drive_root() {
        assert_eq!(wire_path(&[]), "");
        assert_eq!(query_pattern(&[]), "\\*");
        let path = ["Users".to_owned(), "me".to_owned()];
        assert_eq!(wire_path(&path), "\\Users\\me");
        assert_eq!(query_pattern(&path), "\\Users\\me\\*");
    }

    #[test]
    fn staging_names_keep_what_windows_allows() {
        assert_eq!(staging_name("photo 1.png"), "photo 1.png");
        assert_eq!(staging_name(".gitignore"), ".gitignore");
        assert_eq!(staging_name("a:b?.txt"), "a_b_.txt");
        assert_eq!(staging_name("notes. "), "notes");
        assert_eq!(staging_name("con.txt"), "_con.txt");
        assert_eq!(staging_name("COM1"), "_COM1");
        assert_eq!(staging_name("..."), "upload");
        assert_eq!(staging_name("console.log"), "console.log");
    }

    #[test]
    fn limits_need_room_for_one_file() {
        assert!(Limits::default().validate().is_ok());
        let small = Limits {
            session_bytes: 1,
            ..Limits::default()
        };
        assert!(small.validate().is_err());
    }
}
