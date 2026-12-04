use super::*;
use std::{io::Cursor, path::Path};

fn png_pixel(c: u8) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
    encoder.set_color(png::ColorType::Rgba);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&[c, 2, 3, 4])
        .unwrap();
    bytes
}

fn jpeg() -> Vec<u8> {
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut bytes)
        .encode(&[200; 16 * 16 * 3], 16, 16, image::ExtendedColorType::Rgb8)
        .unwrap();
    bytes
}

fn webp() -> Vec<u8> {
    let mut bytes = Vec::new();
    image_webp::WebPEncoder::new(&mut bytes)
        .encode(&[1, 2, 3, 4], 1, 1, image_webp::ColorType::Rgba8)
        .unwrap();
    bytes
}

#[test]
fn snapshots_are_ordered_owned_and_atomic() {
    assert!(snapshot_bytes(vec![]).unwrap().is_empty());
    let item = png_pixel(12);
    assert_eq!(
        snapshot_bytes(vec![(Format::Png, item.clone())]).unwrap()[0].bytes(),
        item
    );
    let batch = snapshot_bytes((0..8).map(|c| (Format::Png, png_pixel(c))).collect()).unwrap();
    assert_eq!(batch.len(), 8);
    for (c, item) in batch.iter().enumerate() {
        assert_eq!(item.bytes(), png_pixel(c as u8));
        assert_eq!(
            item.metadata().sha256,
            <[u8; 32]>::from(sha2::Sha256::digest(item.bytes()))
        );
    }
    assert_eq!(
        snapshot_bytes(vec![(Format::Png, vec![]); 9]).unwrap_err(),
        Error::TooManyItems
    );
    assert_eq!(
        snapshot_bytes(vec![
            (Format::Png, item),
            (Format::Png, b"%PDF-1.7\n%%EOF".to_vec())
        ])
        .unwrap_err(),
        Error::UnsupportedFormat
    );
}

#[test]
fn byte_and_dimension_boundaries() {
    for n in [MAX_FILE_BYTES - 1, MAX_FILE_BYTES, MAX_FILE_BYTES + 1] {
        assert_eq!(check_sizes([n]).is_ok(), n <= MAX_FILE_BYTES);
    }
    for n in [MAX_BATCH_BYTES - 1, MAX_BATCH_BYTES, MAX_BATCH_BYTES + 1] {
        assert_eq!(
            check_sizes(
                [MAX_FILE_BYTES; 3]
                    .into_iter()
                    .chain([n - 3 * MAX_FILE_BYTES])
            )
            .is_ok(),
            n <= MAX_BATCH_BYTES
        );
    }
    for n in [8191, 8192, 8193] {
        assert_eq!(check_dimensions(n, 1).is_ok(), n <= 8192);
        assert_eq!(check_dimensions(1, n).is_ok(), n <= 8192);
    }
    // Nearest points around the exact boundary in this row width.
    assert!(check_dimensions(4096, 8191).is_ok());
    assert_eq!(check_dimensions(4096, 8192), Ok(MAX_PIXELS));
    assert_eq!(check_dimensions(4097, 8192), Err(Error::Dimensions));
    assert_eq!(check_dimensions(0, 1), Err(Error::Dimensions));
}

#[test]
fn formats_decode_and_truncated_bodies_fail() {
    for (kind, mut bytes) in [
        (Format::Png, png_pixel(12)),
        (Format::Jpeg, jpeg()),
        (Format::Webp, webp()),
    ] {
        assert!(validate_bytes(kind, &bytes).is_ok(), "{kind:?}");
        bytes.truncate(bytes.len() - 3);
        assert!(validate_bytes(kind, &bytes).is_err(), "{kind:?}");
    }
    assert_eq!(
        validate_bytes(Format::Jpeg, &png_pixel(12)),
        Err(Error::UnsupportedFormat)
    );
    assert_eq!(
        validate_bytes(Format::Webp, b"GIF89a"),
        Err(Error::UnsupportedFormat)
    );
}

