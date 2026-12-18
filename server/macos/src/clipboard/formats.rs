use std::collections::VecDeque;

use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, FormatDataResponse, OwnedFormatDataResponse,
};
use ironrdp_cliprdr_format::{bitmap, html};
use ironrdp_core::IntoOwned as _;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardItem, NSPasteboardTypeFileURL,
    NSPasteboardTypeHTML, NSPasteboardTypePNG, NSPasteboardTypeRTF, NSPasteboardTypeString, NSPasteboardTypeTIFF,
    NSPasteboardWriting,
};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString};

use super::{Content, TEXT};

const MAX_TEXT_BYTES: usize = 1024 * 1024;
const MAX_RICH_BYTES: usize = 4 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const HTML: ClipboardFormatId = ClipboardFormatId(0xc100);
const RTF: ClipboardFormatId = ClipboardFormatId(0xc101);
const RTF_NAME: ClipboardFormatName = ClipboardFormatName::new_static("Rich Text Format");
const DIB: ClipboardFormatId = ClipboardFormatId::CF_DIB;
const DIBV5: ClipboardFormatId = ClipboardFormatId::CF_DIBV5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Format {
    Text,
    Html,
    Rtf,
    DibV5,
    Dib,
    Files,
}

pub(super) fn requests(
    formats: &[ClipboardFormat],
    content: Content,
    files: bool,
) -> VecDeque<(Format, ClipboardFormatId)> {
    let named = |name| {
        formats
            .iter()
            .find(|format| format.name() == Some(&name))
            .map(ClipboardFormat::id)
    };
    let has = |id| formats.iter().any(|format| format.id() == id);
    let mut requests = VecDeque::new();
    if let Some(id) = named(ClipboardFormatName::FILE_LIST)
        && files
    {
        requests.push_back((Format::Files, id));
        return requests;
    }
    if content != Content::None && has(TEXT) {
        requests.push_back((Format::Text, TEXT));
    }
    if content == Content::Rich {
        if let Some(id) = named(ClipboardFormatName::HTML) {
            requests.push_back((Format::Html, id));
        }
        if let Some(id) = named(RTF_NAME) {
            requests.push_back((Format::Rtf, id));
        }
        if has(DIBV5) {
            requests.push_back((Format::DibV5, DIBV5));
        }
        if has(DIB) {
            requests.push_back((Format::Dib, DIB));
        }
    }
    requests
}

pub(super) fn local_formats(board: &NSPasteboard, content: Content) -> Vec<ClipboardFormat> {
    let mut formats = Vec::new();
    let Some(types) = board.types() else { return formats };
    // SAFETY: These are immutable AppKit pasteboard type constants.
    let (file, string, html, rtf, png, tiff) = unsafe {
        (
            NSPasteboardTypeFileURL,
            NSPasteboardTypeString,
            NSPasteboardTypeHTML,
            NSPasteboardTypeRTF,
            NSPasteboardTypePNG,
            NSPasteboardTypeTIFF,
        )
    };
    // Finder can include filenames and previews alongside file URLs.
    if content == Content::None || types.containsObject(file) {
        return formats;
    }
    if types.containsObject(string) {
        formats.push(ClipboardFormat::new(TEXT));
    }
    if content == Content::Rich {
        if types.containsObject(html) {
            formats.push(ClipboardFormat::new(HTML).with_name(ClipboardFormatName::HTML));
        }
        if types.containsObject(rtf) {
            formats.push(ClipboardFormat::new(RTF).with_name(RTF_NAME));
        }
        if types.containsObject(png) || types.containsObject(tiff) {
            formats.extend([ClipboardFormat::new(DIBV5), ClipboardFormat::new(DIB)]);
        }
    }
    formats
}

