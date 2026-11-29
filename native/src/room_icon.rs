//! Bounded import and verification of untrusted room images (off the UI thread).
use std::{
    fs::OpenOptions,
    io::{Cursor, Read},
    path::Path,
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ddg_agents_proto::{
    host::{
        MAX_ROOM_ICON_B64_BYTES, MAX_ROOM_ICON_BYTES, MAX_ROOM_ICON_DIM, RoomIconGetResult,
        RoomIconMeta,
    },
    room_icon::{is_room_icon_sha256, validate_canonical_png},
};
use gpui::RenderImage;
use image::{
    AnimationDecoder, DynamicImage, ImageDecoder, Limits, RgbaImage,
    codecs::{ico::IcoDecoder, jpeg::JpegDecoder, png::PngDecoder, webp::WebPDecoder},
    imageops::FilterType,
};
use resvg::{tiny_skia, usvg};
use sha2::{Digest, Sha256};
use unicode_segmentation::UnicodeSegmentation;

const FILE_LIMIT: usize = 8 * 1024 * 1024;
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
const REJECTED: &str = "Invalid or unsupported room image. Choose a PNG, JPEG, WebP, SVG, or ICO within the size limits.";
const COLORS: [u32; 8] = [
    0x3b6de0, 0xc03d78, 0x15816c, 0xb8531b, 0x6d56d8, 0x238247, 0xb54556, 0x20799a,
];

type Checked<T> = Result<T, ()>;

#[derive(Clone, Copy)]
enum RasterBudget {
    Source,
    Icon,
}

impl RasterBudget {
    fn limits(self) -> Limits {
        let (dimension, mib) = match self {
            Self::Source => (4096, 64),
            Self::Icon => (u32::from(MAX_ROOM_ICON_DIM), 16),
        };
        let mut limits = Limits::default();
        limits.max_image_width = Some(dimension);
        limits.max_image_height = Some(dimension);
        limits.max_alloc = Some(mib * 1024 * 1024);
        limits
    }

    fn check(self, decoder: &mut impl ImageDecoder) -> Checked<()> {
        let (w, h) = decoder.dimensions();
        let limits = self.limits();
        if w == 0
            || h == 0
            || matches!(self, Self::Source) && w.max(h) > w.min(h).saturating_mul(16)
            || decoder.total_bytes() > limits.max_alloc.unwrap()
        {
            return Err(());
        }
        decoder.set_limits(limits).map_err(|_| ())
    }
}

pub(crate) fn initial(label: &str) -> String {
    label
        .trim()
        .graphemes(true)
        .find(|g| !g.chars().all(|c| c.is_whitespace() || c.is_control()))
        .map_or_else(|| "?".into(), str::to_uppercase)
}

pub(crate) fn color(room_id: &str) -> u32 {
    let hash = room_id.bytes().fold(0xcbf29ce484222325_u64, |h, byte| {
        (h ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    COLORS[(hash % COLORS.len() as u64) as usize]
}

pub(crate) struct PreparedRoomIcon {
    pub png: Vec<u8>,
    pub meta: RoomIconMeta,
    pub preview: Arc<RenderImage>,
}

fn bgra(mut pixels: RgbaImage) -> RgbaImage {
    for rgba in pixels.as_chunks_mut::<4>().0 {
        rgba.swap(0, 2);
    }
    pixels
}

pub(crate) fn read(path: &Path) -> Result<PreparedRoomIcon, &'static str> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Opening an untrusted FIFO must not block before the FD type check.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|_| "Could not open the selected image.")?;
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Err("Choose a regular image file.");
    }
    let mut bytes = Vec::new();
    file.take((FILE_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read the selected image.")?;
    prepare(&bytes).map_err(|()| REJECTED)
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn valid_meta(meta: &RoomIconMeta) -> bool {
    meta.mime == "image/png"
        && is_room_icon_sha256(&meta.sha256)
        && (1..=MAX_ROOM_ICON_DIM).contains(&meta.width)
        && (1..=MAX_ROOM_ICON_DIM).contains(&meta.height)
        && (1..=MAX_ROOM_ICON_BYTES as u32).contains(&meta.bytes)
}

// Return pixels, not a GPUI image: the UI first checks the live request/room identity.
pub(crate) fn verify_download(
    expected: &RoomIconMeta,
    result: RoomIconGetResult,
) -> Checked<RgbaImage> {
    if !valid_meta(expected)
        || result.icon != *expected
        || result.data_b64.len() > MAX_ROOM_ICON_B64_BYTES
    {
        return Err(());
    }
    let bytes = STANDARD.decode(result.data_b64).map_err(|_| ())?;
    if bytes.len() != expected.bytes as usize
        || sha256(&bytes) != expected.sha256
        || validate_canonical_png(&bytes).map_err(|_| ())? != (expected.width, expected.height)
    {
        return Err(());
    }
    read_png(&bytes, RasterBudget::Icon).map(bgra)
}

pub(crate) fn downloaded(pixels: RgbaImage) -> Arc<RenderImage> {
    Arc::new(RenderImage::new([image::Frame::new(pixels)]))
}

fn prepare(bytes: &[u8]) -> Checked<PreparedRoomIcon> {
    if bytes.len() > FILE_LIMIT {
        return Err(());
    }
    let budget = RasterBudget::Source;
    let pixels = if bytes.starts_with(PNG) {
        read_png(bytes, budget)?
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        decode(
            JpegDecoder::new(Cursor::new(bytes)).map_err(|_| ())?,
            budget,
        )?
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        // WebPDecoder::read_image composites frame zero for an animated source.
        decode(
            WebPDecoder::new(Cursor::new(bytes)).map_err(|_| ())?,
            budget,
        )?
    } else if bytes.starts_with(b"\0\0\x01\0") {
        read_ico(bytes)?
    } else {
        read_svg(bytes)?
    };
    for size in [256, 192, 128] {
        let resized;
        let pixels = if pixels.width().max(pixels.height()) > size {
            let (w, h) = pixels.dimensions();
            let largest = w.max(h);
            let fit = |n: u32| ((n * size + largest / 2) / largest).max(1);
            resized = image::imageops::resize(&pixels, fit(w), fit(h), FilterType::Lanczos3);
            &resized
        } else {
            &pixels
        };
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, pixels.width(), pixels.height());
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|_| ())?;
        writer.write_image_data(pixels.as_raw()).map_err(|_| ())?;
        writer.finish().map_err(|_| ())?;
        if png.len() <= MAX_ROOM_ICON_BYTES {
            let (width, height) = validate_canonical_png(&png).map_err(|_| ())?;
            let meta = RoomIconMeta {
                sha256: sha256(&png),
                mime: "image/png".into(),
                width,
                height,
                bytes: png.len() as u32,
            };
            return Ok(PreparedRoomIcon {
                png,
                meta,
                preview: downloaded(bgra(pixels.clone())),
            });
        }
    }
    Err(())
}

fn decode(mut decoder: impl ImageDecoder, budget: RasterBudget) -> Checked<RgbaImage> {
    budget.check(&mut decoder)?;
    DynamicImage::from_decoder(decoder)
        .map(DynamicImage::into_rgba8)
        .map_err(|_| ())
}

fn read_png(data: &[u8], budget: RasterBudget) -> Checked<RgbaImage> {
    let mut decoder =
        PngDecoder::with_limits(Cursor::new(data), budget.limits()).map_err(|_| ())?;
    budget.check(&mut decoder)?;
    if decoder.is_apng().map_err(|_| ())? {
        let apng = decoder.apng().map_err(|_| ())?;
        return apng
            .into_frames()
            .next()
            .ok_or(())?
            .map(image::Frame::into_buffer)
            .map_err(|_| ());
    }
    DynamicImage::from_decoder(decoder)
        .map(DynamicImage::into_rgba8)
        .map_err(|_| ())
}

fn read_ico(bytes: &[u8]) -> Checked<RgbaImage> {
    let le16 = |s: &[u8]| u16::from_le_bytes(s.try_into().unwrap());
    let le32 = |s: &[u8]| u32::from_le_bytes(s.try_into().unwrap());
    let count = le16(bytes.get(4..6).ok_or(())?) as usize;
    if !(1..=32).contains(&count) {
        return Err(());
    }
    let end = 6 + 16 * count;
    let dimension = |b: u8| if b == 0 { 256 } else { u32::from(b) };
    type RankedEntry<'a> = ((u32, bool, u16), u32, u32, &'a [u8], &'a [u8]);
    let mut selected: Option<RankedEntry<'_>> = None;
    for entry in bytes.get(6..end).ok_or(())?.as_chunks::<16>().0 {
        let len = le32(&entry[8..12]) as usize;
        let offset = le32(&entry[12..16]) as usize;
        if len == 0 || offset < end {
            return Err(());
        }
        let payload = bytes
            .get(offset..offset.checked_add(len).ok_or(())?)
            .ok_or(())?;
        let (w, h) = (dimension(entry[0]), dimension(entry[1]));
        let rank = (w * h, payload.starts_with(PNG), le16(&entry[6..8]));
        if selected.as_ref().is_none_or(|(best, ..)| rank > *best) {
            selected = Some((rank, w, h, entry, payload));
        }
    }
    let ((_, png, _), w, h, entry, payload) = selected.ok_or(())?;
    if png {
        let dimensions = payload.get(16..24).ok_or(())?;
        let be32 = |s: &[u8]| u32::from_be_bytes(s.try_into().unwrap());
        if be32(&dimensions[..4]) != w || be32(&dimensions[4..]) != h {
            return Err(());
        }
        return read_png(payload, RasterBudget::Icon);
    }
    let dib = payload.get(..40).ok_or(())?;
    if le32(&dib[..4]) != 40
        || le32(&dib[4..8]) != w
        || (le32(&dib[8..12]) as i32).unsigned_abs() != h * 2
        || le16(&dib[12..14]) != 1
        || !matches!(le16(&dib[14..16]), 1 | 4 | 8 | 24 | 32)
        || le32(&dib[16..20]) != 0
    {
        return Err(());
    }
    let mut single = b"\0\0\x01\0\x01\0".to_vec();
    single.extend_from_slice(&entry[..12]);
    single.extend_from_slice(&22_u32.to_le_bytes());
    single.extend_from_slice(payload);
    decode(
        IcoDecoder::new(Cursor::new(single)).map_err(|_| ())?,
        RasterBudget::Icon,
    )
}

fn local_svg_value(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    if [
        "http:",
        "https:",
        "file:",
        "ftp:",
        "data:",
        "javascript:",
        "@import",
        "\\",
        "/*",
    ]
    .iter()
    .any(|pattern| value.contains(pattern))
    {
        return false;
    }
    for url in value.split("url(").skip(1) {
        let Some((target, _)) = url.split_once(')') else {
            return false;
        };
        if !target.trim().trim_matches(['\'', '"']).starts_with('#') {
            return false;
        }
    }
    true
}

fn read_svg(bytes: &[u8]) -> Checked<RgbaImage> {
    if bytes.len() > 512 * 1024 {
        return Err(());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| ())?;
    let doc = roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: 4096,
        },
    )
    .map_err(|_| ())?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" {
        return Err(());
    }
    if let Some(viewbox) = root.attribute("viewBox") {
        let values: Vec<_> = viewbox
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|part| !part.is_empty())
            .take(5)
            .map(str::parse::<f64>)
            .collect::<Result<_, _>>()
            .map_err(|_| ())?;
        let [_, _, w, h] = values.as_slice() else {
            return Err(());
        };
        if !values.iter().all(|n| n.is_finite()) || w.min(*h) <= 0.0 || w.max(*h) / w.min(*h) > 16.0
        {
            return Err(());
        }
    }
    let mut ids = std::collections::HashMap::new();
    let mut uses = Vec::new();
    for n in doc.descendants() {
        if n.is_pi() {
            return Err(());
        }
        if !n.is_element() {
            continue;
        }
        let tag = n.tag_name().name();
        if n.ancestors().filter(|n| n.is_element()).count() > 32
            || matches!(
                tag,
                "script"
                    | "foreignObject"
                    | "image"
                    | "feImage"
                    | "filter"
                    | "iframe"
                    | "embed"
                    | "object"
                    | "audio"
                    | "video"
                    | "a"
                    | "animate"
                    | "animateMotion"
                    | "animateTransform"
                    | "set"
            )
        {
            return Err(());
        }
        if tag == "style"
            && n.descendants()
                .filter(|n| n.is_text())
                .filter_map(|n| n.text())
                .any(|text| !local_svg_value(text))
        {
            return Err(());
        }
        if let Some(id) = n.attribute("id") {
            // Duplicate IDs could make our use validation disagree with usvg.
            if ids.insert(id, n).is_some() {
                return Err(());
            }
        }
        for attr in n.attributes() {
            let value = attr.value();
            if attr.name().to_ascii_lowercase().starts_with("on") || !local_svg_value(value) {
                return Err(());
            }
            if attr.name() == "href" {
                let id = value.strip_prefix('#').ok_or(())?;
                if tag == "use" {
                    uses.push(id);
                }
            }
        }
    }
    let mut expanded = 0;
    for id in uses {
        for n in ids
            .get(id)
            .ok_or(())?
            .descendants()
            .filter(|n| n.is_element())
        {
            expanded += 1;
            if expanded > 2048 || n.tag_name().name() == "use" {
                return Err(());
            }
        }
    }
    let options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    };
    let tree = usvg::Tree::from_str(text, &options).map_err(|_| ())?;
    let (w, h) = (tree.size().width(), tree.size().height());
    if !w.is_finite() || !h.is_finite() || w.min(h) <= 0.0 || w.max(h) / w.min(h) > 16.0 {
        return Err(());
    }
    let scale = 256.0 / w.max(h);
    if !scale.is_finite() {
        return Err(());
    }
    let (out_w, out_h) = (
        (w * scale).round().clamp(1., 256.) as u32,
        (h * scale).round().clamp(1., 256.) as u32,
    );
    let mut pixmap = tiny_skia::Pixmap::new(out_w, out_h).ok_or(())?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let mut bytes = pixmap.take();
    for pixel in bytes.as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        for channel in &mut pixel[..3] {
            *channel = (u32::from(*channel) * 255 + alpha / 2)
                .checked_div(alpha)
                .unwrap_or(0)
                .min(255) as u8;
        }
    }
    RgbaImage::from_raw(out_w, out_h, bytes).ok_or(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{
        ExtendedColorType, ImageEncoder, Rgba,
        codecs::{jpeg::JpegEncoder, webp::WebPEncoder},
    };
    use std::io::Write;

    const SVG: &[u8] = include_bytes!("../tests/fixtures/room-icons/gradient.svg");
    const ANIMATED_WEBP: &[u8] = include_bytes!("../tests/fixtures/room-icons/frame-zero.webp");

    fn png(w: u32, h: u32, pixels: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, w, h);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_color(png::ColorType::Rgba);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(pixels).unwrap();
        writer.finish().unwrap();
        bytes
    }

    fn ico(w: u8, h: u8, payload: &[u8]) -> Vec<u8> {
        let mut result = b"\0\0\x01\0\x01\0".to_vec();
        result.extend_from_slice(&[w, h, 0, 0, 1, 0, 32, 0]);
        result.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        result.extend_from_slice(&22_u32.to_le_bytes());
        result.extend_from_slice(payload);
        result
    }

    fn dib() -> Vec<u8> {
        let mut payload = vec![0; 40];
        payload[0] = 40;
        payload[4] = 1;
        payload[8] = 2;
        payload[12] = 1;
        payload[14] = 32;
        payload.extend_from_slice(&[10, 20, 240, 128, 0, 0, 0, 0]);
        payload
    }

    #[test]
    fn first_grapheme_and_stable_accessible_palette() {
        fn luminance(color: u32) -> f64 {
            [(16, 0.2126), (8, 0.7152), (0, 0.0722)]
                .into_iter()
                .map(|(shift, weight)| {
                    let v = f64::from((color >> shift) & 255) / 255.;
                    weight
                        * if v <= 0.04045 {
                            v / 12.92
                        } else {
                            ((v + 0.055) / 1.055).powf(2.4)
                        }
                })
                .sum()
        }
        for (label, expected) in [
            (" h3", "H"),
            ("닥터", "닥"),
            ("\0 \t지", "지"),
            ("e\u{301}x", "E\u{301}"),
            ("👩‍💻 project", "👩‍💻"),
            ("  \n\0", "?"),
        ] {
            assert_eq!(initial(label), expected);
        }
        assert_eq!(color("hello"), COLORS[3]); // FNV-1a("hello") = a430d84680aabd0b
        for color in COLORS {
            assert!(1.05 / (luminance(color) + 0.05) >= 4.5);
            assert!((luminance(color) + 0.05) / (luminance(0x1e1e1e) + 0.05) >= 3.0);
        }
    }

    #[test]
    fn five_formats_normalize_to_straight_rgba_png_and_bgra_preview() {
        let rgba = [240, 20, 10, 128];
        let png = png(1, 1, &rgba);
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 100)
            .encode(&rgba[..3], 1, 1, ExtendedColorType::Rgb8)
            .unwrap();
        let mut webp = Vec::new();
        WebPEncoder::new_lossless(&mut webp)
            .write_image(&rgba, 1, 1, ExtendedColorType::Rgba8)
            .unwrap();
        for (source, tolerance, pixel) in [
            (png.as_slice(), 0, rgba),
            (&jpeg, 3, [240, 20, 10, 255]),
            (&webp, 0, rgba),
            (ANIMATED_WEBP, 0, [255, 0, 0, 255]),
            (&ico(1, 1, &png), 0, rgba),
            (&ico(1, 1, &dib()), 0, rgba),
        ] {
            let prepared = prepare(source).unwrap();
            let actual = read_png(&prepared.png, RasterBudget::Icon)
                .unwrap()
                .get_pixel(0, 0)
                .0;
            assert!(
                actual
                    .into_iter()
                    .zip(pixel)
                    .all(|(a, b)| a.abs_diff(b) <= tolerance)
            );
            assert_eq!(
                &prepared.preview.as_bytes(0).unwrap()[..4],
                &[actual[2], actual[1], actual[0], actual[3]]
            );
        }
        let square = RgbaImage::from_pixel(256, 256, Rgba(rgba));
        let mut big = Vec::new();
        image::codecs::png::PngEncoder::new(&mut big)
            .write_image(square.as_raw(), 256, 256, ExtendedColorType::Rgba8)
            .unwrap();
        assert_eq!(prepare(&ico(0, 0, &big)).unwrap().meta.width, 256);
        let svg = prepare(SVG).unwrap();
        let pixels = read_png(&svg.png, RasterBudget::Icon).unwrap();
        let left = pixels.get_pixel(1, 120).0;
        let right = pixels.get_pixel(160, 120).0;
        assert!(left[0] > 245 && left[3].abs_diff(128) < 2, "{left:?}");
        assert!(right[2] > right[0], "{right:?}");
        assert_eq!(pixels.get_pixel(245, 120).0, [0; 4]);
    }

    #[test]
    fn animated_png_uses_frame_zero() {
        let mut apng = Vec::new();
        let mut encoder = png::Encoder::new(&mut apng, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_animated(2, 0).unwrap();
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[25, 15, 90, 255]).unwrap();
        writer.write_image_data(&[0, 1, 2, 255]).unwrap();
        writer.finish().unwrap();
        assert!(validate_canonical_png(&apng).is_err());
        assert_eq!(
            prepare(&apng).unwrap().preview.as_bytes(0).unwrap(),
            &[90, 15, 25, 255]
        );
    }

    #[test]
    fn rejects_disallowed_source_shapes_and_external_svg_content() {
        for content in [
            "<filter id='f'/>",
            "<script/>",
            "<?other data?>",
            "<image href='data:bad'/>",
            "<use href='file:bad'/>",
            "<use href='//example.invalid/x'/>",
            "<use href='http://example.invalid/a'/>",
            "<path style='fill:url(relative.svg#paint)'/>",
            "<style>@import 'theme.css';</style>",
            "<g id='cycle'><use href='#cycle'/></g>",
            "<rect onclick='not-allowed'/>",
        ] {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'>{content}</svg>"
            );
            assert!(prepare(svg.as_bytes()).is_err(), "{svg}");
        }
        let oversized_png = png(5000, 1, &vec![0; 5000 * 4]);
        let normal = png(1, 1, &[0; 4]);
        let mut wrong_offset = ico(1, 1, &normal);
        wrong_offset[18] = 255;
        let mut wrong_dib_size = dib();
        wrong_dib_size[4] = 2;
        for data in [
            oversized_png,
            ico(1, 2, &normal),
            ico(1, 1, &wrong_dib_size),
            wrong_offset,
            b"\0\0\x01\0\x21\0".to_vec(),
            b"\xff\xd8\xff".to_vec(),
            vec![0; FILE_LIMIT + 1],
            vec![b' '; 512 * 1024 + 1],
        ] {
            assert!(prepare(&data).is_err());
        }
    }

    #[test]
    fn file_import_uses_magic_and_rejects_nonregular_files() {
        let mut file = tempfile::Builder::new().suffix(".txt").tempfile().unwrap();
        file.write_all(SVG).unwrap();
        assert!(read(file.path()).is_ok());
        let dir = tempfile::tempdir().unwrap();
        assert!(read(dir.path()).is_err());
    }

    #[test]
    fn validates_download_bytes_hash_and_dimensions() {
        let prepared = prepare(&png(1, 1, &[240, 20, 10, 128])).unwrap();
        let fetch = RoomIconGetResult {
            icon: prepared.meta.clone(),
            data_b64: STANDARD.encode(&prepared.png),
        };
        assert!(verify_download(&prepared.meta, fetch.clone()).is_ok());
        let mut wrong = fetch.clone();
        wrong.icon.width = 2;
        assert!(verify_download(&wrong.icon.clone(), wrong).is_err());
        let mut wrong = fetch.clone();
        wrong.icon.bytes += 1;
        assert!(verify_download(&wrong.icon.clone(), wrong).is_err());
        let mut wrong = fetch.clone();
        wrong.icon.sha256 = "a".repeat(64);
        assert!(verify_download(&wrong.icon.clone(), wrong).is_err());
        assert!(
            verify_download(
                &prepared.meta,
                RoomIconGetResult {
                    data_b64: "A".repeat(MAX_ROOM_ICON_B64_BYTES + 1),
                    ..fetch
                }
            )
            .is_err()
        );
    }
}