#[test]
fn checksummed_envelopes_cannot_hide_truncated_pixel_streams() {
    let bytes = png_pixel(12);
    let mut out = bytes[..8].to_vec();
    let mut chunks = &bytes[8..];
    while !chunks.is_empty() {
        let len = u32::from_be_bytes(chunks[..4].try_into().unwrap()) as usize;
        if &chunks[4..8] == b"IDAT" {
            let start = out.len();
            out.extend(((len - 4) as u32).to_be_bytes());
            out.extend(&chunks[4..8 + len - 4]);
            out.extend(crc32fast::hash(&out[start + 4..]).to_be_bytes());
        } else {
            out.extend(&chunks[..12 + len]);
        }
        chunks = &chunks[12 + len..];
    }
    assert_eq!(validate_bytes(Format::Png, &out), Err(Error::InvalidImage));
}

#[test]
fn jpeg_early_eoi_does_not_validate_incomplete_entropy() {
    let bytes = jpeg();
    let scan = bytes.windows(2).position(|v| v == [0xff, 0xda]).unwrap();
    let header_len = u16::from_be_bytes(bytes[scan + 2..scan + 4].try_into().unwrap()) as usize;
    for len in 0..(bytes.len() - (scan + 2 + header_len) - 2) {
        let mut truncated = bytes[..scan + 2 + header_len + len].to_vec();
        truncated.extend([0xff, 0xd9]);
        assert_eq!(
            validate_bytes(Format::Jpeg, &truncated),
            Err(Error::InvalidImage),
            "scan bytes {len}"
        );
    }
}

#[test]
fn jpeg_requires_exact_eoi() {
    let bytes = jpeg();
    let without_eoi = &bytes[..bytes.len() - 2];
    assert_eq!(
        validate_bytes(Format::Jpeg, without_eoi),
        Err(Error::InvalidImage)
    );

    let mut bad_eoi = without_eoi.to_vec();
    bad_eoi.extend([0xff, 0xd8]);
    assert_eq!(
        validate_bytes(Format::Jpeg, &bad_eoi),
        Err(Error::InvalidImage)
    );

    let mut trailing = bytes.clone();
    trailing.extend([0, 0xff, 0xd9]);
    assert_eq!(
        validate_bytes(Format::Jpeg, &trailing),
        Err(Error::InvalidImage)
    );

    // An EOI byte pair inside an APP segment is not the end of the image.
    let mut app = bytes[..2].to_vec();
    app.extend([0xff, 0xeb, 0, 4, 0xff, 0xd9]);
    app.extend(&bytes[2..]);
    assert!(validate_bytes(Format::Jpeg, &app).is_ok());
}

// Synthetic 29x21 RGB pattern, encoded by libjpeg-turbo cjpeg (4:2:0);
// restart variants use `-restart 1B`, progressive variants use `-progressive`.
const JPEG_RESTART: &[u8] = include_bytes!("jpeg_fixtures/baseline-restart.jpg");
const JPEG_PROGRESSIVE: &[u8] = include_bytes!("jpeg_fixtures/progressive.jpg");
const JPEG_PROGRESSIVE_RESTART: &[u8] = include_bytes!("jpeg_fixtures/progressive-restart.jpg");

#[test]
fn jpeg_decodes_complete_progressive_and_restart_scans() {
    for bytes in [JPEG_RESTART, JPEG_PROGRESSIVE, JPEG_PROGRESSIVE_RESTART] {
        let metadata = validate_bytes(Format::Jpeg, bytes).unwrap();
        assert_eq!((metadata.width, metadata.height), (29, 21));
    }
}

#[test]
fn jpeg_rejects_partial_progressive_and_restart_scans() {
    for bytes in [JPEG_RESTART, JPEG_PROGRESSIVE, JPEG_PROGRESSIVE_RESTART] {
        // In these fixed fixtures FF DA occurs only at real SOS markers. Cut
        // each scan, including later AC and DC refinements, after one byte.
        for (sos, _) in bytes
            .windows(2)
            .enumerate()
            .filter(|(_, w)| *w == [0xff, 0xda])
        {
            let length = u16::from_be_bytes(bytes[sos + 2..sos + 4].try_into().unwrap());
            let mut incomplete = bytes[..sos + 2 + usize::from(length) + 1].to_vec();
            incomplete.extend([0xff, 0xd9]);
            assert_eq!(
                validate_bytes(Format::Jpeg, &incomplete),
                Err(Error::InvalidImage),
                "SOS at {sos}"
            );
        }
    }
}