pub(super) fn read(board: &NSPasteboard, format: ClipboardFormatId) -> Option<OwnedFormatDataResponse> {
    let bytes = match format {
        TEXT => {
            // SAFETY: This is the immutable AppKit plain-text type.
            let value = board.stringForType(unsafe { NSPasteboardTypeString })?;
            if MAX_TEXT_BYTES / 2 <= value.len_utf16() {
                return None;
            }
            let text = value.to_string().replace("\r\n", "\n").replace('\n', "\r\n");
            if text.contains('\0') || MAX_TEXT_BYTES / 2 <= text.encode_utf16().count() {
                return None;
            }
            return Some(FormatDataResponse::new_unicode_string(&text).into_owned());
        }
        HTML => {
            // SAFETY: This is the immutable AppKit HTML type.
            let data = board.dataForType(unsafe { NSPasteboardTypeHTML })?;
            if MAX_RICH_BYTES < data.len() {
                return None;
            }
            let fragment = String::from_utf8(data.to_vec()).ok()?;
            let html = html::plain_html_to_cf_html(&fragment).into_bytes();
            (html.len() <= MAX_RICH_BYTES).then_some(html)?
        }
        RTF => {
            // SAFETY: This is the immutable AppKit RTF type.
            let data = board.dataForType(unsafe { NSPasteboardTypeRTF })?;
            if MAX_RICH_BYTES <= data.len() {
                return None;
            }
            let mut rtf = rtf_bytes(&data.to_vec())?;
            rtf.push(0);
            rtf
        }
        DIB | DIBV5 => {
            let convert = if format == DIB {
                bitmap::png_to_cf_dib
            } else {
                bitmap::png_to_cf_dibv5
            };
            // SAFETY: These are immutable AppKit image types.
            let (png, tiff) = unsafe { (NSPasteboardTypePNG, NSPasteboardTypeTIFF) };
            let data = board
                .dataForType(png)
                .filter(|data| data.len() <= MAX_IMAGE_BYTES)
                .and_then(|data| convert(&data.to_vec()).ok())
                .or_else(|| {
                    let data = board.dataForType(tiff).filter(|data| data.len() <= MAX_IMAGE_BYTES)?;
                    let image = NSBitmapImageRep::imageRepWithData(&data)?;
                    let pixels = usize::try_from(image.pixelsWide().checked_mul(image.pixelsHigh())?).ok()?;
                    if MAX_IMAGE_BYTES / 4 < pixels {
                        return None;
                    }
                    // SAFETY: An empty dictionary specifies the default PNG encoding settings.
                    let png = unsafe {
                        image.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
                    }?;
                    (png.len() <= MAX_IMAGE_BYTES).then(|| convert(&png.to_vec()).ok())?
                })?;
            (data.len() <= MAX_IMAGE_BYTES).then_some(data)?
        }
        _ => return None,
    };
    Some(FormatDataResponse::new_data(bytes))
}

fn rtf_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    let end = bytes.iter().rposition(|&byte| byte != 0)?;
    let rtf = &bytes[..=end];
    (rtf.starts_with(b"{\\rtf") && rtf.trim_ascii_end().ends_with(b"}")).then(|| rtf.to_vec())
}

#[derive(Debug, Default)]
pub(super) struct Item {
    text: Option<String>,
    html: Option<Vec<u8>>,
    rtf: Option<Vec<u8>>,
    pub(super) png: Option<Vec<u8>>,
}

impl Item {
    pub(super) fn accept(&mut self, format: Format, response: FormatDataResponse<'_>) {
        if response.is_error() {
            return;
        }
        let data = response.data();
        match format {
            Format::Text if data.len() <= MAX_TEXT_BYTES && data.len().is_multiple_of(2) && data.ends_with(&[0, 0]) => {
                if let Ok(text) = response.to_unicode_string()
                    && data[text.encode_utf16().count() * 2..].iter().all(|&byte| byte == 0)
                {
                    self.text = Some(text.replace("\r\n", "\n"));
                }
            }
            Format::Html if data.len() <= MAX_RICH_BYTES => {
                self.html = html::cf_html_to_plain_html(data)
                    .ok()
                    .map(|html| html.as_bytes().to_vec());
            }
            Format::Rtf if data.len() <= MAX_RICH_BYTES => self.rtf = rtf_bytes(data),
            Format::Dib | Format::DibV5 if data.len() <= MAX_IMAGE_BYTES => {
                self.png = if format == Format::Dib {
                    bitmap::dib_to_png(data)
                } else {
                    bitmap::dibv5_to_png(data)
                }
                .ok()
                .filter(|png| png.len() <= MAX_IMAGE_BYTES);
            }
            _ => {}
        }
    }

    pub(super) fn publish(self, board: &NSPasteboard, expected: isize, active: fn() -> bool) -> Option<isize> {
        let item = NSPasteboardItem::new();
        let mut valid = false;
        // SAFETY: These are immutable AppKit pasteboard type constants.
        let (html, rtf, png, string) = unsafe {
            (
                NSPasteboardTypeHTML,
                NSPasteboardTypeRTF,
                NSPasteboardTypePNG,
                NSPasteboardTypeString,
            )
        };
        for (format, data) in [(html, self.html), (rtf, self.rtf), (png, self.png)] {
            if let Some(bytes) = data {
                valid |= item.setData_forType(&NSData::with_bytes(&bytes), format);
            }
        }
        if let Some(text) = self.text {
            valid |= item.setString_forType(&NSString::from_str(&text), string);
        }
        if !valid || expected != board.changeCount() || !active() {
            return None;
        }
        let item = ProtocolObject::<dyn NSPasteboardWriting>::from_retained(item);
        board.clearContents();
        board
            .writeObjects(&NSArray::from_retained_slice(&[item]))
            .then(|| board.changeCount())
    }
}
