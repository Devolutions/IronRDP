use ironrdp_graphics::nscodec;

/// A stream of planes that are not compressed, with the lowest color loss level.
fn raw_stream(planes: [&[u8]; 4], chroma_subsampling: bool) -> Vec<u8> {
    let mut stream = Vec::new();
    for plane in planes {
        stream.extend(u32::try_from(plane.len()).unwrap().to_le_bytes());
    }
    stream.extend([
        1, // ColorLossLevel
        u8::from(chroma_subsampling),
        0, // Reserved
        0, // Reserved
    ]);
    stream.extend(planes.concat());
    stream
}

// oracle: spec MS-RDPNSC §2.2.2 (a subsampled chroma value covers 2x2 pixels, luma rows are padded to 8 pixels, and alpha
// is not) and MS-RDPEGDI §3.1.9.1.2 (R = Y + Co - Cg, G = Y + Cg, B = Y - Co - Cg)
#[test]
fn each_pixel_takes_its_own_samples() {
    const PADDING: u8 = 0xEE;
    let luma = [
        [100, 101, 102, PADDING, PADDING, PADDING, PADDING, PADDING],
        [110, 111, 112, PADDING, PADDING, PADDING, PADDING, PADDING],
        [120, 121, 122, PADDING, PADDING, PADDING, PADDING, PADDING],
    ];
    let co = [[10, 20, PADDING, PADDING], [30, 40, PADDING, PADDING]];
    let cg = [[1, 2, PADDING, PADDING], [3, 4, PADDING, PADDING]];
    let alpha = [[0, 1, 2], [0x80, 0x81, 0x82], [0xFD, 0xFE, 0xFF]];

    let stream = raw_stream([&luma.concat(), &co.concat(), &cg.concat(), &alpha.concat()], true);
    let bgra = [
        [89, 101, 109, 0],
        [90, 102, 110, 1],
        [80, 104, 120, 2],
        [99, 111, 119, 0x80],
        [100, 112, 120, 0x81],
        [90, 114, 130, 0x82],
        [87, 123, 147, 0xFD],
        [88, 124, 148, 0xFE],
        [78, 126, 158, 0xFF],
    ];
    assert_eq!(nscodec::decode(&stream, 3, 3).unwrap(), bgra.concat());
}
