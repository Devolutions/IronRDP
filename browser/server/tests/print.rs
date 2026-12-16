use ironrdp_browser::print::{MAX_PAGES, Page, Printer, crc32, offer_order, xps_document};

/// A ZIP item: its name, and its data, which every item stores uncompressed.
struct Item {
    name: String,
    data: Vec<u8>,
}

fn u16_at(bytes: &[u8], offset: usize) -> usize {
    usize::from(u16::from_le_bytes([bytes[offset], bytes[offset + 1]]))
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn usize_at(bytes: &[u8], offset: usize) -> usize {
    usize::try_from(u32_at(bytes, offset)).unwrap()
}

/// Reads `zip` from its central directory, as an OPC consumer does, checking each local header against it.
fn items(zip: &[u8]) -> Vec<Item> {
    // oracle: PKWARE APPNOTE 4.3.16, the end of central directory record of 22 bytes without a comment.
    let end = zip.len() - 22;
    assert_eq!(u32_at(zip, end), 0x0605_4b50);
    let count = u16_at(zip, end + 10);
    assert_eq!(u16_at(zip, end + 8), count);
    let mut offset = usize_at(zip, end + 16);
    assert_eq!(offset + usize_at(zip, end + 12), end);

    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        // oracle: APPNOTE 4.3.12, the central directory file header.
        assert_eq!(u32_at(zip, offset), 0x0201_4b50);
        assert_eq!(u16_at(zip, offset + 10), 0, "stored");
        let crc = u32_at(zip, offset + 16);
        let size = usize_at(zip, offset + 20);
        assert_eq!(usize_at(zip, offset + 24), size);
        let name_length = u16_at(zip, offset + 28);
        let extra = u16_at(zip, offset + 30) + u16_at(zip, offset + 32);
        let local = usize_at(zip, offset + 42);
        let name = String::from_utf8(zip[offset + 46..offset + 46 + name_length].to_vec()).unwrap();
        offset += 46 + name_length + extra;

        // oracle: APPNOTE 4.3.7, the local file header, which repeats the CRC, sizes and name.
        assert_eq!(u32_at(zip, local), 0x0403_4b50);
        assert_eq!(u32_at(zip, local + 14), crc);
        assert_eq!(usize_at(zip, local + 18), size);
        assert_eq!(u16_at(zip, local + 26), name_length);
        assert_eq!(&zip[local + 30..local + 30 + name_length], name.as_bytes());
        let start = local + 30 + name_length + u16_at(zip, local + 28);
        let data = zip[start..start + size].to_vec();
        assert_eq!(crc32(&data), crc, "{name}");
        items.push(Item { name, data });
    }
    items
}

fn text<'a>(items: &'a [Item], name: &str) -> &'a str {
    let item = items
        .iter()
        .find(|item| item.name == name)
        .unwrap_or_else(|| panic!("the package lacks {name}"));
    std::str::from_utf8(&item.data).unwrap()
}

fn page(width: f64, height: f64, png: &[u8], pixels: (u32, u32)) -> Page {
    Page {
        width,
        height,
        png: png.to_vec(),
        pixels,
    }
}

// oracle: the CRC-32 check value of "123456789" is 0xCBF43926 (CRC catalogue, CRC-32/ISO-HDLC).
// mutant: a CRC without the final inversion, or of another polynomial.
#[test]
fn crc32_matches_the_zip_check_value() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32(b""), 0);
}

