//! Client and host input boundary for static image attachments. No clipboard, wire, or GUI I/O.

use sha2::{Digest, Sha256};
use std::{fmt, io::Read, path::Path};

mod encoded;
mod files;
mod pixels;

pub const MAX_ITEMS: usize = 8;
pub const MAX_FILE_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_BATCH_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_RAW_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_AXIS: u32 = 8192;
pub const MAX_PIXELS: usize = 33_554_432;
pub const MAX_RGBA_BYTES: usize = 128 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Png,
    Jpeg,
    Webp,
}

impl Format {
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
        }
    }

    fn from_path(path: &Path) -> Result<Self, Error> {
        match path.extension().and_then(|s| s.to_str()) {
            Some(s) if s.eq_ignore_ascii_case("png") => Ok(Self::Png),
            Some(s) if s.eq_ignore_ascii_case("jpg") || s.eq_ignore_ascii_case("jpeg") => {
                Ok(Self::Jpeg)
            }
            Some(s) if s.eq_ignore_ascii_case("webp") => Ok(Self::Webp),
            _ => Err(Error::UnsupportedFormat),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    TooManyItems,
    UnsupportedFormat,
    InvalidImage,
    FileTooLarge,
    BatchTooLarge,
    RawTooLarge,
    Dimensions,
    UnsafePath,
    FileAccess,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooManyItems => "too many attachments",
            Self::UnsupportedFormat => "unsupported attachment format",
            Self::InvalidImage => "invalid or incomplete image",
            Self::FileTooLarge => "attachment exceeds the file byte limit",
            Self::BatchTooLarge => "attachments exceed the batch byte limit",
            Self::RawTooLarge => "clipboard pixels exceed the input byte limit",
            Self::Dimensions => "image exceeds dimension or pixel limits, or is empty",
            Self::UnsafePath => "attachment path is not a local regular file without links",
            Self::FileAccess => "could not open or read attachment",
        })
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Metadata {
    pub format: Format,
    pub width: u32,
    pub height: u32,
    pub byte_len: usize,
    pub sha256: [u8; 32],
}

pub struct Snapshot {
    metadata: Metadata,
    bytes: Vec<u8>,
}

impl fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Snapshot")
            .field("metadata", &self.metadata)
            .finish_non_exhaustive()
    }
}

impl Snapshot {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }
}

/// Validate a declared format at the host trust boundary; compare returned length and digest
/// to the manifest. The decoded pixels are not returned or substituted for the original bytes.
pub fn validate_bytes(format: Format, bytes: &[u8]) -> Result<Metadata, Error> {
    if !encoded::matches_format(format, bytes) {
        return Err(Error::UnsupportedFormat);
    }
    check_sizes([bytes.len()])?;
    let (width, height) = encoded::decode(format, bytes)?;
    Ok(metadata(format, width, height, bytes))
}

fn metadata(format: Format, width: u32, height: u32, bytes: &[u8]) -> Metadata {
    Metadata {
        format,
        width,
        height,
        byte_len: bytes.len(),
        sha256: Sha256::digest(bytes).into(),
    }
}

/// Preflight count/lengths on the host before receiving data. Zero items are a no-op.
pub fn check_sizes(sizes: impl IntoIterator<Item = usize>) -> Result<(), Error> {
    let mut total = 0;
    for (index, len) in sizes.into_iter().enumerate() {
        if index >= MAX_ITEMS {
            return Err(Error::TooManyItems);
        }
        total = add_size(total, len)?;
    }
    Ok(())
}

fn add_size(total: usize, len: usize) -> Result<usize, Error> {
    if len > MAX_FILE_BYTES {
        return Err(Error::FileTooLarge);
    }
    let total = total + len;
    if total > MAX_BATCH_BYTES {
        return Err(Error::BatchTooLarge);
    }
    Ok(total)
}

fn check_dimensions(width: u32, height: u32) -> Result<usize, Error> {
    if width == 0 || height == 0 || width > MAX_AXIS || height > MAX_AXIS {
        return Err(Error::Dimensions);
    }
    let pixels = width as usize * height as usize;
    if pixels > MAX_PIXELS || pixels * 4 > MAX_RGBA_BYTES {
        return Err(Error::Dimensions);
    }
    Ok(pixels)
}

/// Owned encoded representations, in paste order. No partial result on error.
pub fn snapshot_bytes(items: Vec<(Format, Vec<u8>)>) -> Result<Vec<Snapshot>, Error> {
    if items.len() > MAX_ITEMS {
        return Err(Error::TooManyItems);
    }
    for (format, bytes) in &items {
        if !encoded::matches_format(*format, bytes) {
            return Err(Error::UnsupportedFormat);
        }
    }
    check_sizes(items.iter().map(|(_, bytes)| bytes.len()))?;
    items
        .into_iter()
        .map(|(format, bytes)| {
            let metadata = validate_bytes(format, &bytes)?;
            Ok(Snapshot { metadata, bytes })
        })
        .collect()
}

/// Snapshot absolute OS-provided file paths once, without following any links.
/// The returned bytes and digest come from the same bounded read of an opened file.
pub fn snapshot_files<P: AsRef<Path>>(paths: &[P]) -> Result<Vec<Snapshot>, Error> {
    if paths.len() > MAX_ITEMS {
        return Err(Error::TooManyItems);
    }
    let formats = paths
        .iter()
        .map(|p| Format::from_path(p.as_ref()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut total = 0;
    paths
        .iter()
        .zip(formats)
        .map(|(path, format)| {
            let file = files::open_regular(path.as_ref())?;
            let mut bytes = Vec::new();
            let limit = MAX_FILE_BYTES.min(MAX_BATCH_BYTES - total);
            file.take((limit + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|_| Error::FileAccess)?;
            total = add_size(total, bytes.len())?;
            let metadata = validate_bytes(format, &bytes)?;
            Ok(Snapshot { metadata, bytes })
        })
        .collect()
}

/// OS-specific pixel containers, never accepted as encoded attachments or file extensions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardPixels {
    Tiff,
    Dib,
    DibV5,
}

/// Convert one raw clipboard representation into a bounded, lossless PNG snapshot.
/// Callers must enforce `MAX_RAW_BYTES` before copying any OS-provided buffer.
pub fn snapshot_pixels(kind: ClipboardPixels, raw: &[u8]) -> Result<Snapshot, Error> {
    if raw.len() > MAX_RAW_BYTES {
        return Err(Error::RawTooLarge);
    }
    let (width, height, bytes) = pixels::convert(kind, raw)?;
    Ok(Snapshot {
        metadata: metadata(Format::Png, width, height, &bytes),
        bytes,
    })
}

#[cfg(test)]
mod tests;
