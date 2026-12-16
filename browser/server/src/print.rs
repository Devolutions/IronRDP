//! Printing pages on the printers an RDP client redirects.
//!
//! A Windows client announces each of its printers with `RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT` and prints an XPS
//! document it receives through the printer's own driver, as it does for the Remote Desktop Easy Print driver of a
//! Windows server ([MS-RDPEPC] 3.1.1.2, "XPS Mode"). The browser has Chromium print the page to PDF, rasterizes each
//! page, and sends the client an XPS document of one image per page, so printing needs no driver on either side.
//!
//! [MS-RDPEPC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpepc/

#[cfg(feature = "runtime")]
pub mod runtime;

/// A printer the client redirects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Printer {
    /// The printer's RDPDR device.
    pub id: u32,
    /// The name the user gave the printer on the client.
    pub name: String,
    /// The client's default printer.
    pub default: bool,
}

/// Orders `printers` for offering: the client's default first, then by name.
pub fn offer_order(printers: &mut [Printer]) {
    printers.sort_by(|a, b| b.default.cmp(&a.default).then_with(|| a.name.cmp(&b.name)));
}

/// A rasterized page of a print job.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    /// The page's size in XPS units, 1/96 inch.
    pub width: f64,
    pub height: f64,
    /// The page as a PNG image covering it, without a physical resolution or with 96 pixels per inch.
    pub png: Vec<u8>,
    /// The image's size in pixels.
    pub pixels: (u32, u32),
}

/// The most pages a print job takes.
pub const MAX_PAGES: usize = 1000;

/// The XPS document of `pages`, titled `title`.
///
/// The package holds the parts the XML Paper Specification requires of a fixed document sequence of one fixed
/// document, each page a fixed page painted with its image, and the title in the package's core properties. Its ZIP
/// items are stored uncompressed: the images are already compressed and the markup is small.
pub fn xps_document(pages: &[Page], title: &str) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(!pages.is_empty(), "the document has no page");
    anyhow::ensure!(pages.len() <= MAX_PAGES, "the document has more than {MAX_PAGES} pages");

    let mut zip = ZipWriter::default();
    zip.add(
        "[Content_Types].xml",
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">"#,
            r#"<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>"#,
            r#"<Default Extension="png" ContentType="image/png"/>"#,
            r#"<Default Extension="fdseq" ContentType="application/vnd.ms-package.xps-fixeddocumentsequence+xml"/>"#,
            r#"<Default Extension="fdoc" ContentType="application/vnd.ms-package.xps-fixeddocument+xml"/>"#,
            r#"<Default Extension="fpage" ContentType="application/vnd.ms-package.xps-fixedpage+xml"/>"#,
            r#"<Override PartName="/docProps/core.xml" "#,
            r#"ContentType="application/vnd.openxmlformats-package.core-properties+xml"/>"#,
            r#"</Types>"#,
        )
        .as_bytes(),
    )?;
    zip.add(
        "_rels/.rels",
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
            r#"<Relationship Id="R0" Type="http://schemas.microsoft.com/xps/2005/06/fixedrepresentation" "#,
            r#"Target="/FixedDocumentSequence.fdseq"/>"#,
            r#"<Relationship Id="R1" "#,
            r#"Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" "#,
            r#"Target="/docProps/core.xml"/>"#,
            r#"</Relationships>"#,
        )
        .as_bytes(),
    )?;
    zip.add(
        "docProps/core.xml",
        format!(
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                r#"<cp:coreProperties "#,
                r#"xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" "#,
                r#"xmlns:dc="http://purl.org/dc/elements/1.1/">"#,
                r#"<dc:title>{}</dc:title>"#,
                r#"</cp:coreProperties>"#,
            ),
            xml_escape(title)
        )
        .as_bytes(),
    )?;
    zip.add(
        "FixedDocumentSequence.fdseq",
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<FixedDocumentSequence xmlns="http://schemas.microsoft.com/xps/2005/06">"#,
            r#"<DocumentReference Source="/Documents/1/FixedDocument.fdoc"/>"#,
            r#"</FixedDocumentSequence>"#,
        )
        .as_bytes(),
    )?;

    let mut document = String::from(concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<FixedDocument xmlns="http://schemas.microsoft.com/xps/2005/06">"#,
    ));
    for (index, page) in pages.iter().enumerate() {
        let number = index + 1;
        let (width, height) = (number_text(page.width), number_text(page.height));
        document.push_str(&format!(
            r#"<PageContent Source="/Documents/1/Pages/{number}.fpage" Width="{width}" Height="{height}"/>"#
        ));
    }
    document.push_str("</FixedDocument>");
    zip.add("Documents/1/FixedDocument.fdoc", document.as_bytes())?;

    for (index, page) in pages.iter().enumerate() {
        let number = index + 1;
        let (width, height) = (number_text(page.width), number_text(page.height));
        let (pixel_width, pixel_height) = page.pixels;
        let image = format!("/Documents/1/Resources/Images/{number}.png");
        // The Viewbox is in the image's own units of 1/96 inch, which are its pixels at 96 pixels per inch.
        zip.add(
            &format!("Documents/1/Pages/{number}.fpage"),
            format!(
                concat!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                    r#"<FixedPage xmlns="http://schemas.microsoft.com/xps/2005/06" "#,
                    r#"Width="{width}" Height="{height}" xml:lang="und">"#,
                    r#"<Path Data="M 0,0 L {width},0 {width},{height} 0,{height} Z">"#,
                    r#"<Path.Fill><ImageBrush ImageSource="{image}" "#,
                    r#"Viewbox="0,0,{pixel_width},{pixel_height}" ViewboxUnits="Absolute" "#,
                    r#"Viewport="0,0,{width},{height}" ViewportUnits="Absolute" TileMode="None"/></Path.Fill>"#,
                    r#"</Path>"#,
                    r#"</FixedPage>"#,
                ),
                width = width,
                height = height,
                image = image,
                pixel_width = pixel_width,
                pixel_height = pixel_height,
            )
            .as_bytes(),
        )?;
        zip.add(
            &format!("Documents/1/Pages/_rels/{number}.fpage.rels"),
            format!(
                concat!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                    r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
                    r#"<Relationship Id="R0" Type="http://schemas.microsoft.com/xps/2005/06/required-resource" "#,
                    r#"Target="{image}"/>"#,
                    r#"</Relationships>"#,
                ),
                image = image,
            )
            .as_bytes(),
        )?;
        zip.add(&format!("Documents/1/Resources/Images/{number}.png"), &page.png)?;
    }
    zip.finish()
}