// oracle: ECMA-388 (Open XML Paper Specification) 9.1 and Annex: the package relationship of type
// .../xps/2005/06/fixedrepresentation targets the FixedDocumentSequence; each FixedDocument lists its pages with
// PageContent; each FixedPage needs Width, Height and xml:lang, and names its images as required resources.
// mutant: dropping a part, a relationship, or an image's required-resource relationship.
#[test]
fn xps_document_holds_the_fixed_document_parts_and_each_page_image() {
    let pages = [
        page(816.0, 1056.0, b"first image", (2550, 3300)),
        page(793.7, 1122.5, b"second image", (2480, 3508)),
    ];
    let zip = xps_document(&pages, "Q3 & <report>").unwrap();
    let items = items(&zip);
    let names: Vec<&str> = items.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "[Content_Types].xml",
            "_rels/.rels",
            "docProps/core.xml",
            "FixedDocumentSequence.fdseq",
            "Documents/1/FixedDocument.fdoc",
            "Documents/1/Pages/1.fpage",
            "Documents/1/Pages/_rels/1.fpage.rels",
            "Documents/1/Resources/Images/1.png",
            "Documents/1/Pages/2.fpage",
            "Documents/1/Pages/_rels/2.fpage.rels",
            "Documents/1/Resources/Images/2.png",
        ]
    );

    let types = text(&items, "[Content_Types].xml");
    for (extension, content_type) in [
        ("rels", "application/vnd.openxmlformats-package.relationships+xml"),
        ("png", "image/png"),
        ("fdseq", "application/vnd.ms-package.xps-fixeddocumentsequence+xml"),
        ("fdoc", "application/vnd.ms-package.xps-fixeddocument+xml"),
        ("fpage", "application/vnd.ms-package.xps-fixedpage+xml"),
    ] {
        assert!(
            types.contains(&format!(
                r#"<Default Extension="{extension}" ContentType="{content_type}"/>"#
            )),
            "{extension}"
        );
    }
    assert!(text(&items, "_rels/.rels").contains(
        r#"Type="http://schemas.microsoft.com/xps/2005/06/fixedrepresentation" Target="/FixedDocumentSequence.fdseq""#
    ));
    assert!(text(&items, "FixedDocumentSequence.fdseq").contains(r#"Source="/Documents/1/FixedDocument.fdoc""#));
    assert!(text(&items, "docProps/core.xml").contains("<dc:title>Q3 &amp; &lt;report&gt;</dc:title>"));

    let document = text(&items, "Documents/1/FixedDocument.fdoc");
    assert!(document.contains(r#"<PageContent Source="/Documents/1/Pages/1.fpage" Width="816" Height="1056"/>"#));
    assert!(document.contains(r#"<PageContent Source="/Documents/1/Pages/2.fpage" Width="793.7" Height="1122.5"/>"#));

    let second = text(&items, "Documents/1/Pages/2.fpage");
    assert!(second.contains(r#"Width="793.7" Height="1122.5" xml:lang="und""#));
    assert!(second.contains(r#"ImageSource="/Documents/1/Resources/Images/2.png""#));
    // oracle: ECMA-388 18.4.1: the Viewbox is in the image's units, its pixels at its 96 pixels per inch.
    assert!(second.contains(r#"Viewbox="0,0,2480,3508" ViewboxUnits="Absolute""#));
    assert!(second.contains(r#"Viewport="0,0,793.7,1122.5" ViewportUnits="Absolute""#));
    assert!(text(&items, "Documents/1/Pages/_rels/2.fpage.rels").contains(
        r#"Type="http://schemas.microsoft.com/xps/2005/06/required-resource" Target="/Documents/1/Resources/Images/2.png""#
    ));
    let image = items
        .iter()
        .find(|item| item.name == "Documents/1/Resources/Images/2.png")
        .unwrap();
    assert_eq!(image.data, b"second image");
}

// oracle: XML 1.0 2.2 Char excludes the C0 controls but tab, line feed and carriage return.
// mutant: copying a control character of the page title into the core properties, which no XML parser accepts.
#[test]
fn xps_document_title_drops_characters_xml_does_not_allow() {
    let zip = xps_document(&[page(96.0, 96.0, b"x", (1, 1))], "a\u{1}b\u{fffe}c\td").unwrap();
    assert!(text(&items(&zip), "docProps/core.xml").contains("<dc:title>abc\td</dc:title>"));
}

// oracle: a print job needs at least one page, and the browser caps its pages at MAX_PAGES.
// mutant: writing an empty document, or one past the cap.
#[test]
fn xps_document_refuses_no_pages_and_too_many() {
    assert!(xps_document(&[], "").is_err());
    let pages = vec![page(96.0, 96.0, b"x", (1, 1)); MAX_PAGES + 1];
    assert!(xps_document(&pages, "").is_err());
}

// oracle: the printer the client marks as its default comes first, as the client's own print dialogs show it.
// mutant: offering printers in announce order.
#[test]
fn printers_are_offered_default_first_then_by_name() {
    let printer = |id, name: &str, default| Printer {
        id,
        name: name.to_owned(),
        default,
    };
    let mut printers = vec![
        printer(1, "Lobby", false),
        printer(2, "Office", true),
        printer(3, "Annex", false),
    ];
    offer_order(&mut printers);
    let ids: Vec<u32> = printers.iter().map(|printer| printer.id).collect();
    assert_eq!(ids, [2, 3, 1]);
}