#[test]
fn jpeg_requires_restart_at_the_expected_mcu_and_in_sequence() {
    let rst = JPEG_RESTART
        .windows(2)
        .position(|w| w == [0xff, 0xd0])
        .unwrap();
    let mut wrong_number = JPEG_RESTART.to_vec();
    wrong_number[rst + 1] = 0xd1;
    assert_eq!(
        validate_bytes(Format::Jpeg, &wrong_number),
        Err(Error::InvalidImage)
    );
    let mut missing = JPEG_RESTART.to_vec();
    missing.drain(rst..rst + 2);
    assert_eq!(
        validate_bytes(Format::Jpeg, &missing),
        Err(Error::InvalidImage)
    );
}

#[test]
fn jpeg_distinguishes_unsupported_arithmetic_coding() {
    let bytes = include_bytes!("jpeg_fixtures/arithmetic.jpg");
    assert_eq!(
        validate_bytes(Format::Jpeg, bytes),
        Err(Error::UnsupportedFormat)
    );
}

fn riff_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend(tag);
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(data);
    if !data.len().is_multiple_of(2) {
        out.push(0);
    }
}

fn riff(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
    let mut bytes = b"RIFF\0\0\0\0WEBP".to_vec();
    for (ty, data) in chunks {
        riff_chunk(&mut bytes, ty, data);
    }
    let len = bytes.len() as u32 - 8;
    bytes[4..8].copy_from_slice(&len.to_le_bytes());
    bytes
}

#[test]
fn animated_webp_even_if_flag_missing() {
    for (tag, data) in [
        (b"VP8X", &[2, 0, 0, 0, 0, 0, 0, 0, 0, 0][..]),
        (b"ANIM", &[0; 6]),
        (b"ANMF", &[0; 16]),
    ] {
        assert_eq!(
            validate_bytes(Format::Webp, &riff(&[(tag, data)])),
            Err(Error::UnsupportedFormat)
        );
    }
    assert_eq!(
        validate_bytes(Format::Webp, &riff(&[(b"VP8L", &[0x2f, 0, 0, 0, 0])])),
        Err(Error::InvalidImage)
    );
}

#[test]
fn webp_checks_coded_dimensions_not_just_extended_canvas() {
    let bad = riff(&[
        (b"VP8X", &[0; 10]),
        (b"VP8 ", &[0, 0, 0, 0x9d, 1, 0x2a, 1, 32, 1, 0]),
    ]);
    assert_eq!(validate_bytes(Format::Webp, &bad), Err(Error::Dimensions));
}

#[test]
fn byte_limits_apply_to_real_batch_and_file_reads() {
    fn padded(size: usize) -> Vec<u8> {
        let bytes = png_pixel(1);
        let mut out = bytes[..bytes.len() - 12].to_vec();
        let len = size - bytes.len() - 12;
        out.extend((len as u32).to_be_bytes());
        let offset = out.len();
        out.extend(b"vpAg");
        out.resize(out.len() + len, 0);
        out.extend(crc32fast::hash(&out[offset..]).to_be_bytes());
        out.extend(&bytes[bytes.len() - 12..]);
        out
    }
    let dir = fixture_dir();
    let paths: Vec<_> = (0..4)
        .map(|i| dir.path().join(format!("{i}.png")))
        .collect();
    let prefix = padded(MAX_FILE_BYTES);
    for path in &paths[..3] {
        std::fs::write(path, &prefix).unwrap();
    }
    drop(prefix);
    for n in [MAX_BATCH_BYTES - 1, MAX_BATCH_BYTES, MAX_BATCH_BYTES + 1] {
        std::fs::write(&paths[3], padded(n - 3 * MAX_FILE_BYTES)).unwrap();
        let batch = snapshot_files(&paths);
        if n > MAX_BATCH_BYTES {
            assert_eq!(batch.unwrap_err(), Error::BatchTooLarge);
        } else {
            assert_eq!(
                batch
                    .unwrap()
                    .iter()
                    .map(|item| item.bytes().len())
                    .sum::<usize>(),
                n
            );
        }
    }
    std::fs::write(&paths[0], padded(MAX_FILE_BYTES + 1)).unwrap();
    assert_eq!(
        snapshot_files(&paths[..1]).unwrap_err(),
        Error::FileTooLarge
    );
}

