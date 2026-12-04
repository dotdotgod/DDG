use crate::{Error, Format, MAX_RGBA_BYTES, check_dimensions};
use std::io::Cursor;

#[path = "jpeg_entropy.rs"]
mod jpeg_entropy;

pub(super) fn matches_format(format: Format, bytes: &[u8]) -> bool {
    match format {
        Format::Png => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        Format::Jpeg => bytes.starts_with(b"\xff\xd8"),
        Format::Webp => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
    }
}

pub(super) fn decode(format: Format, bytes: &[u8]) -> Result<(u32, u32), Error> {
    match format {
        Format::Png => decode_png(bytes),
        Format::Jpeg => decode_jpeg(bytes),
        Format::Webp => decode_webp(bytes),
    }
}

fn decode_png(bytes: &[u8]) -> Result<(u32, u32), Error> {
    let mut opts = png::DecodeOptions::default();
    opts.set_ignore_checksums(false);
    opts.set_skip_ancillary_crc_failures(false);
    let mut decoder = png::Decoder::new_with_options(Cursor::new(bytes), opts);
    let info = decoder
        .read_header_info()
        .map_err(|_| Error::InvalidImage)?;
    let dims = (info.width, info.height);
    check_dimensions(dims.0, dims.1)?;
    let expected = if info.interlaced {
        // Adam7 pass origins and strides.
        [
            (0, 0, 8, 8),
            (4, 0, 8, 8),
            (0, 4, 4, 8),
            (2, 0, 4, 4),
            (0, 2, 2, 4),
            (1, 0, 2, 2),
            (0, 1, 1, 2),
        ]
        .into_iter()
        .map(|(x, y, dx, dy)| {
            let w = dims.0.saturating_sub(x).div_ceil(dx);
            let h = dims.1.saturating_sub(y).div_ceil(dy);
            if w == 0 {
                0
            } else {
                info.raw_row_length_from_width(w) * h as usize
            }
        })
        .sum::<usize>()
    } else {
        info.raw_row_length() * dims.1 as usize
    };
    let mut inflater = flate2::Decompress::new(true);
    let mut buffer = [0; 8192];
    let mut ended = false;
    let mut chunks = &bytes[8..];
    loop {
        let header = chunks.get(..8).ok_or(Error::InvalidImage)?;
        let len = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        let (chunk, rest) = chunks[8..]
            .split_at_checked(len)
            .ok_or(Error::InvalidImage)?;
        chunks = rest.get(4..).ok_or(Error::InvalidImage)?;
        match &header[4..8] {
            b"acTL" | b"fcTL" | b"fdAT" => return Err(Error::UnsupportedFormat),
            b"IDAT" => {
                let mut input = chunk;
                while !input.is_empty() {
                    if ended {
                        return Err(Error::InvalidImage);
                    }
                    let before_in = inflater.total_in();
                    let before_out = inflater.total_out();
                    ended = inflater
                        .decompress(input, &mut buffer, flate2::FlushDecompress::None)
                        .map_err(|_| Error::InvalidImage)?
                        == flate2::Status::StreamEnd;
                    let consumed = (inflater.total_in() - before_in) as usize;
                    if inflater.total_out() > expected as u64
                        || (consumed == 0 && inflater.total_out() == before_out)
                    {
                        return Err(Error::InvalidImage);
                    }
                    input = &input[consumed..];
                }
            }
            b"IEND"
                if chunk.is_empty()
                    && chunks.is_empty()
                    && ended
                    && inflater.total_out() == expected as u64 =>
            {
                break;
            }
            b"IEND" => return Err(Error::InvalidImage),
            _ => {}
        }
    }
    let mut r = decoder.read_info().map_err(|_| Error::InvalidImage)?;
    // Row-wise also handles 16-bit and interlaced PNG without an 8-byte/pixel allocation.
    while r
        .next_interlaced_row()
        .map_err(|_| Error::InvalidImage)?
        .is_some()
    {}
    r.finish().map_err(|_| Error::InvalidImage)?;
    Ok(dims)
}

