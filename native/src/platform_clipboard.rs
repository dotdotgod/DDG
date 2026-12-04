//! Read only on an explicit paste, after the caller has passed the V1 target/control gate.
use ddg_attachment_validate as validate;
use std::path::PathBuf;
use validate::{ClipboardPixels, Error, Format, Snapshot};

#[cfg(windows)]
#[path = "windows_clipboard.rs"]
mod windows;

pub(super) enum ClipboardRead {
    Empty,
    Text(String),
    Attachments(Result<CapturedAttachments, Error>),
}

pub(super) struct CapturedAttachments(Raw);

impl CapturedAttachments {
    pub(super) fn finish(self) -> Result<Vec<Snapshot>, Error> {
        match self.0 {
            Raw::Files(paths) => validate::snapshot_files(&paths),
            Raw::Image(Representation::Encoded(format), bytes) => {
                validate::snapshot_bytes(vec![(format, bytes)])
            }
            Raw::Image(Representation::Pixels(kind), bytes) => {
                validate::snapshot_pixels(kind, &bytes).map(|image| vec![image])
            }
            Raw::Empty | Raw::Text(_) => unreachable!("not an attachment representation"),
        }
    }
}

pub(super) fn read() -> ClipboardRead {
    #[cfg(target_os = "macos")]
    let raw = mac::read(None);
    #[cfg(windows)]
    let raw = windows::read();
    #[cfg(not(any(target_os = "macos", windows)))]
    let raw = Ok(Raw::Empty);
    classify(raw)
}

#[allow(dead_code)] // Each platform uses only its own pixel containers.
enum Raw {
    Empty,
    Text(String),
    Files(Vec<PathBuf>),
    Image(Representation, Vec<u8>),
}

#[derive(Clone, Copy)]
enum Representation {
    Encoded(Format),
    Pixels(ClipboardPixels),
}