fn fixture_dir() -> tempfile::TempDir {
    #[cfg(unix)]
    let parent = std::env::temp_dir().canonicalize().unwrap();
    #[cfg(not(unix))]
    let parent = std::env::temp_dir();
    tempfile::tempdir_in(parent).unwrap()
}

#[test]
fn file_snapshot_keeps_exact_bytes_after_source_changes() {
    let dir = fixture_dir();
    let path = dir.path().join("test.PNG");
    let bytes = png_pixel(10);
    std::fs::write(&path, &bytes).unwrap();
    let snapshot = snapshot_files(&[&path]).unwrap();
    std::fs::write(&path, png_pixel(50)).unwrap();
    assert_eq!(snapshot[0].bytes(), bytes);
    assert!(snapshot_files::<&Path>(&[]).unwrap().is_empty());
    let pdf = dir.path().join("disguised.png");
    std::fs::write(&pdf, b"%PDF-1.7\n%%EOF").unwrap();
    assert_eq!(
        snapshot_files(&[&path, &pdf]).unwrap_err(),
        Error::UnsupportedFormat
    );
    let pdf = dir.path().join("unsupported.pdf");
    assert_eq!(
        snapshot_files(&[&pdf]).unwrap_err(),
        Error::UnsupportedFormat
    );
    let subdir = dir.path().join("dir.png");
    std::fs::create_dir(&subdir).unwrap();
    assert!(snapshot_files(&[&subdir]).is_err());
}

#[cfg(unix)]
#[test]
fn unix_refuses_link_ancestors_and_nonregular_entries() {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    let root = fixture_dir();
    let dir = root.path().join("dir");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("file.png"), png_pixel(10)).unwrap();
    symlink(&dir, root.path().join("alias")).unwrap();
    symlink(dir.join("file.png"), root.path().join("link.png")).unwrap();
    let fifo = root.path().join("fifo.png");
    let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    for path in [
        root.path().join("alias/file.png"),
        root.path().join("link.png"),
        fifo,
    ] {
        assert!(snapshot_files(&[path]).is_err());
    }
}

fn dib(width: i32, height: i32, v5: bool, body: &[u8]) -> Vec<u8> {
    let size = if v5 { 124 } else { 40 };
    let mut b = vec![0; size as usize];
    b[0..4].copy_from_slice(&u32::to_le_bytes(size));
    b[4..8].copy_from_slice(&width.to_le_bytes());
    b[8..12].copy_from_slice(&height.to_le_bytes());
    b[12..14].copy_from_slice(&1u16.to_le_bytes());
    b[14..16].copy_from_slice(&32u16.to_le_bytes());
    b[24..28].copy_from_slice(&1000i32.to_le_bytes());
    b[28..32].copy_from_slice(&2000i32.to_le_bytes());
    if v5 {
        b[16..20].copy_from_slice(&3u32.to_le_bytes());
        for (i, mask) in [0xff0000u32, 0xff00, 0xff, 0xff000000]
            .into_iter()
            .enumerate()
        {
            b[40 + i * 4..44 + i * 4].copy_from_slice(&mask.to_le_bytes());
        }
    }
    b.extend(body);
    b
}

