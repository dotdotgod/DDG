//! Shared validation for the bounded room-icon wire PNG format.

use crate::host::{MAX_ROOM_ICON_BYTES, MAX_ROOM_ICON_DIM};
use flate2::{Decompress, FlushDecompress, Status};
use std::io::Cursor;

const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const MAX_CHUNKS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidRoomIconPng;

impl std::fmt::Display for InvalidRoomIconPng {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid canonical room icon PNG")
    }
}

impl std::error::Error for InvalidRoomIconPng {}

pub fn is_room_icon_sha256(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validate the wire PNG and return its width and height without exposing input in errors.
pub fn validate_canonical_png(bytes: &[u8]) -> Result<(u16, u16), InvalidRoomIconPng> {
    if bytes.len() > MAX_ROOM_ICON_BYTES {
        return Err(InvalidRoomIconPng);
    }
    let mut chunks = bytes.strip_prefix(SIGNATURE).ok_or(InvalidRoomIconPng)?;
    let mut dimensions = (0, 0);
    let mut idat = Vec::new();
    let mut ended = false;
    for index in 0..MAX_CHUNKS {
        // Check length against the remaining bytes before slicing (including CRC).
        let (header, tail) = chunks.split_at_checked(8).ok_or(InvalidRoomIconPng)?;
        let len = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        let (data, tail) = tail.split_at_checked(len).ok_or(InvalidRoomIconPng)?;
        chunks = tail.get(4..).ok_or(InvalidRoomIconPng)?;
        match (&header[4..], index, data) {
            (b"IHDR", 0, _) if data.len() == 13 && data[8..] == [8, 6, 0, 0, 0] => {
                let w = u32::from_be_bytes(data[..4].try_into().unwrap());
                let h = u32::from_be_bytes(data[4..8].try_into().unwrap());
                if !(1..=u32::from(MAX_ROOM_ICON_DIM)).contains(&w)
                    || !(1..=u32::from(MAX_ROOM_ICON_DIM)).contains(&h)
                {
                    return Err(InvalidRoomIconPng);
                }
                dimensions = (w as u16, h as u16);
            }
            (b"IDAT", 1.., _) => idat.extend_from_slice(data),
            (b"IEND", 2.., []) if chunks.is_empty() => {
                ended = true;
                break;
            }
            _ => return Err(InvalidRoomIconPng),
        }
    }
    if !ended {
        return Err(InvalidRoomIconPng);
    }

    let (w, h) = (usize::from(dimensions.0), usize::from(dimensions.1));
    let scanline_bytes = (w * 4 + 1) * h;
    // png tolerates excess scanline data and trailing zlib bytes. Require exactly
    // one completed zlib stream with the declared scanlines before decoding pixels.
    let mut buf = vec![0; scanline_bytes + 1];
    let mut zlib = Decompress::new(true);
    if zlib
        .decompress(&idat, &mut buf, FlushDecompress::Finish)
        .map_err(|_| InvalidRoomIconPng)?
        != Status::StreamEnd
        || zlib.total_out() != scanline_bytes as u64
        || zlib.total_in() != idat.len() as u64
    {
        return Err(InvalidRoomIconPng);
    }

    let mut options = png::DecodeOptions::default();
    options.set_ignore_adler32(false);
    options.set_ignore_crc(false);
    options.set_skip_ancillary_crc_failures(false);
    let mut decoder = png::Decoder::new_with_options(Cursor::new(bytes), options);
    decoder.set_limits(png::Limits { bytes: 512 * 1024 });
    let mut reader = decoder.read_info().map_err(|_| InvalidRoomIconPng)?;
    buf.truncate(w * h * 4);
    let frame = reader
        .next_frame(&mut buf)
        .map_err(|_| InvalidRoomIconPng)?;
    if frame.buffer_size() != buf.len() {
        return Err(InvalidRoomIconPng);
    }
    reader.finish().map_err(|_| InvalidRoomIconPng)?;
    Ok(dimensions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;

    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc32fast::hash(&out[start..]).to_be_bytes());
    }

    fn zlib(scanlines: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(scanlines).unwrap();
        encoder.finish().unwrap()
    }

    // 1 x 1 RGBA8 with no interlace.
    const IHDR: [u8; 13] = [0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0];

    fn png(ihdr: &[u8], extra: Option<(&[u8; 4], &[u8])>, idats: &[&[u8]]) -> Vec<u8> {
        let mut bytes = SIGNATURE.to_vec();
        chunk(&mut bytes, b"IHDR", ihdr);
        if let Some((kind, data)) = extra {
            chunk(&mut bytes, kind, data);
        }
        for idat in idats {
            chunk(&mut bytes, b"IDAT", idat);
        }
        chunk(&mut bytes, b"IEND", &[]);
        bytes
    }

    #[test]
    fn accepts_encoder_rgba8_and_canonical_chunk_boundaries() {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 256, 256);
        encoder.set_color(png::ColorType::Rgba);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&vec![0; 256 * 256 * 4]).unwrap();
        writer.finish().unwrap();
        assert_eq!(validate_canonical_png(&bytes), Ok((256, 256)));

        let compressed = zlib(&[0, 1, 2, 3, 4]);
        let (left, right) = compressed.split_at(3);
        let mut idats = vec![left, right];
        idats.resize(126, &[]);
        assert_eq!(
            validate_canonical_png(&png(&IHDR, None, &idats)),
            Ok((1, 1))
        );
        idats.push(&[]);
        assert!(validate_canonical_png(&png(&IHDR, None, &idats)).is_err());
    }

    #[test]
    fn rejects_noncanonical_headers_chunks_and_container_lengths() {
        let compressed = zlib(&[0, 1, 2, 3, 4]);
        for (byte, value) in [
            (3, 0),
            (2, 2),
            (6, 2),
            (8, 16),
            (9, 3),
            (10, 1),
            (11, 1),
            (12, 1),
        ] {
            let mut ihdr = IHDR;
            ihdr[byte] = value;
            assert!(
                validate_canonical_png(&png(&ihdr, None, &[&compressed])).is_err(),
                "IHDR byte {byte}"
            );
        }
        for kind in [
            b"IHDR", b"PLTE", b"tRNS", b"acTL", b"fcTL", b"fdAT", b"eXIf", b"tEXt", b"zTXt",
            b"iTXt", b"ruSt",
        ] {
            assert!(
                validate_canonical_png(&png(&IHDR, Some((kind, &[])), &[&compressed])).is_err(),
                "{kind:?}"
            );
        }
        assert!(validate_canonical_png(&png(&IHDR, None, &[])).is_err());
        let mut bytes = png(&IHDR, None, &[&compressed]);
        for end in 0..bytes.len() {
            assert!(
                validate_canonical_png(&bytes[..end]).is_err(),
                "truncated to {end}"
            );
        }
        bytes.push(0);
        assert!(validate_canonical_png(&bytes).is_err());
        let mut bytes = png(&IHDR, None, &[&compressed]);
        bytes[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(validate_canonical_png(&bytes).is_err());

        let mut oversized = Vec::new();
        let mut encoder = png::Encoder::new(&mut oversized, 256, 128);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_compression(png::Compression::NoCompression);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&vec![0; 256 * 128 * 4]).unwrap();
        writer.finish().unwrap();
        assert!(oversized.len() > MAX_ROOM_ICON_BYTES);
        assert!(validate_canonical_png(&oversized).is_err());
    }

    #[test]
    fn rejects_corrupt_checksums_and_inexact_zlib_streams() {
        let compressed = zlib(&[0, 1, 2, 3, 4]);
        let valid = png(&IHDR, None, &[&compressed]);
        // Flip IHDR, IDAT, and IEND CRCs independently, leaving payload valid.
        for offset in [32, valid.len() - 13, valid.len() - 1] {
            let mut bytes = valid.clone();
            bytes[offset] ^= 1;
            assert!(validate_canonical_png(&bytes).is_err(), "CRC byte {offset}");
        }
        let mut bad_adler = compressed.clone();
        *bad_adler.last_mut().unwrap() ^= 1;
        let mut trailing = compressed.clone();
        trailing.push(0);
        // CRC is rebuilt in each case; these failures are inside the IDAT payload.
        for bad in [
            bad_adler,
            trailing,
            compressed[..compressed.len() - 1].to_vec(),
            zlib(&[0, 1, 2, 3]),
            zlib(&[0, 1, 2, 3, 4, 5]),
            zlib(&[5, 1, 2, 3, 4]), // invalid row filter
        ] {
            assert!(validate_canonical_png(&png(&IHDR, None, &[&bad])).is_err());
        }
    }
}
