//! File image transfers: the local file the data source writes, served to the server in chunks.
//!
//! The rules follow the proxy of the Windows client ([`PROTOCOL.md`]): `MSG_SET` on `DAT_SETUPFILEXFER` picks a fresh
//! local file, the first `DAT_IMAGEFILEXFER` request runs the transfer, and each request then reads one chunk of the file,
//! which is deleted after the chunk that reaches its end.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdptwain/PROTOCOL.md#image-file-transfer

use core::sync::atomic::{AtomicU32, Ordering};
use std::fs;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use ironrdp_rdptwain::twain::{Operation, ResponseBody, TWRC_FAILURE, TWRC_XFERDONE, TwainResponse};
use tracing::warn;

/// Largest chunk of the transferred file one response carries.
pub const MAX_CHUNK_SIZE: usize = 1024 * 1024;

/// `TWFF_TIFF` file format.
const TWFF_TIFF: u16 = 0;
/// `TWFF_BMP` file format.
const TWFF_BMP: u16 = 2;
/// `TWFF_JFIF` file format.
const TWFF_JFIF: u16 = 4;

/// State of the file transfer of one channel.
#[derive(Debug, Default)]
pub struct FileTransfer {
    /// The file set up by the last `MSG_SET`, which the data source writes.
    file: Option<PathBuf>,
    /// Whether the data source finished writing the file, which is now served in chunks.
    serving: bool,
}

impl FileTransfer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a fresh, empty transfer file in `directory` for the `TWFF_*` file format `format`, replacing the previous one.
    ///
    /// Files are named `TWN*.tif`, `.bmp`, `.jpg`, or `.tmp` as the Windows client names them.
    pub fn set_up(&mut self, directory: &Path, format: u16) -> io::Result<&Path> {
        static NEXT: AtomicU32 = AtomicU32::new(0);

        self.discard();
        let extension = match format {
            TWFF_TIFF => "tif",
            TWFF_BMP => "bmp",
            TWFF_JFIF => "jpg",
            _ => "tmp",
        };
        loop {
            let name = format!(
                "TWN{:X}{:X}.{extension}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = directory.join(name);
            match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(self.file.insert(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    /// Returns the file set up by the last `MSG_SET`, if any.
    #[cfg(feature = "__test")]
    pub fn file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    /// Answers a `DAT_IMAGEFILEXFER` request for the chunk at `offset`.
    ///
    /// `transfer` runs the transfer on the data source and returns its return code; it runs only for a request without
    /// an offset, or with offset 0 before the file is served.
    pub fn request(&mut self, offset: Option<u32>, transfer: impl FnOnce() -> u16) -> TwainResponse {
        let mut transfer = Some(transfer);
        self.request_impl(offset, &mut || {
            transfer.take().map_or(TWRC_FAILURE, |transfer| transfer())
        })
    }

    fn request_impl(&mut self, offset: Option<u32>, transfer: &mut dyn FnMut() -> u16) -> TwainResponse {
        let Some(file) = self.file.clone() else {
            return TwainResponse::failure(Operation::ImageFileXfer);
        };
        // A request without an offset, or with offset 0 before the file is served, runs the transfer.
        let runs_transfer = match offset {
            None => true,
            Some(offset) => offset == 0 && !self.serving,
        };
        let offset = match offset {
            _ if runs_transfer => {
                let return_code = transfer();
                if return_code != TWRC_XFERDONE {
                    return TwainResponse {
                        return_code,
                        body: ResponseBody::empty(Operation::ImageFileXfer),
                    };
                }
                self.serving = true;
                0
            }
            Some(offset) if self.serving => offset,
            _ => return TwainResponse::failure(Operation::ImageFileXfer),
        };
        match read_chunk(&file, offset) {
            Ok((total_size, chunk)) => {
                let end = u64::from(offset) + u64::try_from(chunk.len()).unwrap_or(u64::MAX);
                if u64::from(total_size) <= end {
                    self.discard();
                }
                TwainResponse {
                    return_code: TWRC_XFERDONE,
                    body: ResponseBody::ImageFileXfer {
                        total_size,
                        offset,
                        chunk,
                    },
                }
            }
            Err(error) => {
                warn!(%error, offset, "Failed to read a TWAIN transfer file");
                TwainResponse {
                    return_code: TWRC_FAILURE,
                    body: ResponseBody::empty(Operation::ImageFileXfer),
                }
            }
        }
    }

    /// Deletes the transfer file, if any.
    pub fn discard(&mut self) {
        self.serving = false;
        if let Some(file) = self.file.take()
            && let Err(error) = fs::remove_file(&file)
            && error.kind() != io::ErrorKind::NotFound
        {
            warn!(%error, file = %file.display(), "Failed to delete a TWAIN transfer file");
        }
    }
}

impl Drop for FileTransfer {
    fn drop(&mut self) {
        self.discard();
    }
}

/// Reads up to [`MAX_CHUNK_SIZE`] bytes of `file` at `offset`, with the file size.
fn read_chunk(file: &Path, offset: u32) -> io::Result<(u32, Vec<u8>)> {
    let mut file = fs::File::open(file)?;
    let total_size = u32::try_from(file.metadata()?.len())
        .map_err(|_| io::Error::new(io::ErrorKind::FileTooLarge, "transfer file exceeds 4 GiB"))?;
    if total_size < offset {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "offset past the end of the file",
        ));
    }
    file.seek(SeekFrom::Start(u64::from(offset)))?;
    let mut chunk = Vec::new();
    file.take(u64::try_from(MAX_CHUNK_SIZE).unwrap_or(u64::MAX))
        .read_to_end(&mut chunk)?;
    Ok((total_size, chunk))
}