#[test]
fn dib_orientation_alpha_and_resolution() {
    for (height, v5, alpha) in [
        (2, true, [8, 4]),
        (-2, true, [4, 8]),
        (2, false, [255, 255]),
    ] {
        let b = dib(1, height, v5, &[1, 2, 3, 4, 5, 6, 7, 8]);
        let item = snapshot_pixels(
            if v5 {
                ClipboardPixels::DibV5
            } else {
                ClipboardPixels::Dib
            },
            &b,
        )
        .unwrap();
        let mut r = png::Decoder::new(Cursor::new(item.bytes()))
            .read_info()
            .unwrap();
        let dims = r.info().pixel_dims.unwrap();
        assert_eq!((dims.xppu, dims.yppu), (1000, 2000));
        let mut decoded = [0; 8];
        assert_eq!(r.next_frame(&mut decoded).unwrap().height, 2);
        if v5 {
            assert_eq!([decoded[3], decoded[7]], alpha);
        } else {
            assert_eq!(r.info().color_type, png::ColorType::Rgb);
        }
        assert_eq!(decoded[0], if height > 0 { 7 } else { 3 });
    }
}

fn tiff_pixels(width: u32, height: u32) -> Vec<u8> {
    use tiff::{
        encoder::{TiffEncoder, colortype},
        tags::Tag,
    };
    let mut out = Cursor::new(Vec::new());
    let mut tiff = TiffEncoder::new(&mut out).unwrap();
    let mut image = tiff.new_image::<colortype::RGBA8>(width, height).unwrap();
    image.encoder().write_tag(Tag::Orientation, 6u16).unwrap();
    image.encoder().write_tag(Tag::ExtraSamples, 2u16).unwrap();
    image.resolution_unit(tiff::tags::ResolutionUnit::Centimeter);
    image.x_resolution(tiff::encoder::Rational { n: 10, d: 1 });
    image.y_resolution(tiff::encoder::Rational { n: 20, d: 1 });
    image.write_data(&[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
    out.into_inner()
}

#[test]
fn tiff_orientation_alpha_and_resolution() {
    let item = snapshot_pixels(ClipboardPixels::Tiff, &tiff_pixels(2, 1)).unwrap();
    assert_eq!((item.metadata().width, item.metadata().height), (1, 2));
    let mut r = png::Decoder::new(Cursor::new(item.bytes()))
        .read_info()
        .unwrap();
    let dims = r.info().pixel_dims.unwrap();
    assert_eq!((dims.xppu, dims.yppu), (2000, 1000));
    let mut decoded = [0; 8];
    r.next_frame(&mut decoded).unwrap();
    assert_eq!(decoded, [1, 2, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn clipboard_bounds_precede_body_decode() {
    for (w, h) in [(8193, 1), (8192, 4097), (1, i32::MIN)] {
        for (kind, v5) in [
            (ClipboardPixels::Dib, false),
            (ClipboardPixels::DibV5, true),
        ] {
            assert_eq!(
                snapshot_pixels(kind, &dib(w, h, v5, &[])).unwrap_err(),
                Error::Dimensions
            );
        }
    }
    let mut too_large = vec![0; MAX_RAW_BYTES + 1];
    for kind in [
        ClipboardPixels::Dib,
        ClipboardPixels::DibV5,
        ClipboardPixels::Tiff,
    ] {
        assert_eq!(
            snapshot_pixels(kind, &too_large).unwrap_err(),
            Error::RawTooLarge
        );
    }
    too_large.pop();
    assert_ne!(
        snapshot_pixels(ClipboardPixels::Dib, &too_large).unwrap_err(),
        Error::RawTooLarge
    );
    drop(too_large);
    let mut invalid = dib(1, 1, false, &[]);
    assert_eq!(
        snapshot_pixels(ClipboardPixels::Dib, &invalid).unwrap_err(),
        Error::InvalidImage
    );
    invalid[14..16].copy_from_slice(&64u16.to_le_bytes());
    assert_eq!(
        snapshot_pixels(ClipboardPixels::Dib, &invalid).unwrap_err(),
        Error::UnsupportedFormat
    );
    let mut tiff = tiff_pixels(2, 1);
    let i = tiff
        .windows(12)
        .position(|w| w == [0, 1, 4, 0, 1, 0, 0, 0, 2, 0, 0, 0])
        .unwrap();
    tiff[i + 8..i + 12].copy_from_slice(&8193u32.to_le_bytes());
    assert_eq!(
        snapshot_pixels(ClipboardPixels::Tiff, &tiff).unwrap_err(),
        Error::Dimensions
    );
}