fn decode_jpeg(bytes: &[u8]) -> Result<(u32, u32), Error> {
    use crate::MAX_AXIS;
    use zune_jpeg::{
        JpegDecoder,
        zune_core::{bytestream::ZCursor, options::DecoderOptions},
    };

    let dims = jpeg_entropy::verify(bytes)?;
    let options = DecoderOptions::new_fast()
        .set_strict_mode(true)
        .set_max_width(MAX_AXIS as usize)
        .set_max_height(MAX_AXIS as usize);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode().map_err(|_| Error::InvalidImage)?;
    Ok(dims)
}

fn decode_webp(bytes: &[u8]) -> Result<(u32, u32), Error> {
    let size = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    if size != bytes.len() - 8 {
        return Err(Error::InvalidImage);
    }
    let mut chunks = &bytes[12..];
    let mut image_dims = None;
    let mut canvas_dims = None;
    let mut extended = false;
    let mut alpha = false;
    while !chunks.is_empty() {
        let header = chunks.get(..8).ok_or(Error::InvalidImage)?;
        let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        let (data, rest) = chunks[8..]
            .split_at_checked(len)
            .ok_or(Error::InvalidImage)?;
        match &header[..4] {
            b"ANIM" | b"ANMF" => return Err(Error::UnsupportedFormat),
            b"VP8X" => {
                if data.first().is_some_and(|flags| flags & 2 != 0) {
                    return Err(Error::UnsupportedFormat);
                }
                if chunks.len() != bytes.len() - 12 || len != 10 {
                    return Err(Error::InvalidImage);
                }
                let axis = |i| 1 + u32::from_le_bytes([data[i], data[i + 1], data[i + 2], 0]);
                canvas_dims = Some((axis(4), axis(7)));
                extended = true;
            }
            b"ALPH" if extended && image_dims.is_none() && !alpha => alpha = true,
            b"ALPH" => return Err(Error::InvalidImage),
            b"VP8 " if image_dims.is_none() => {
                let header = data.get(..10).ok_or(Error::InvalidImage)?;
                if header[0] & 1 != 0 || header[3..6] != [0x9d, 1, 0x2a] {
                    return Err(Error::InvalidImage);
                }
                let axis = |i| u32::from(u16::from_le_bytes([header[i], header[i + 1]]) & 0x3fff);
                image_dims = Some((axis(6), axis(8)));
            }
            b"VP8L" if image_dims.is_none() && !alpha => {
                let header = data.get(..5).ok_or(Error::InvalidImage)?;
                let bits = u32::from_le_bytes(header[1..].try_into().unwrap());
                if header[0] != 0x2f || bits >> 29 != 0 {
                    return Err(Error::InvalidImage);
                }
                image_dims = Some((1 + (bits & 0x3fff), 1 + ((bits >> 14) & 0x3fff)));
            }
            b"VP8 " | b"VP8L" => return Err(Error::InvalidImage),
            _ => {}
        }
        chunks = if len % 2 == 1 {
            rest.strip_prefix(&[0]).ok_or(Error::InvalidImage)?
        } else {
            rest
        };
    }
    // The lossy decoder allocates from its own VP8 dimensions, not the VP8X canvas.
    let dims = image_dims.ok_or(Error::InvalidImage)?;
    check_dimensions(dims.0, dims.1)?;
    if canvas_dims.is_some_and(|canvas| canvas != dims) {
        return Err(Error::InvalidImage);
    }
    let mut decoder =
        image_webp::WebPDecoder::new(Cursor::new(bytes)).map_err(|_| Error::InvalidImage)?;
    if decoder.dimensions() != dims {
        return Err(Error::InvalidImage);
    }
    if decoder.is_animated() {
        return Err(Error::UnsupportedFormat);
    }
    if alpha && !decoder.has_alpha() {
        return Err(Error::InvalidImage);
    }
    decoder.set_memory_limit(MAX_RGBA_BYTES);
    let size = decoder
        .output_buffer_size()
        .filter(|&n| n <= MAX_RGBA_BYTES)
        .ok_or(Error::Dimensions)?;
    decoder
        .read_image(&mut vec![0; size])
        .map_err(|_| Error::InvalidImage)?;
    Ok(dims)
}
