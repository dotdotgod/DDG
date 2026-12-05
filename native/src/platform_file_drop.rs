use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum DropInstallOutcome {
    Installed,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    UnsupportedPlatform,
    NotMainThread,
    WindowClassUnavailable,
    Failed,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum PlatformDropEvent {
    Hover {
        x: f32,
        y: f32,
    },
    Exited,
    Started {
        drop_id: u64,
        x: f32,
        y: f32,
    },
    Completed {
        drop_id: u64,
        paths: Vec<PathBuf>,
        staged_dir: Option<PathBuf>,
    },
    Cancelled {
        drop_id: u64,
    },
}

#[cfg(any(target_os = "macos", test))]
fn install_outcome(code: u8) -> DropInstallOutcome {
    use DropInstallOutcome::*;
    match code {
        0 => Installed,
        1 => NotMainThread,
        2 => WindowClassUnavailable,
        _ => Failed,
    }
}

pub(crate) fn install() -> (
    DropInstallOutcome,
    mpsc::UnboundedReceiver<PlatformDropEvent>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    #[cfg(target_os = "macos")]
    let outcome = macos::install(tx);
    #[cfg(not(target_os = "macos"))]
    let outcome = {
        drop(tx);
        DropInstallOutcome::UnsupportedPlatform
    };
    (outcome, rx)
}

pub(crate) fn is_safe_custom_drop_path(path: &Path) -> bool {
    path.is_absolute()
        && path
            .to_str()
            .is_some_and(|s| !s.chars().any(char::is_control))
}

pub(crate) fn cleanup(staged_dir: &Path) {
    #[cfg(target_os = "macos")]
    if let Some(root) = macos::staging_root() {
        staging::cleanup(&root, staged_dir);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = staged_dir;
}

pub(crate) fn prune() {
    #[cfg(target_os = "macos")]
    if let Some(root) = macos::staging_root() {
        staging::prune(&root);
    }
}

#[cfg(any(target_os = "macos", test))]
mod staging {
    use std::{
        fs,
        path::Path,
        time::{Duration, SystemTime},
    };

    fn batch(root: &Path, dir: &Path) -> Option<fs::Metadata> {
        if dir.parent()? != root || !dir.file_name()?.as_encoded_bytes().starts_with(b"drop-") {
            return None;
        }
        let meta = dir.symlink_metadata().ok()?;
        (meta.is_dir() && dir.canonicalize().ok()? == dir).then_some(meta)
    }

    fn valid_root(root: &Path) -> bool {
        root.symlink_metadata().is_ok_and(|m| m.is_dir())
            && root.canonicalize().is_ok_and(|p| p == root)
    }

    pub(super) fn cleanup(root: &Path, dir: &Path) {
        if valid_root(root) && batch(root, dir).is_some() {
            // remove_dir_all unlinks, rather than traverses, symlinks inside the batch.
            let _ = fs::remove_dir_all(dir);
        }
    }

    pub(super) fn prune(root: &Path) {
        const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
        if !valid_root(root) {
            return;
        }
        let Ok(entries) = root.read_dir() else { return };
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let dir = entry.path();
            if batch(root, &dir)
                .and_then(|m| m.modified().ok())
                .and_then(|mtime| now.duration_since(mtime).ok())
                .is_some_and(|age| age > RETENTION)
            {
                cleanup(root, &dir);
            }
        }
    }
}

#[cfg(all(target_os = "macos", test))]
pub(crate) fn test_batch() -> tempfile::TempDir {
    use std::os::unix::fs::DirBuilderExt;
    let temp = std::env::temp_dir().canonicalize().unwrap();
    let root = temp.join("ddg-file-drops");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&root)
        .unwrap();
    assert_eq!(macos::staging_root().as_ref(), Some(&root));
    tempfile::Builder::new()
        .prefix("drop-test-")
        .tempdir_in(root)
        .unwrap()
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::{
        ffi::{CStr, OsStr, c_char},
        os::unix::ffi::OsStrExt,
        sync::Mutex,
    };

    type Emit = unsafe extern "C" fn(u8, u64, f32, f32, *const *const c_char, usize, *const c_char);
    static EVENTS: Mutex<Option<mpsc::UnboundedSender<PlatformDropEvent>>> = Mutex::new(None);

    unsafe extern "C" {
        fn ddg_file_drop_install(emit: Emit) -> u8;
        fn ddg_file_drop_root(path: *mut c_char) -> bool;
    }

    pub(super) fn install(tx: mpsc::UnboundedSender<PlatformDropEvent>) -> DropInstallOutcome {
        // SAFETY: the native installer rejects non-main calls before changing methods.
        let outcome = install_outcome(unsafe { ddg_file_drop_install(emit) });
        if outcome == DropInstallOutcome::Installed {
            *EVENTS.lock().unwrap() = Some(tx);
        }
        outcome
    }

    pub(super) fn staging_root() -> Option<PathBuf> {
        let mut path = [0; libc::PATH_MAX as usize];
        // SAFETY: caller provides PATH_MAX writable bytes; on success native NUL-terminates.
        unsafe { ddg_file_drop_root(path.as_mut_ptr()).then(|| copy_path(path.as_ptr())) }
    }

    unsafe fn copy_path(path: *const c_char) -> PathBuf {
        // SAFETY: caller guarantees a live NUL-terminated C string.
        PathBuf::from(OsStr::from_bytes(
            unsafe { CStr::from_ptr(path) }.to_bytes(),
        ))
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn ddg_file_drop_cleanup(dir: *const c_char) {
        let _ = std::panic::catch_unwind(|| cleanup(&unsafe { copy_path(dir) }));
    }

    unsafe extern "C" fn emit(
        kind: u8,
        drop_id: u64,
        x: f32,
        y: f32,
        paths: *const *const c_char,
        count: usize,
        staged_dir: *const c_char,
    ) {
        let _ = std::panic::catch_unwind(|| {
            let event = match kind {
                0 => PlatformDropEvent::Hover { x, y },
                1 => PlatformDropEvent::Exited,
                2 => PlatformDropEvent::Started { drop_id, x, y },
                3 => PlatformDropEvent::Completed {
                    drop_id,
                    // SAFETY: native provides a nonempty array of live C strings for Completed.
                    paths: unsafe { std::slice::from_raw_parts(paths, count) }
                        .iter()
                        .map(|p| unsafe { copy_path(*p) })
                        .collect(),
                    staged_dir: (!staged_dir.is_null()).then(|| unsafe { copy_path(staged_dir) }),
                },
                4 => PlatformDropEvent::Cancelled { drop_id },
                _ => return,
            };
            let tx = EVENTS.lock().unwrap().clone();
            let undelivered = match tx {
                Some(tx) => tx.send(event).err().map(|e| e.0),
                None => Some(event),
            };
            if let Some(PlatformDropEvent::Completed {
                staged_dir: Some(dir),
                ..
            }) = undelivered
            {
                cleanup(&dir);
            }
        });
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use image::{DynamicImage, ImageFormat, RgbImage};
        use std::{cell::RefCell, ffi::c_void, io::Cursor};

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
            fn ddg_file_drop_test_finder(name: *const c_char) -> bool;
            fn ddg_file_drop_test_has_board_filenames(name: *const c_char) -> bool;
            fn ddg_file_drop_test_read(name: *const c_char, emit: Emit) -> u8;
            fn ddg_file_drop_test_classify_provider(board: *const c_char) -> u8;
            fn ddg_file_drop_test_promise_result(
                batch: *const c_char,
                outside: *const c_char,
                emit: Emit,
            ) -> u8;
        }

        struct Board {
            handle: *mut c_void,
            name: [c_char; 256],
        }

        impl Board {
            fn new() -> Self {
                let mut name = [0; 256];
                let handle = unsafe { ddg_clipboard_test_new(name.as_mut_ptr(), name.len()) };
                assert!(!handle.is_null());
                Self { handle, name }
            }

            fn write(&self, items: &[(usize, &CStr, &[u8])]) {
                let fields: Vec<_> = items
                    .iter()
                    .map(|&(item, kind, bytes)| Field {
                        item,
                        kind: kind.as_ptr(),
                        bytes: bytes.as_ptr(),
                        len: bytes.len(),
                    })
                    .collect();
                assert!(unsafe {
                    ddg_clipboard_test_write(self.handle, fields.as_ptr(), fields.len())
                });
            }

            fn read(&self) -> (u8, Option<(Vec<PathBuf>, Option<PathBuf>)>) {
                let kind = unsafe { ddg_file_drop_test_read(self.name.as_ptr(), capture) };
                (kind, RESULT.take())
            }
        }

        impl Drop for Board {
            fn drop(&mut self) {
                unsafe { ddg_clipboard_test_release(self.handle) };
            }
        }

        type Extracted = Option<(Vec<PathBuf>, Option<PathBuf>)>;
        thread_local! {
            static RESULT: RefCell<Extracted> = const { RefCell::new(None) };
        }

        unsafe extern "C" fn capture(
            kind: u8,
            _: u64,
            _: f32,
            _: f32,
            paths: *const *const c_char,
            count: usize,
            dir: *const c_char,
        ) {
            if kind == 3 {
                let paths = unsafe { std::slice::from_raw_parts(paths, count) }
                    .iter()
                    .map(|p| unsafe { copy_path(*p) })
                    .collect();
                RESULT.set(Some((
                    paths,
                    (!dir.is_null()).then(|| unsafe { copy_path(dir) }),
                )));
            }
        }

        #[test]
        fn named_url_board_validates_even_when_appkit_synthesizes_filenames() {
            let board = Board::new();
            let url = c"public.file-url";
            board.write(&[
                (0, url, b"file:///tmp/Screen%20Shot.png"),
                (1, url, b"file://localhost/tmp/B.png"),
            ]);
            assert!(unsafe { ddg_file_drop_test_has_board_filenames(board.name.as_ptr()) });
            assert_eq!(
                board.read(),
                (
                    2,
                    Some((
                        vec!["/tmp/Screen Shot.png".into(), "/tmp/B.png".into()],
                        None
                    ))
                )
            );
            for suffix in [
                "file://remote/tmp/b.png",
                "https:///tmp/b.png",
                "file://u:p@localhost/tmp/b.png",
                "file://localhost:9/tmp/b.png",
                "file:///tmp/b?query",
                "file:///tmp/b#fragment",
                "file:///tmp/%00.png",
                "file:///tmp/%0A.png",
                "file:///tmp/%0D.png",
                "file:///tmp/%09.png",
                "file:///tmp/%1B.png",
                "file:///tmp/%7F.png",
                "file:///tmp/%C2%85.png",
            ] {
                board.write(&[
                    (0, url, b"file:///tmp/safe.png"),
                    (1, url, suffix.as_bytes()),
                ]);
                assert_eq!(board.read(), (0, None), "{suffix}");
            }
            board.write(&[
                (0, url, b"file:///tmp/safe.png"),
                (1, c"public.png", b"must not fall back to PNG"),
            ]);
            assert_eq!(board.read(), (0, None));
        }

        #[test]
        fn named_board_passes_finder_marked_urls_and_legacy_only_to_gpui() {
            let board = Board::new();
            board.write(&[
                (0, c"public.file-url", b"file:///tmp/finder.png"),
                (0, c"com.apple.finder.node", b"finder fixture"),
            ]);
            assert!(unsafe { ddg_file_drop_test_has_board_filenames(board.name.as_ptr()) });
            assert_eq!(board.read(), (1, None));

            assert!(unsafe { ddg_file_drop_test_finder(board.name.as_ptr()) });
            assert_eq!(board.read(), (1, None));
        }

        fn pixel_fixture(format: ImageFormat) -> Vec<u8> {
            let mut source = Cursor::new(Vec::new());
            DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 1, image::Rgb([13, 22, 99])))
                .write_to(&mut source, format)
                .unwrap();
            source.into_inner()
        }

        #[test]
        fn named_board_classifies_real_provider_without_fulfillment() {
            let board = Board::new();
            assert_eq!(
                unsafe { ddg_file_drop_test_classify_provider(board.name.as_ptr()) },
                3
            );
        }

        #[test]
        fn promise_result_waits_orders_valid_paths_and_cleans_unsafe_batch() {
            use std::{ffi::CString, fs, os::unix::fs::symlink};
            let batch = test_batch();
            let outside = tempfile::NamedTempFile::new().unwrap();
            let first = batch.path().join("first.png");
            let second = batch.path().join("second.png");
            for path in [&first, &second, &batch.path().join("bad\nname.png")] {
                fs::write(path, b"promise fixture").unwrap();
            }
            symlink(&first, batch.path().join("link.png")).unwrap();
            let directory = CString::new(batch.path().as_os_str().as_bytes()).unwrap();
            let outside_path = CString::new(outside.path().as_os_str().as_bytes()).unwrap();
            PROMISE_EVENTS.with(|events| events.borrow_mut().clear());
            let status = unsafe {
                ddg_file_drop_test_promise_result(
                    directory.as_ptr(),
                    outside_path.as_ptr(),
                    capture_promise,
                )
            };
            assert_eq!(status, 0, "promise harness check {status} failed");
            assert_eq!(
                RESULT.take(),
                Some((vec![first, second], Some(batch.path().into())))
            );
            assert_eq!(PROMISE_EVENTS.take(), [(3, 1), (4, 2)]);
            assert!(!batch.path().exists());
            assert!(outside.path().exists());
        }

        thread_local! {
            static PROMISE_EVENTS: RefCell<Vec<(u8, u64)>> = const { RefCell::new(Vec::new()) };
        }

        unsafe extern "C" fn capture_promise(
            kind: u8,
            drop_id: u64,
            x: f32,
            y: f32,
            paths: *const *const c_char,
            count: usize,
            dir: *const c_char,
        ) {
            PROMISE_EVENTS.with(|events| events.borrow_mut().push((kind, drop_id)));
            unsafe { capture(kind, drop_id, x, y, paths, count, dir) };
        }

        #[test]
        fn named_board_pixels_require_one_item_without_rtf_or_non_url_text() {
            let board = Board::new();
            let tiff = pixel_fixture(ImageFormat::Tiff);
            let png = pixel_fixture(ImageFormat::Png);
            for (kind, text) in [
                (c"public.rtf", b"{\\rtf1 hello}".as_slice()),
                (c"public.utf8-plain-text", b"hello"),
            ] {
                board.write(&[(0, c"public.tiff", &tiff), (0, kind, text)]);
                assert_eq!(board.read(), (0, None));
            }
            board.write(&[(0, c"public.png", &png), (1, c"public.tiff", &tiff)]);
            assert_eq!(board.read(), (0, None));
            board.write(&[
                (0, c"public.png", &png),
                (0, c"public.utf8-plain-text", b"https://example.com/a.png"),
            ]);
            let (kind, result) = board.read();
            assert_eq!(kind, 4);
            cleanup(&result.unwrap().1.unwrap());
        }

        #[test]
        fn named_board_extracts_png_and_converts_tiff_but_rejects_text_and_rtf() {
            let board = Board::new();
            for (format, repr, expected_kind) in [
                (ImageFormat::Png, c"public.png", 4),
                (ImageFormat::Tiff, c"public.tiff", 5),
            ] {
                let mut source = Cursor::new(Vec::new());
                let image = RgbImage::from_pixel(2, 1, image::Rgb([13, 22, 99]));
                DynamicImage::ImageRgb8(image.clone())
                    .write_to(&mut source, format)
                    .unwrap();
                board.write(&[(0, repr, source.get_ref())]);
                let (kind, extracted) = board.read();
                assert_eq!(kind, expected_kind);
                let (paths, dir) = extracted.unwrap();
                let dir = dir.unwrap();
                assert_eq!(paths, [dir.join("image.png")]);
                let data = std::fs::read(&paths[0]).unwrap();
                cleanup(&dir);
                assert!(!dir.exists());
                if format == ImageFormat::Png {
                    assert_eq!(&data, source.get_ref());
                }
                assert_eq!(
                    image::load_from_memory_with_format(&data, ImageFormat::Png)
                        .unwrap()
                        .to_rgb8(),
                    image
                );
            }
            board.write(&[
                (0, c"public.utf8-plain-text", b"/tmp/shot.png"),
                (0, c"public.rtf", b"{\\rtf1 file}"),
            ]);
            assert_eq!(board.read(), (0, None));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DropInstallOutcome::*, *};

    #[test]
    fn maps_status_codes_and_rejects_worker_install() {
        assert_eq!(
            [0, 1, 2, 3, u8::MAX].map(install_outcome),
            [
                Installed,
                NotMainThread,
                WindowClassUnavailable,
                Failed,
                Failed
            ]
        );
        let (outcome, mut events) = std::thread::spawn(install).join().unwrap();
        assert_eq!(
            outcome,
            if cfg!(target_os = "macos") {
                NotMainThread
            } else {
                UnsupportedPlatform
            }
        );
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn validates_absolute_utf8_without_controls() {
        #[cfg(windows)]
        let root = Path::new(r"C:\tmp");
        #[cfg(not(windows))]
        let root = Path::new("/tmp");
        assert!(is_safe_custom_drop_path(&root.join("Screen Shot.png")));
        assert!(!is_safe_custom_drop_path(Path::new("")));
        assert!(!is_safe_custom_drop_path(Path::new("relative.png")));
        for ch in ['\0', '\r', '\n', '\t', '\x1b', '\x7f', '\u{85}'] {
            assert!(!is_safe_custom_drop_path(
                &root.join(format!("bad{ch}.png"))
            ));
        }
        #[cfg(unix)]
        {
            use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
            assert!(!is_safe_custom_drop_path(
                &root.join(OsStr::from_bytes(b"bad-\xff"))
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_and_prune_do_not_traverse_symlinks_or_remove_unowned_batches() {
        use std::{
            fs,
            os::unix::fs::symlink,
            time::{Duration, SystemTime},
        };
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path().canonicalize().unwrap();
        let root = tmp.join("ddg-file-drops");
        let outside = tmp.join("drop-outside");
        let old = root.join("drop-old");
        let recent = root.join("drop-recent");
        let unowned = root.join("other");
        let link = root.join("drop-link");
        let root_link = tmp.join("root-link");
        for dir in [&root, &outside, &old, &recent, &unowned] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(outside.join("sentinel"), b"keep").unwrap();
        symlink(&outside, old.join("nested-link")).unwrap();
        symlink(&outside, &link).unwrap();
        symlink(&root, &root_link).unwrap();
        let stale = SystemTime::now() - Duration::from_secs(25 * 3600);
        for dir in [&old, &outside, &unowned] {
            fs::File::open(dir).unwrap().set_modified(stale).unwrap();
        }
        staging::cleanup(&root_link, &root_link.join("drop-old"));
        staging::cleanup(&root, &outside);
        staging::cleanup(&root, &link);
        assert!(old.exists());
        staging::prune(&root);
        assert!(!old.exists());
        assert!(recent.exists() && unowned.exists() && link.is_symlink());
        assert!(outside.join("sentinel").exists());
        staging::cleanup(&root, &recent);
        assert!(!recent.exists());
    }
}
