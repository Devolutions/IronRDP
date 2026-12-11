# MS-RDPRFX sample tile

The Y component of the sample tile in MS-RDPRFX 4.2.4.3 Inverse Quantization/DWT, reconstructed in 12.4 fixed point, the precision the document gives for RDP 8.1.

| File | Content |
|------|---------|
| `y_reconstructed_12_4.bin` | The 12.4 dump of section 4.2.4.3.3.7 in raster order, 4096 little-endian `i16` values |

The tile's dequantized sub-bands are `ENCODED_DWT` in `tests/graphics/dwt.rs`, which holds their 11.5 dumps (sections 4.2.4.3.1.1 to 4.2.4.3.3.4, the 16 zeros the LH1 dump lists past its 1024 values left out).
Every 12.4 sub-band value the document gives is half its 11.5 one.

`y_reconstructed_12_4.bin` is the document's reconstruction dump verbatim: All 4096 values of section 4.2.4.3.3.7, with nothing filled in.
The test builds its input from the 11.5 dumps, each value divided by 32, and checks its output against this file.
