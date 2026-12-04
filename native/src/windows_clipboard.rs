use super::{Raw, Representation, single_web_url};
use ddg_attachment_validate::{ClipboardPixels, Error, Format, MAX_ITEMS, MAX_RAW_BYTES};
use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf, ptr, slice};
use windows_sys::Win32::{
    Foundation::{GetLastError, HGLOBAL, SetLastError},
    System::{DataExchange::*, Memory::*, Ole::*},
    UI::Shell::{DROPFILES, DragQueryFileW},
};

struct Clipboard;

impl Clipboard {
    fn open() -> Result<Self, Error> {
        if unsafe { OpenClipboard(ptr::null_mut()) } == 0 {
            return Err(Error::FileAccess);
        }
        Ok(Self)
    }

    // Borrow the HGLOBAL from the open clipboard; never GlobalFree or DragFinish it.
    fn data(&self, format: u32) -> Result<HGLOBAL, Error> {
        let handle = unsafe { GetClipboardData(format) };
        if handle.is_null() {
            Err(Error::FileAccess)
        } else {
            Ok(handle)
        }
    }

    fn with_bytes<T>(
        &self,
        format: u32,
        check_len: impl FnOnce(usize) -> Result<(), Error>,
        read: impl FnOnce(HGLOBAL, &[u8]) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let handle = self.data(format)?;
        let len = unsafe { GlobalSize(handle) };
        check_len(len)?;
        if len == 0 || len > isize::MAX as usize {
            return Err(Error::FileAccess);
        }
        let bytes = unsafe { GlobalLock(handle) }.cast::<u8>();
        if bytes.is_null() {
            return Err(Error::FileAccess);
        }
        struct Locked(HGLOBAL);
        impl Drop for Locked {
            fn drop(&mut self) {
                unsafe { GlobalUnlock(self.0) };
            }
        }
        let _lock = Locked(handle);
        // SAFETY: GlobalSize bounds the live locked block. The borrow cannot escape.
        read(handle, unsafe { slice::from_raw_parts(bytes, len) })
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

pub(super) fn read() -> Result<Raw, Error> {
    let clipboard = Clipboard::open()?;
    let seq = unsafe { GetClipboardSequenceNumber() };
    let result = read_open(&clipboard);
    // Delayed rendering can advance the sequence too; do not publish an uncertain read.
    if unsafe { GetClipboardSequenceNumber() } != seq {
        return Err(Error::FileAccess);
    }
    result
}

const PIXELS: [Representation; 6] = [
    Representation::Encoded(Format::Png),
    Representation::Encoded(Format::Webp),
    Representation::Encoded(Format::Jpeg),
    Representation::Encoded(Format::Jpeg),
    Representation::Pixels(ClipboardPixels::DibV5),
    Representation::Pixels(ClipboardPixels::Dib),
];

fn read_open(clipboard: &Clipboard) -> Result<Raw, Error> {
    let mut pixels = [None; PIXELS.len()];
    let mut text = false;
    let mut rtf = false;
    let mut format = 0;
    loop {
        // Zero denotes either end of enumeration or an OS error.
        unsafe { SetLastError(0) };
        format = unsafe { EnumClipboardFormats(format) };
        match format {
            0 if unsafe { GetLastError() } == 0 => break,
            0 => return Err(Error::FileAccess),
            f if f == u32::from(CF_HDROP) => return files(clipboard),
            f if f == u32::from(CF_DIBV5) => pixels[4] = Some(f),
            f if f == u32::from(CF_DIB) => pixels[5] = Some(f),
            f if [CF_UNICODETEXT, CF_TEXT, CF_OEMTEXT].contains(&(f as u16)) => text = true,
            f if f >= 0xc000 => {
                // Find already registered formats without registering/mutating anything.
                let mut name = [0u16; 256];
                let len =
                    unsafe { GetClipboardFormatNameW(f, name.as_mut_ptr(), name.len() as i32) };
                if len <= 0 {
                    return Err(Error::FileAccess);
                }
                let name = String::from_utf16_lossy(&name[..len as usize]);
                match name.to_ascii_lowercase().as_str() {
                    "png" => pixels[0] = Some(f),
                    "image/webp" => pixels[1] = Some(f),
                    "jfif" => pixels[2] = Some(f),
                    "image/jpeg" => pixels[3] = Some(f),
                    "rich text format" => rtf = true,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    // Windows synthesizes Unicode text from CF_TEXT/CF_OEMTEXT when needed.
    let text = text
        .then(|| {
            clipboard.with_bytes(
                u32::from(CF_UNICODETEXT),
                bound_auxiliary_data,
                |_, bytes| unicode_text(bytes),
            )
        })
        .transpose()?;
    let selected = pixels
        .into_iter()
        .zip(PIXELS)
        .find_map(|(fmt, repr)| fmt.map(|fmt| (fmt, repr)));
    if let Some((format, repr)) = selected
        && !rtf
        && text.as_deref().is_none_or(single_web_url)
    {
        return clipboard.with_bytes(
            format,
            |len| repr.check_len(len),
            |_, bytes| Ok(Raw::Image(repr, bytes.to_vec())),
        );
    }
    Ok(match text {
        Some(text) => Raw::Text(text),
        None if rtf => Raw::Text(String::new()),
        None => Raw::Empty,
    })
}

fn bound_auxiliary_data(len: usize) -> Result<(), Error> {
    if len > MAX_RAW_BYTES {
        Err(Error::FileAccess)
    } else {
        Ok(())
    }
}

fn unicode_text(bytes: &[u8]) -> Result<String, Error> {
    let mut units = bytes
        .chunks_exact(2)
        .map(|word| u16::from_le_bytes([word[0], word[1]]));
    let mut ended = false;
    let text = char::decode_utf16(units.by_ref().take_while(|&unit| {
        ended = unit == 0;
        !ended
    }))
    .collect::<Result<String, _>>()
    .map_err(|_| Error::FileAccess)?;
    if !ended {
        return Err(Error::FileAccess);
    }
    Ok(text)
}

fn files(clipboard: &Clipboard) -> Result<Raw, Error> {
    clipboard.with_bytes(u32::from(CF_HDROP), bound_auxiliary_data, |drop, bytes| {
        let count = drop_count(bytes)?;
        query_files(drop, count)
    })
}

// Check the header and list are in bounds before letting the shell traverse it.
fn drop_count(bytes: &[u8]) -> Result<usize, Error> {
    let header = bytes
        .get(..size_of::<DROPFILES>())
        .ok_or(Error::FileAccess)?;
    let offset = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
    let wide = header[16..20] != [0; 4];
    if offset < header.len() || (wide && offset % 2 != 0) {
        return Err(Error::FileAccess);
    }
    let list = bytes.get(offset..).ok_or(Error::FileAccess)?;
    let mut count = 0;
    let mut in_path = false;
    for unit in list.chunks_exact(if wide { 2 } else { 1 }) {
        if unit.iter().any(|&b| b != 0) {
            if !in_path && count == MAX_ITEMS {
                return Err(Error::TooManyItems);
            }
            in_path = true;
        } else if !in_path {
            return if count == 0 {
                Err(Error::FileAccess)
            } else {
                Ok(count)
            };
        } else {
            count += 1;
            in_path = false;
        }
    }
    Err(Error::FileAccess)
}

fn query_files(drop: HGLOBAL, count: usize) -> Result<Raw, Error> {
    if unsafe { DragQueryFileW(drop, u32::MAX, ptr::null_mut(), 0) } as usize != count {
        return Err(Error::FileAccess);
    }
    let mut paths = Vec::with_capacity(count);
    for index in 0..count as u32 {
        let len = unsafe { DragQueryFileW(drop, index, ptr::null_mut(), 0) };
        // Extended Win32 paths top out at 32,767 UTF-16 units including the terminator.
        if len == 0 || len >= 32_767 {
            return Err(Error::UnsafePath);
        }
        // One extra unit detects a path that grew between the size query and the copy.
        let mut path = vec![u16::MAX; len as usize + 2];
        let copied = unsafe { DragQueryFileW(drop, index, path.as_mut_ptr(), len + 2) };
        if copied != len || path[len as usize] != 0 || path[..len as usize].contains(&0) {
            return Err(Error::FileAccess);
        }
        paths.push(PathBuf::from(OsString::from_wide(&path[..len as usize])));
    }
    if unsafe { DragQueryFileW(drop, u32::MAX, ptr::null_mut(), 0) } as usize != count {
        return Err(Error::FileAccess);
    }
    Ok(Raw::Files(paths))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_header_count_and_double_terminator_are_checked() {
        let mut bytes = [0u8; size_of::<DROPFILES>()].to_vec();
        bytes[0] = bytes.len() as u8;
        assert_eq!(drop_count(&bytes), Err(Error::FileAccess));
        bytes.extend_from_slice(b"a.png\0b.png\0");
        assert_eq!(drop_count(&bytes), Err(Error::FileAccess));
        bytes.push(0);
        assert_eq!(drop_count(&bytes), Ok(2));
        bytes.truncate(size_of::<DROPFILES>());
        bytes[16] = 1;
        for _ in 0..9 {
            bytes.extend_from_slice(&[b'a', 0, 0, 0]);
        }
        assert_eq!(drop_count(&bytes), Err(Error::TooManyItems));
    }

    #[test]
    fn drag_query_preserves_synthetic_hdrop_order() {
        let mut bytes = [0u8; size_of::<DROPFILES>()].to_vec();
        bytes[0] = bytes.len() as u8;
        bytes[16] = 1;
        let paths = [r"C:\fixture\z space.png", r"C:\fixture\a.webp"];
        for path in paths {
            bytes.extend(path.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
        }
        bytes.extend([0; 2]);
        let count = drop_count(&bytes).unwrap();
        // This allocation is test-owned and never published to the clipboard.
        struct Owned(HGLOBAL);
        impl Drop for Owned {
            fn drop(&mut self) {
                unsafe { windows_sys::Win32::Foundation::GlobalFree(self.0) };
            }
        }
        let handle = Owned(unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) });
        assert!(!handle.0.is_null());
        let dest = unsafe { GlobalLock(handle.0) }.cast::<u8>();
        assert!(!dest.is_null());
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), dest, bytes.len());
            GlobalUnlock(handle.0);
        }
        let Raw::Files(actual) = query_files(handle.0, count).unwrap() else {
            panic!("expected a file list");
        };
        assert_eq!(actual, paths.map(PathBuf::from));
        assert!(matches!(
            query_files(handle.0, count + 1),
            Err(Error::FileAccess)
        ));
    }

    #[test]
    fn unicode_text_requires_a_complete_terminated_string() {
        assert_eq!(unicode_text(&[b'x', 0, 0, 0, 0xff]).unwrap(), "x");
        assert_eq!(unicode_text(&[b'x', 0]), Err(Error::FileAccess));
        assert_eq!(unicode_text(&[0, 0xd8, 0, 0]), Err(Error::FileAccess));
    }
}
