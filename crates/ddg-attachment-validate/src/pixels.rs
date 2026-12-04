use crate::{
    ClipboardPixels, Error, MAX_FILE_BYTES, MAX_RAW_BYTES, MAX_RGBA_BYTES, check_dimensions,
};
use png::{BitDepth, ColorType, PixelDimensions, Unit};
use std::io::{self, Cursor, Write};

pub(super) fn convert(kind: ClipboardPixels, raw: &[u8]) -> Result<(u32, u32, Vec<u8>), Error> {
    match kind {
        ClipboardPixels::Tiff => tiff_png(raw),
        ClipboardPixels::Dib | ClipboardPixels::DibV5 => dib_png(kind, raw),
    }
}

fn ppm(x: u32, y: u32, unit: Unit) -> Option<PixelDimensions> {
    (x != 0 && y != 0).then_some(PixelDimensions {
        xppu: x,
        yppu: y,
        unit,
    })
}

struct LimitedPng {
    bytes: Vec<u8>,
    exceeded: bool,
}

impl Write for LimitedPng {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_FILE_BYTES - self.bytes.len() {
            self.exceeded = true;
            return Err(io::Error::other("PNG exceeds attachment byte limit"));
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// Convert a row at a time to keep conversion scratch independent of image height.
fn encode_png(
    dims: (u32, u32),
    color: ColorType,
    depth: BitDepth,
    phys: Option<PixelDimensions>,
    icc: Option<&[u8]>,
    mut row: impl FnMut(usize, &mut [u8]),
) -> Result<(u32, u32, Vec<u8>), Error> {
    let mut target = LimitedPng {
        bytes: Vec::new(),
        exceeded: false,
    };
    let result = (|| -> Result<(), png::EncodingError> {
        let mut info = png::Info::with_size(dims.0, dims.1);
        info.color_type = color;
        info.bit_depth = depth;
        info.pixel_dims = phys;
        info.icc_profile = icc.map(std::borrow::Cow::Borrowed);
        let mut writer = png::Encoder::with_info(&mut target, info)?.write_header()?;
        let mut stream = writer.stream_writer()?;
        let mut buffer = vec![0; (dims.0 as usize * color.samples() * depth as usize).div_ceil(8)];
        for y in 0..dims.1 as usize {
            row(y, &mut buffer);
            stream.write_all(&buffer)?;
        }
        stream.finish()?;
        writer.finish()
    })();
    if target.exceeded {
        return Err(Error::FileTooLarge);
    }
    result.map_err(|_| Error::InvalidImage)?;
    Ok((dims.0, dims.1, target.bytes))
}

fn tiff_png(raw: &[u8]) -> Result<(u32, u32, Vec<u8>), Error> {
    use tiff::{
        ColorType as T,
        decoder::{Decoder, Limits, ifd::Value},
        tags::{SampleFormat, Tag},
    };
    let mut limits = Limits::default();
    limits.decoding_buffer_size = MAX_RGBA_BYTES;
    limits.intermediate_buffer_size = MAX_RAW_BYTES;
    let mut d = Decoder::new(Cursor::new(raw))
        .map_err(tiff_error)?
        .with_limits(limits);
    let (width, height) = d.dimensions().map_err(tiff_error)?;
    let pixels = check_dimensions(width, height)?;
    if d.more_images() {
        return Err(Error::UnsupportedFormat);
    }
    // Only lossless, in-memory TIFF codecs; TIFF is a pixel source, not a file format here.
    if !matches!(
        d.find_tag_unsigned::<u16>(Tag::Compression)
            .map_err(tiff_error)?
            .unwrap_or(1),
        1 | 5 | 8 | 32773 | 32946
    ) {
        return Err(Error::UnsupportedFormat);
    }
    let ty = d.colortype().map_err(tiff_error)?;
    let color = match ty {
        T::Gray(_) => ColorType::Grayscale,
        T::GrayA(_) => ColorType::GrayscaleAlpha,
        T::RGB(_) => ColorType::Rgb,
        T::RGBA(_) => ColorType::Rgba,
        _ => return Err(Error::UnsupportedFormat),
    };
    let depth = match ty.bit_depth() {
        1 if color == ColorType::Grayscale => BitDepth::One,
        2 if color == ColorType::Grayscale => BitDepth::Two,
        4 if color == ColorType::Grayscale => BitDepth::Four,
        8 => BitDepth::Eight,
        16 => BitDepth::Sixteen,
        _ => return Err(Error::UnsupportedFormat),
    };
    let samples = color.samples();
    let bpp = samples * depth as usize;
    let stride = (width as usize * bpp).div_ceil(8);
    let (chunk_width, mut chunk_height) = d.chunk_dimensions();
    // The last strip is clipped to the image; tiles retain their padded coding stride.
    if d.get_chunk_type() == tiff::decoder::ChunkType::Strip {
        chunk_height = chunk_height.min(height);
    }
    check_dimensions(chunk_width, chunk_height)?;
    let chunk_stride = (chunk_width as usize * bpp).div_ceil(8);
    if chunk_stride * chunk_height as usize > MAX_RGBA_BYTES {
        return Err(Error::Dimensions);
    }
    let layout = d.image_buffer_layout().map_err(tiff_error)?;
    if layout.sample_format != SampleFormat::Uint || layout.planes != 1 {
        return Err(Error::UnsupportedFormat);
    }
    if layout.row_stride.map(std::num::NonZeroUsize::get) != Some(stride)
        || layout.complete_len != stride * height as usize
    {
        return Err(Error::InvalidImage);
    }
    if layout.complete_len > MAX_RGBA_BYTES || (pixels > MAX_RGBA_BYTES / bpp.div_ceil(8)) {
        return Err(Error::Dimensions);
    }
    let o = d
        .find_tag_unsigned::<u16>(Tag::Orientation)
        .map_err(tiff_error)?
        .unwrap_or(1);
    if !(1..=8).contains(&o) {
        return Err(Error::InvalidImage);
    }
    let swap = o >= 5;
    let (dw, dh) = if swap {
        (height, width)
    } else {
        (width, height)
    };
    let (w, h) = (width as usize, height as usize);
    let density = |v: Option<Value>, scale: f64| -> Result<Option<u32>, Error> {
        match v {
            None => Ok(None),
            Some(Value::Rational(n, den)) if den != 0 => {
                let value = (f64::from(n) * scale / f64::from(den)).round();
                if value > f64::from(u32::MAX) {
                    return Err(Error::InvalidImage);
                }
                Ok(Some(value as u32))
            }
            _ => Err(Error::InvalidImage),
        }
    };
    let (scale, unit) = match d
        .find_tag_unsigned::<u16>(Tag::ResolutionUnit)
        .map_err(tiff_error)?
        .unwrap_or(2)
    {
        1 => (1.0, Unit::Unspecified),
        2 => (1.0 / 0.0254, Unit::Meter),
        3 => (100.0, Unit::Meter),
        _ => return Err(Error::InvalidImage),
    };
    let mut x = density(d.find_tag(Tag::XResolution).map_err(tiff_error)?, scale)?;
    let mut y = density(d.find_tag(Tag::YResolution).map_err(tiff_error)?, scale)?;
    if swap {
        std::mem::swap(&mut x, &mut y);
    }
    let phys = x.zip(y).and_then(|(x, y)| ppm(x, y, unit));
    let associated = matches!(
        d.find_tag_unsigned_vec::<u16>(Tag::ExtraSamples)
            .map_err(tiff_error)?
            .as_deref(),
        Some([1])
    );
    let mut ifd = d.image_ifd();
    let icc = if let Some(entry) = ifd.find_entry(Tag::IccProfile) {
        use tiff::tags::Type;
        if !matches!(entry.field_type(), Type::BYTE | Type::UNDEFINED) {
            return Err(Error::InvalidImage);
        }
        let len = usize::try_from(entry.count()).map_err(|_| Error::InvalidImage)?;
        if len > raw.len() {
            return Err(Error::InvalidImage);
        }
        let mut profile = vec![0; len];
        if ifd
            .find_tag_bytes(Tag::IccProfile, &mut profile, 0)
            .map_err(tiff_error)?
            != Some(len)
        {
            return Err(Error::InvalidImage);
        }
        Some(profile)
    } else {
        None
    };
    let mut data = vec![0; layout.complete_len];
    // Chunk layout is checked by the codec against the image and bounded strip/tile buffers.
    d.read_image_bytes(&mut data).map_err(tiff_error)?;
    encode_png((dw, dh), color, depth, phys, icc.as_deref(), |y, row| {
        row.fill(0);
        for x in 0..dw as usize {
            let (sx, sy) = match o {
                1 => (x, y),
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (y, h - 1 - x),
                7 => (w - 1 - y, h - 1 - x),
                8 => (w - 1 - y, x),
                _ => unreachable!(),
            };
            let src = &data[sy * stride..][..stride];
            match depth {
                BitDepth::Sixteen => {
                    let p = &src[sx * bpp / 8..][..bpp / 8];
                    let a = u16::from_ne_bytes(p[p.len() - 2..].try_into().unwrap());
                    for (i, &s) in p.as_chunks::<2>().0.iter().enumerate() {
                        let mut v = u16::from_ne_bytes(s);
                        if associated && i < samples - 1 {
                            v = straight(v.into(), a.into(), 65535) as u16;
                        }
                        let offset = x * bpp / 8 + i * 2;
                        row[offset..offset + 2].copy_from_slice(&v.to_be_bytes());
                    }
                }
                BitDepth::Eight => {
                    let p = &src[sx * samples..][..samples];
                    for (i, &v) in p.iter().enumerate() {
                        row[x * samples + i] = if associated && i < samples - 1 {
                            straight(v.into(), p[samples - 1].into(), 255) as u8
                        } else {
                            v
                        };
                    }
                }
                _ => {
                    let v = (src[sx * bpp / 8] >> (8 - bpp - sx * bpp % 8)) & ((1 << bpp) - 1);
                    row[x * bpp / 8] |= v << (8 - bpp - x * bpp % 8);
                }
            }
        }
    })
}

fn tiff_error(e: tiff::TiffError) -> Error {
    match e {
        tiff::TiffError::UnsupportedError(_) => Error::UnsupportedFormat,
        tiff::TiffError::LimitsExceeded => Error::Dimensions,
        _ => Error::InvalidImage,
    }
}

fn straight(v: u32, a: u32, max: u32) -> u32 {
    (v * max + a / 2).checked_div(a).unwrap_or(0).min(max)
}

fn dib_png(kind: ClipboardPixels, raw: &[u8]) -> Result<(u32, u32, Vec<u8>), Error> {
    let le = |off: usize| -> Result<u32, Error> {
        Ok(u32::from_le_bytes(
            raw.get(off..off + 4)
                .ok_or(Error::InvalidImage)?
                .try_into()
                .unwrap(),
        ))
    };
    let header = le(0)? as usize;
    if !matches!(header, 40 | 52 | 56 | 108 | 124)
        || (kind == ClipboardPixels::DibV5 && header != 124)
    {
        return Err(Error::UnsupportedFormat);
    }
    raw.get(..header).ok_or(Error::InvalidImage)?;
    let width = le(4)? as i32;
    let height = le(8)? as i32;
    let packed = le(12)?;
    if packed as u16 != 1 {
        return Err(Error::InvalidImage);
    }
    let bpp = (packed >> 16) as usize;
    let w = u32::try_from(width).map_err(|_| Error::Dimensions)?;
    let h = height.unsigned_abs();
    check_dimensions(w, h)?;
    let compression = le(16)?;
    if !matches!(
        (compression, bpp),
        (0, 1 | 4 | 8 | 16 | 24 | 32) | (3 | 6, 16 | 32)
    ) {
        return Err(Error::UnsupportedFormat);
    }
    let stride = (w as usize * bpp).div_ceil(32) * 4;
    let body_len = stride * h as usize;
    let size_image = le(20)? as usize;
    if body_len > MAX_RAW_BYTES {
        return Err(Error::RawTooLarge);
    }
    if size_image != 0 && size_image != body_len {
        return Err(Error::InvalidImage);
    }
    let mut masks = if bpp == 16 {
        [0x7c00, 0x03e0, 0x001f, 0]
    } else {
        [0xff0000, 0xff00, 0xff, 0]
    };
    let mut offset = header;
    if compression != 0 {
        if compression == 6 && header == 52 {
            return Err(Error::UnsupportedFormat);
        }
        for (i, v) in masks.iter_mut().enumerate() {
            if i < 3 || header >= 56 || compression == 6 {
                *v = le(40 + i * 4)?;
            }
        }
        if header == 40 {
            offset += if compression == 6 { 16 } else { 12 };
        }
        if compression == 6 && masks[3] == 0 {
            return Err(Error::InvalidImage);
        }
    } else if header >= 56 && le(52)? != 0 && matches!(bpp, 16 | 32) {
        // Use explicitly declared alpha, never the undefined high byte of plain RGB32.
        masks = [le(40)?, le(44)?, le(48)?, le(52)?];
    }
    if bpp == 16 || bpp == 32 {
        let mut used = 0;
        for (i, &mask) in masks.iter().enumerate() {
            if mask == 0 && i == 3 {
                continue;
            }
            let normalized = mask
                .checked_shr(mask.trailing_zeros())
                .ok_or(Error::InvalidImage)?;
            if mask & used != 0
                || u64::from(mask) >= 1u64 << bpp
                || normalized & normalized.wrapping_add(1) != 0
            {
                return Err(Error::InvalidImage);
            }
            used |= mask;
        }
    }
    let used = le(32)? as usize;
    let colors = if bpp <= 8 {
        if used == 0 {
            1 << bpp
        } else if used <= 1 << bpp {
            used
        } else {
            return Err(Error::InvalidImage);
        }
    } else {
        used
    };
    let pal_end = colors
        .checked_mul(4)
        .and_then(|n| offset.checked_add(n))
        .ok_or(Error::InvalidImage)?;
    let table = raw.get(offset..pal_end).ok_or(Error::InvalidImage)?;
    let mut start = pal_end;
    let mut icc = None;
    if header == 124 {
        match le(56)? {
            0x4c494e4b => return Err(Error::UnsupportedFormat), // linked profile: no external I/O
            0x4d424544 => {
                let p = le(112)? as usize;
                let len = le(116)? as usize;
                let end = p.checked_add(len).ok_or(Error::InvalidImage)?;
                if len == 0 || p < pal_end {
                    return Err(Error::InvalidImage);
                }
                icc = Some(raw.get(p..end).ok_or(Error::InvalidImage)?);
                if p == pal_end {
                    start = end;
                } else if p - pal_end < body_len {
                    return Err(Error::InvalidImage);
                }
            }
            _ => {}
        }
    }
    let data = raw
        .get(start..)
        .and_then(|s| s.get(..body_len))
        .ok_or(Error::InvalidImage)?;
    let index = |row: &[u8], x: usize| -> usize {
        usize::from((row[x * bpp / 8] >> (8 - bpp - x * bpp % 8)) & ((1u16 << bpp) - 1) as u8)
    };
    if bpp <= 8
        && data
            .chunks_exact(stride)
            .any(|r| (0..w as usize).any(|x| index(r, x) >= colors))
    {
        return Err(Error::InvalidImage);
    }
    let phys = ppm(
        (le(24)? as i32).max(0) as u32,
        (le(28)? as i32).max(0) as u32,
        Unit::Meter,
    );
    let alpha = (bpp == 16 || bpp == 32) && masks[3] != 0;
    let depth = if (bpp == 16 || bpp == 32) && masks.iter().any(|m| m.count_ones() > 8) {
        BitDepth::Sixteen
    } else {
        BitDepth::Eight
    };
    let channels = if alpha {
        ColorType::Rgba
    } else {
        ColorType::Rgb
    };
    if w as usize * h as usize * channels.samples() * depth as usize / 8 > MAX_RGBA_BYTES {
        return Err(Error::Dimensions);
    }
    let sample = |pixel: u32, mask: u32, target: u64| -> u16 {
        let shift = mask.trailing_zeros();
        let max = u64::from(mask >> shift);
        ((u64::from((pixel & mask) >> shift) * target + max / 2) / max) as u16
    };
    encode_png((w, h), channels, depth, phys, icc, |y, out| {
        let y = if height < 0 { y } else { h as usize - 1 - y };
        let row = &data[y * stride..][..stride];
        let bytes_per_sample = depth as usize / 8;
        for (x, p) in out
            .chunks_exact_mut(channels.samples() * bytes_per_sample)
            .enumerate()
        {
            match bpp {
                1 | 4 | 8 => {
                    let q = &table[index(row, x) * 4..];
                    p.copy_from_slice(&[q[2], q[1], q[0]]);
                }
                24 => {
                    let q = &row[x * 3..];
                    p.copy_from_slice(&[q[2], q[1], q[0]]);
                }
                _ => {
                    let pixel = if bpp == 16 {
                        u32::from(u16::from_le_bytes(row[x * 2..][..2].try_into().unwrap()))
                    } else {
                        u32::from_le_bytes(row[x * 4..][..4].try_into().unwrap())
                    };
                    for (i, c) in p.chunks_exact_mut(bytes_per_sample).enumerate() {
                        if bytes_per_sample == 1 {
                            c[0] = sample(pixel, masks[i], 255) as u8;
                        } else {
                            c.copy_from_slice(&sample(pixel, masks[i], 65535).to_be_bytes());
                        }
                    }
                }
            }
        }
    })
}
