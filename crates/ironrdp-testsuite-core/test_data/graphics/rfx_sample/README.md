# MS-RDPRFX sample tile

The Y component of the sample tile in MS-RDPRFX 4.2.4.3 Inverse Quantization/DWT, reconstructed in 12.4 fixed point, the precision the document gives for RDP 8.1.

| File | Content |
|------|---------|
| `y_reconstructed_12_4.bin` | The 12.4 dump of section 4.2.4.3.3.7 in raster order, 4096 little-endian `i16` values |

The tile's dequantized sub-bands are `ENCODED_DWT` in `tests/graphics/dwt.rs`, which holds their 11.5 dumps (sections 4.2.4.3.1.1 to 4.2.4.3.3.4, the 16 zeros the LH1 dump lists past its 1024 values left out).
The 11.5 dumps are complete, while the 12.4 dump of LH2 lists only 248 of its 256 values, and every 12.4 sub-band value the document gives is half its 11.5 one.