#[cfg(any(windows, test))]
impl Representation {
    fn check_len(self, len: usize) -> Result<(), Error> {
        match self {
            Self::Encoded(_) if len > validate::MAX_FILE_BYTES => Err(Error::FileTooLarge),
            Self::Pixels(_) if len > validate::MAX_RAW_BYTES => Err(Error::RawTooLarge),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
impl CapturedAttachments {
    pub(super) fn fixture(png: Vec<u8>) -> Self {
        Self(Raw::Image(Representation::Encoded(Format::Png), png))
    }

    #[cfg(unix)]
    pub(super) fn file_fixture(temp: &tempfile::TempDir, png: &[u8]) -> Self {
        let files: Vec<_> = ["one.png", "two.png"].into_iter().map(|file| {
            let path = temp.path().canonicalize().unwrap().join(file);
            std::fs::write(&path, png).unwrap();
            path
        }).collect();
        Self(Raw::Files(files))
    }
}

fn classify(raw: Result<Raw, Error>) -> ClipboardRead {
    match raw {
        Ok(Raw::Empty) => ClipboardRead::Empty,
        Ok(Raw::Text(text)) => ClipboardRead::Text(text),
        Ok(Raw::Files(paths)) if paths.is_empty() => ClipboardRead::Empty,
        other => ClipboardRead::Attachments(other.map(CapturedAttachments)),
    }
}

#[cfg(all(test, target_os = "macos"))]
#[derive(Debug)]
enum FinishedRead {
    Empty,
    Text(String),
    Attachments(Result<Vec<Snapshot>, Error>),
}

#[cfg(all(test, target_os = "macos"))]
fn finish(raw: Result<Raw, Error>) -> FinishedRead {
    match classify(raw) {
        ClipboardRead::Empty => FinishedRead::Empty,
        ClipboardRead::Text(text) => FinishedRead::Text(text),
        ClipboardRead::Attachments(result) => {
            FinishedRead::Attachments(result.and_then(CapturedAttachments::finish))
        }
    }
}

// This is a classification hint, never a URL to dereference. Require a literal
// authority and reject whitespace/escapes the URL parser would silently normalize.
fn single_web_url(text: &str) -> bool {
    let text = text.trim();
    let Some((scheme, rest)) = text.split_once("://") else {
        return false;
    };
    (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        && !rest.starts_with('/')
        && !rest
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "\\<>\"`{}|^".contains(c))
        && !rest.as_bytes().iter().enumerate().any(|(i, &b)| {
            b == b'%'
                && !rest
                    .as_bytes()
                    .get(i + 1..i + 3)
                    .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
        })
        && gpui::http_client::Url::parse(text).is_ok_and(|url| url.has_host())
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use std::{
        ffi::{CStr, OsStr, c_char, c_void},
        os::unix::ffi::OsStrExt,
        slice,
    };

    type IsUrl = extern "C" fn(*const u8, usize) -> bool;

    unsafe extern "C" {
        fn ddg_macos_clipboard_read(
            name: *const c_char,
            max_items: usize,
            max_encoded: usize,
            max_raw: usize,
            context: *mut c_void,
            is_url: IsUrl,
            emit: extern "C" fn(*mut c_void, u8, *const u8, usize),
        ) -> u8;
    }

    pub(super) fn read(name: Option<&CStr>) -> Result<Raw, Error> {
        read_with(
            name,
            validate::MAX_FILE_BYTES,
            validate::MAX_RAW_BYTES,
            is_url,
        )
    }

    fn read_with(
        name: Option<&CStr>,
        encoded: usize,
        raw: usize,
        classify: IsUrl,
    ) -> Result<Raw, Error> {
        let mut result = Ok(Raw::Empty);
        // SAFETY: the bridge invokes both callbacks synchronously with live buffers.
        let status = unsafe {
            ddg_macos_clipboard_read(
                name.map_or(std::ptr::null(), CStr::as_ptr),
                validate::MAX_ITEMS,
                encoded,
                raw,
                (&mut result as *mut Result<Raw, Error>).cast(),
                classify,
                emit,
            )
        };
        match status {
            0 => result,
            2 => Err(Error::TooManyItems),
            3 => Err(Error::UnsafePath),
            4 => Err(Error::FileTooLarge),
            5 => Err(Error::RawTooLarge),
            _ => Err(Error::FileAccess),
        }
    }

    extern "C" fn is_url(ptr: *const u8, len: usize) -> bool {
        // SAFETY: Objective-C supplies a live NSData buffer, possibly null when empty.
        len != 0
            && std::str::from_utf8(unsafe { slice::from_raw_parts(ptr, len) })
                .is_ok_and(single_web_url)
    }

    extern "C" fn emit(context: *mut c_void, kind: u8, ptr: *const u8, len: usize) {
        // SAFETY: context points to the read's local result and the bytes are borrowed
        // only for this call. NSData's bytes may be null for length zero.
        let result = unsafe { &mut *context.cast::<Result<Raw, Error>>() };
        let bytes = if len == 0 {
            &[]
        } else {
            unsafe { slice::from_raw_parts(ptr, len) }
        };
        let Ok(raw) = result else { return };
        *result = match kind {
            1 => {
                let path = PathBuf::from(OsStr::from_bytes(bytes));
                match raw {
                    Raw::Empty => Ok(Raw::Files(vec![path])),
                    Raw::Files(paths) => {
                        paths.push(path);
                        return;
                    }
                    _ => Err(Error::FileAccess),
                }
            }
            2 => String::from_utf8(bytes.to_vec())
                .map(Raw::Text)
                .map_err(|_| Error::FileAccess),
            3..=6 => {
                let repr = match kind {
                    3 => Representation::Encoded(Format::Png),
                    4 => Representation::Encoded(Format::Webp),
                    5 => Representation::Encoded(Format::Jpeg),
                    _ => Representation::Pixels(ClipboardPixels::Tiff),
                };
                Ok(Raw::Image(repr, bytes.to_vec()))
            }
            _ => Err(Error::FileAccess),
        };
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use image::{DynamicImage, ImageFormat, RgbImage};
        use std::{cell::Cell, ffi::CString, fs};

        #[repr(C)]
        struct Field {
            item: usize,
            kind: *const c_char,
            bytes: *const u8,
            len: usize,
        }

        unsafe extern "C" {
            fn ddg_clipboard_test_new(name: *mut c_char, cap: usize) -> *mut c_void;
            fn ddg_clipboard_test_release(board: *mut c_void);
            fn ddg_clipboard_test_write(
                board: *mut c_void,
                fields: *const Field,
                count: usize,
            ) -> bool;
            fn ddg_clipboard_test_file_ref(
                path: *const c_char,
                out: *mut c_char,
                cap: usize,
            ) -> bool;
        }

        struct Board {
            handle: *mut c_void,
            name: CString,
        }

        impl Board {
            fn new() -> Self {
                let mut name = [0u8; 256];
                let handle =
                    unsafe { ddg_clipboard_test_new(name.as_mut_ptr().cast(), name.len()) };
                assert!(!handle.is_null());
                Self {
                    handle,
                    name: CStr::from_bytes_until_nul(&name).unwrap().to_owned(),
                }
            }

            fn write(&self, items: &[&[(&CStr, &[u8])]]) {
                let fields: Vec<_> = items
                    .iter()
                    .enumerate()
                    .flat_map(|(item, fields)| {
                        fields.iter().map(move |(kind, bytes)| Field {
                            item,
                            kind: kind.as_ptr(),
                            bytes: bytes.as_ptr(),
                            len: bytes.len(),
                        })
                    })
                    .collect();
                assert!(unsafe {
                    ddg_clipboard_test_write(self.handle, fields.as_ptr(), fields.len())
                });
            }

            fn read(&self) -> FinishedRead {
                finish(read(Some(&self.name)))
            }
        }

        impl Drop for Board {
            fn drop(&mut self) {
                unsafe { ddg_clipboard_test_release(self.handle) };
            }
        }

        const FILE: &CStr = c"public.file-url";
        const TEXT: &CStr = c"public.utf8-plain-text";
        const PNG: &CStr = c"public.png";
        const WEBP: &CStr = c"org.webmproject.webp";
        const JPEG: &CStr = c"public.jpeg";
        const TIFF: &CStr = c"public.tiff";
        const RTF: &CStr = c"public.rtf";

        fn image(format: ImageFormat, width: u32) -> Vec<u8> {
            let mut data = std::io::Cursor::new(Vec::new());
            DynamicImage::ImageRgb8(RgbImage::new(width, 1))
                .write_to(&mut data, format)
                .unwrap();
            data.into_inner()
        }

        fn attachments(read: FinishedRead) -> Vec<Snapshot> {
            match read {
                FinishedRead::Attachments(Ok(snapshots)) => snapshots,
                other => panic!("expected attachments, got {other:?}"),
            }
        }

        #[test]
        fn named_board_files_are_ordered_including_file_references() {
            let dir = tempfile::tempdir().unwrap();
            // The test TMPDIR may start with macOS's /tmp symlink. Use real paths before writing fixtures.
            let dir_path = dir.path().canonicalize().unwrap();
            let png = image(ImageFormat::Png, 2);
            let first = dir_path.join("first #.png");
            fs::write(&first, &png).unwrap();
            let first = gpui::http_client::Url::from_file_path(first).unwrap();
            let jpeg = image(ImageFormat::Jpeg, 3);
            let second = dir_path.join("second.jpg");
            fs::write(&second, &jpeg).unwrap();
            let path = CString::new(second.as_os_str().as_bytes()).unwrap();
            let mut file_ref = [0; 128];
            assert!(unsafe {
                ddg_clipboard_test_file_ref(
                    path.as_ptr(),
                    file_ref.as_mut_ptr().cast(),
                    file_ref.len(),
                )
            });
            let file_ref = CStr::from_bytes_until_nul(&file_ref).unwrap().to_bytes();
            assert!(file_ref.starts_with(b"file:///.file/id="));
            let board = Board::new();
            board.write(&[
                &[
                    (FILE, first.as_str().as_bytes()),
                    (TEXT, b"first #.png"),
                    (PNG, b"bad thumbnail"),
                ],
                &[(FILE, file_ref), (TEXT, b"second.jpg")],
            ]);
            let snapshots = attachments(board.read());
            assert_eq!(
                snapshots.iter().map(Snapshot::bytes).collect::<Vec<_>>(),
                [&png[..], &jpeg[..]]
            );
            assert_eq!(attachments(board.read()).len(), 2); // read only
            let fields = [(FILE, first.as_str().as_bytes())];
            let eight = [&fields[..]; 8];
            board.write(&eight);
            assert_eq!(attachments(board.read()).len(), 8);
        }

        #[test]
        fn named_board_image_priority_and_no_format_fallback() {
            let board = Board::new();
            let png = image(ImageFormat::Png, 1);
            let webp = image(ImageFormat::WebP, 2);
            let jpeg = image(ImageFormat::Jpeg, 3);
            let tiff = image(ImageFormat::Tiff, 4);
            let fields = [
                (TIFF, &tiff[..]),
                (JPEG, &jpeg[..]),
                (WEBP, &webp[..]),
                (PNG, &png[..]),
            ];
            for count in 1..=fields.len() {
                board.write(&[&fields[..count]]);
                let snaps = attachments(board.read());
                assert_eq!(snaps.len(), 1);
                assert_eq!(snaps[0].metadata().width, (5 - count) as u32);
            }
            board.write(&[&[(PNG, b"broken"), (JPEG, &jpeg)]]);
            assert!(matches!(
                board.read(),
                FinishedRead::Attachments(Err(Error::UnsupportedFormat))
            ));
        }

        #[test]
        fn named_board_rtf_and_general_text_override_pixels_but_single_url_does_not() {
            let board = Board::new();
            let url = b"https://example.test/image";
            let png = image(ImageFormat::Png, 1);
            board.write(&[&[(TEXT, url), (PNG, &png)]]);
            assert_eq!(attachments(board.read())[0].bytes(), png);
            let rtf = br"{\rtf1 example}";
            board.write(&[&[(PNG, b"bad"), (RTF, rtf), (TEXT, url)]]);
            assert!(matches!(board.read(), FinishedRead::Text(text) if text.as_bytes() == url));
            board.write(&[&[(PNG, b"bad"), (RTF, rtf)]]);
            assert!(matches!(board.read(), FinishedRead::Text(text) if text == "example"));
            for text in [
                "notes\nmore",
                "https://example.test/ x",
                "",
                "x.png",
                "file:///tmp/x.png",
            ] {
                board.write(&[&[(PNG, b"bad"), (TEXT, text.as_bytes())]]);
                assert!(matches!(board.read(), FinishedRead::Text(found) if found == text));
            }
            for text in ["x.png", "file:///tmp/x.png", "https://example.test/x"] {
                board.write(&[&[(TEXT, text.as_bytes())]]);
                assert!(matches!(board.read(), FinishedRead::Text(found) if found == text));
            }
        }

        #[test]
        fn named_board_pre_copy_count_and_byte_limits() {
            let board = Board::new();
            let item = [(FILE, &b"not even a file URL"[..])];
            let nine = [&item[..]; 9];
            board.write(&nine);
            assert!(matches!(
                board.read(),
                FinishedRead::Attachments(Err(Error::TooManyItems))
            ));
            for (kind, expected) in [(PNG, Error::FileTooLarge), (TIFF, Error::RawTooLarge)] {
                board.write(&[&[(kind, b"invalid image")]]);
                assert!(
                    matches!(read_with(Some(&board.name), 1, 1, is_url), Err(e) if e == expected)
                );
                assert!(matches!(
                    read_with(Some(&board.name), 13, 13, is_url),
                    Ok(Raw::Image(..))
                ));
            }
        }

        #[test]
        fn named_board_rejects_inconsistent_or_invalid_batch_atomically() {
            let board = Board::new();
            assert!(matches!(board.read(), FinishedRead::Empty));
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let first = root.join("ok.png");
            fs::write(&first, image(ImageFormat::Png, 1)).unwrap();
            let first = gpui::http_client::Url::from_file_path(first).unwrap();
            let bad = root.join("wrong.jpg");
            fs::write(&bad, image(ImageFormat::Png, 1)).unwrap();
            let bad = gpui::http_client::Url::from_file_path(bad).unwrap();
            let first = [(FILE, first.as_str().as_bytes())];
            board.write(&[&first, &[(FILE, bad.as_str().as_bytes())]]);
            assert!(matches!(
                board.read(),
                FinishedRead::Attachments(Err(Error::UnsupportedFormat))
            ));
            for url in [
                "file://remote/tmp/x.png",
                "file:///tmp/x%00.png",
                "https://example.test/x.png",
                "/tmp/x.png",
            ] {
                board.write(&[&first, &[(FILE, url.as_bytes())]]);
                assert!(
                    matches!(
                        board.read(),
                        FinishedRead::Attachments(Err(Error::UnsafePath))
                    ),
                    "{url}"
                );
            }
            board.write(&[&first, &[(TEXT, b"ambiguous")]]);
            assert!(matches!(
                board.read(),
                FinishedRead::Attachments(Err(Error::FileAccess))
            ));
            board.write(&[&[(PNG, b"a")], &[(PNG, b"b")]]);
            assert!(matches!(
                board.read(),
                FinishedRead::Attachments(Err(Error::FileAccess))
            ));
        }

        #[test]
        fn named_board_change_during_read_discards_result() {
            thread_local! { static BOARD: Cell<*mut c_void> = const { Cell::new(std::ptr::null_mut()) }; }
            extern "C" fn change(_: *const u8, _: usize) -> bool {
                BOARD.with(|board| unsafe {
                    ddg_clipboard_test_write(board.get(), std::ptr::null(), 0)
                });
                false
            }
            let board = Board::new();
            board.write(&[&[(PNG, b"bad"), (TEXT, b"https://example.test/")]]);
            BOARD.with(|slot| slot.set(board.handle));
            let result = read_with(Some(&board.name), 1024, 1024, change);
            BOARD.with(|slot| slot.set(std::ptr::null_mut()));
            assert!(matches!(result, Err(Error::FileAccess)));
            assert!(matches!(board.read(), FinishedRead::Empty));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_only_a_single_web_url() {
        for url in [
            " https://example.test/a%20b?q=1#c\n",
            "HTTP://localhost:8080",
            "http://[::1]/",
        ] {
            assert!(single_web_url(url), "{url:?}");
        }
        for text in [
            "",
            "x.png",
            "file:///tmp/a.png",
            "https://",
            "https:///a",
            "https://a/b%xx",
            "https://a:99999",
            "https://a https://b",
            "https://a\ncomment",
            "https://a\\b",
        ] {
            assert!(!single_web_url(text), "{text:?}");
        }
    }

    #[test]
    fn bounds_encoded_and_raw_before_copy() {
        for (repr, limit, error) in [
            (
                Representation::Encoded(Format::Png),
                validate::MAX_FILE_BYTES,
                Error::FileTooLarge,
            ),
            (
                Representation::Pixels(ClipboardPixels::Tiff),
                validate::MAX_RAW_BYTES,
                Error::RawTooLarge,
            ),
        ] {
            assert_eq!(repr.check_len(limit), Ok(()));
            assert_eq!(repr.check_len(limit + 1), Err(error));
        }
    }
}