/// `value` with at most three decimals and no trailing zeros, as XPS numbers are written.
fn number_text(value: f64) -> String {
    let text = format!("{value:.3}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() || text == "-0" {
        "0".to_owned()
    } else {
        text.to_owned()
    }
}

/// `value` escaped for XML character data, without the characters XML 1.0 does not allow.
fn xml_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\t' | '\n' | '\r' => escaped.push(ch),
            ch if ch < ' ' || matches!(ch, '\u{fffe}' | '\u{ffff}') => {}
            ch => escaped.push(ch),
        }
    }
    escaped
}

/// Writes a ZIP archive of stored items, within the 32-bit format's limits.
#[derive(Default)]
struct ZipWriter {
    bytes: Vec<u8>,
    central: Vec<u8>,
    items: u16,
}

impl ZipWriter {
    /// 1980-01-01 00:00, the earliest MS-DOS date a ZIP item can carry.
    const DOS_TIME: u16 = 0;
    const DOS_DATE: u16 = (1 << 5) | 1;
    /// Version 2.0, which stored items and folders need.
    const VERSION: u16 = 20;

    fn add(&mut self, name: &str, data: &[u8]) -> anyhow::Result<()> {
        let offset = u32::try_from(self.bytes.len()).map_err(|_| anyhow::anyhow!("the document is too large"))?;
        let size = u32::try_from(data.len()).map_err(|_| anyhow::anyhow!("a page is too large"))?;
        let name_length = u16::try_from(name.len())?;
        self.items = self
            .items
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("the document has too many parts"))?;
        let crc = crc32(data);

        let mut local = Vec::with_capacity(30 + name.len());
        local.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        local.extend_from_slice(&Self::VERSION.to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes()); // general purpose flags
        local.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        local.extend_from_slice(&Self::DOS_TIME.to_le_bytes());
        local.extend_from_slice(&Self::DOS_DATE.to_le_bytes());
        local.extend_from_slice(&crc.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes()); // compressed size
        local.extend_from_slice(&size.to_le_bytes()); // uncompressed size
        local.extend_from_slice(&name_length.to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes()); // extra field length
        local.extend_from_slice(name.as_bytes());
        self.bytes.extend_from_slice(&local);
        self.bytes.extend_from_slice(data);
        u32::try_from(self.bytes.len()).map_err(|_| anyhow::anyhow!("the document is too large"))?;

        self.central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        self.central.extend_from_slice(&Self::VERSION.to_le_bytes()); // made by
        self.central.extend_from_slice(&local[4..30]); // version needed through extra field length
        self.central.extend_from_slice(&0u16.to_le_bytes()); // comment length
        self.central.extend_from_slice(&0u16.to_le_bytes()); // disk number
        self.central.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
        self.central.extend_from_slice(&0u32.to_le_bytes()); // external attributes
        self.central.extend_from_slice(&offset.to_le_bytes());
        self.central.extend_from_slice(name.as_bytes());
        Ok(())
    }

    fn finish(mut self) -> anyhow::Result<Vec<u8>> {
        let offset = u32::try_from(self.bytes.len()).map_err(|_| anyhow::anyhow!("the document is too large"))?;
        let size = u32::try_from(self.central.len()).map_err(|_| anyhow::anyhow!("the document is too large"))?;
        self.bytes.append(&mut self.central);
        self.bytes.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        self.bytes.extend_from_slice(&0u16.to_le_bytes()); // this disk
        self.bytes.extend_from_slice(&0u16.to_le_bytes()); // disk of the central directory
        self.bytes.extend_from_slice(&self.items.to_le_bytes());
        self.bytes.extend_from_slice(&self.items.to_le_bytes());
        self.bytes.extend_from_slice(&size.to_le_bytes());
        self.bytes.extend_from_slice(&offset.to_le_bytes());
        self.bytes.extend_from_slice(&0u16.to_le_bytes()); // comment length
        Ok(self.bytes)
    }
}

/// The CRC-32 ZIP items carry, of the reflected polynomial 0xEDB88320.
pub fn crc32(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut index = 0;
        while index < 256 {
            let mut value = index as u32;
            let mut bit = 0;
            while bit < 8 {
                value = if value & 1 != 0 {
                    0xEDB8_8320 ^ (value >> 1)
                } else {
                    value >> 1
                };
                bit += 1;
            }
            table[index] = value;
            index += 1;
        }
        table
    };
    !data
        .iter()
        .fold(!0u32, |crc, &byte| TABLE[usize::from((crc as u8) ^ byte)] ^ (crc >> 8))
}
