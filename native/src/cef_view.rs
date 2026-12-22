use super::service_browser_ui::{BrowserShortcut, browser_shortcut_for};
use gpui::{Bounds, Modifiers, Pixels, Window};
use tokio::sync::mpsc::UnboundedSender;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    cell::OnceCell,
    ffi::{CStr, CString, OsStr, c_char, c_int, c_void},
    fs, io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::OnceLock,
};

const LIBRARY: &str = "libddg_cef.dylib";
const MAX_CDP_COMMAND: usize = 1 << 20;
const MAX_CDP_REPLY: usize = 8 << 20;

#[repr(C)]
struct CreateOptions {
    root: *const c_char,
    profile_key: *const c_char,
    download_folder: *const c_char,
    ask: c_int,
}

type ShortcutHandler = unsafe extern "C" fn(*mut c_void, u16, c_int, c_int) -> c_int;

type SetInspecting = unsafe extern "C" fn(*mut c_void, bool) -> bool;
type TakeInspectEvent = unsafe extern "C" fn(*mut c_void, *mut u8, *mut f32, *mut f32) -> bool;

struct Api {
    prewarm: Option<unsafe extern "C" fn(*const c_char) -> c_int>,
    create: unsafe extern "C" fn(*mut c_void, *const c_char, *const CreateOptions, *mut c_int) -> *mut c_void,
    take_download_notice: unsafe extern "C" fn(*mut c_void) -> c_int,
    bounds: unsafe extern "C" fn(*mut c_void, f64, f64, f64, f64),
    hide: unsafe extern "C" fn(*mut c_void, c_int),
    inspect: Option<(SetInspecting, TakeInspectEvent)>,
    set_shortcuts: unsafe extern "C" fn(*mut c_void, c_int),
    set_shortcut_handler: unsafe extern "C" fn(*mut c_void, Option<ShortcutHandler>, *mut c_void),
    has_focus: unsafe extern "C" fn(*mut c_void) -> c_int,
    blur: unsafe extern "C" fn(*mut c_void),
    navigate: unsafe extern "C" fn(*mut c_void, *const c_char),
    current_url: unsafe extern "C" fn(*mut c_void, *mut u16, usize) -> usize,
    navigation_state: unsafe extern "C" fn(*mut c_void) -> c_int,
    title: unsafe extern "C" fn(*mut c_void, *mut u16, usize) -> usize,
    action: unsafe extern "C" fn(*mut c_void, c_int),
    send_cdp: unsafe extern "C" fn(*mut c_void, *const u8, usize) -> c_int,
    take_cdp: unsafe extern "C" fn(*mut c_void, *mut u8, usize) -> isize,
    zoom: unsafe extern "C" fn(*mut c_void, c_int),
    document_revision: unsafe extern "C" fn(*mut c_void) -> u64,
    address_revision: Option<unsafe extern "C" fn(*mut c_void) -> u64>,
    close: unsafe extern "C" fn(*mut c_void),
    can_shutdown: unsafe extern "C" fn() -> c_int,
    shutdown: unsafe extern "C" fn(),
}

thread_local! {
    static API: OnceCell<Api> = const { OnceCell::new() };
    static SHUT_DOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn main_thread() {
    assert_ne!(
        unsafe { libc::pthread_main_np() },
        0,
        "CEF requires the main thread"
    );
}

fn library_path(executable: &Path, explicit: bool) -> io::Result<PathBuf> {
    let sibling = executable.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "CEF needs an executable directory",
        )
    })?;
    if sibling.canonicalize()? != sibling {
        return Err(io::Error::other(
            "CEF executable directory must not use symlinks",
        ));
    }
    let parents = if explicit && sibling.ends_with("Contents/MacOS") {
        [
            Some(sibling.to_owned()),
            sibling.parent().map(Path::to_owned),
        ]
    } else {
        [Some(sibling.join("ddg-cef")), None]
    };
    for parent in parents.into_iter().flatten() {
        let path = parent.join(LIBRARY);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && path.canonicalize()? == path => return Ok(path),
            Ok(_) => {
                return Err(io::Error::other(
                    "CEF shim must be a regular file at its expected path",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "CEF shim not installed beside DDG",
    ))
}

pub(super) fn local_mode(setting: Option<&OsStr>, staged: impl FnOnce() -> bool) -> bool {
    match setting {
        Some(value) => value == "1",
        None => staged(),
    }
}

pub(super) fn staged_available() -> bool {
    std::env::current_exe()
        .and_then(|executable| library_path(&executable, false))
        .is_ok()
}

// None means disabled; Some(true) enables the explicit development bundle path.
pub(super) fn local_setting() -> Option<bool> {
    let setting = std::env::var_os("DDG_CEF_LOCAL");
    local_mode(setting.as_deref(), staged_available).then(|| setting.is_some())
}

fn browser_root() -> io::Result<CString> {
    let state = ddg_agents_os::paths::state_dir()?;
    let native = state.join("native");
    let root = native.join("browser");
    for dir in [&state, &native, &root] {
        ddg_agents_os::fs::ensure_private_dir(dir)?;
    }
    Ok(CString::new(root.canonicalize()?.as_os_str().as_bytes())?)
}

pub(super) fn prewarm(explicit: bool) {
    main_thread();
    API.with(|api| {
        // A user-driven browser open or quit can win the race with the idle callback.
        if api.get().is_some() || SHUT_DOWN.with(|closed| closed.get()) {
            return;
        }
        if let Ok(loaded) = Api::load(explicit) {
            let _ = api.set(loaded);
            if let Some(prewarm) = api.get().and_then(|api| api.prewarm)
                && let Ok(root) = browser_root()
            {
                unsafe { prewarm(root.as_ptr()) };
            }
        }
    });
}

pub(super) fn trace_address_enter() {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if *ENABLED.get_or_init(|| std::env::var_os("DDG_CEF_TIMING").is_some_and(|v| v == "1")) {
        let mut stamp = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut stamp) } == 0 {
            eprintln!("ddg-cef timing: address_enter monotonic_ms={}",
                stamp.tv_sec * 1000 + stamp.tv_nsec as i64 / 1_000_000);
        }
    }
}

impl Api {
    fn load(explicit: bool) -> io::Result<Self> {
        // Don't canonicalize current_exe first: that hides symlinked ancestors.
        let path = library_path(&std::env::current_exe()?, explicit)?;
        let path = CString::new(path.as_os_str().as_bytes())?;
        // RTLD_FIRST restricts symbol lookup to the verified shim; keep it loaded for CEF callbacks.
        let library = unsafe {
            libc::dlopen(
                path.as_ptr(),
                libc::RTLD_NOW | libc::RTLD_LOCAL | libc::RTLD_FIRST,
            )
        };
        if library.is_null() {
            return Err(io::Error::other("Could not load the CEF shim"));
        }
        macro_rules! symbol {
            ($name:literal) => {{
                let name = CStr::from_bytes_with_nul(concat!($name, "\0").as_bytes()).unwrap();
                let ptr = unsafe { libc::dlsym(library, name.as_ptr()) };
                if ptr.is_null() {
                    unsafe { libc::dlclose(library) };
                    return Err(io::Error::other(concat!("CEF shim missing ", $name)));
                }
                // SAFETY: signatures match native/cef/ddg_cef.h.
                unsafe { std::mem::transmute::<*mut c_void, _>(ptr) }
            }};
        }
        let prewarm = unsafe { libc::dlsym(library, c"ddg_cef_prewarm_v1".as_ptr()) };
        let address_revision = unsafe { libc::dlsym(library, c"ddg_cef_address_revision_v1".as_ptr()) };
        let set_inspecting = unsafe { libc::dlsym(library, c"ddg_cef_set_inspecting".as_ptr()) };
        let take_inspect_event = unsafe { libc::dlsym(library, c"ddg_cef_take_inspect_event".as_ptr()) };
        Ok(Self {
            inspect: (!set_inspecting.is_null() && !take_inspect_event.is_null()).then(|| unsafe {
                (std::mem::transmute::<*mut c_void, SetInspecting>(set_inspecting),
                 std::mem::transmute::<*mut c_void, TakeInspectEvent>(take_inspect_event))
            }),
            address_revision: (!address_revision.is_null()).then(|| unsafe {
                std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> u64>(address_revision)
            }),
            prewarm: (!prewarm.is_null()).then(|| unsafe {
                std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*const c_char) -> c_int>(prewarm)
            }),
            create: symbol!("ddg_cef_create_v1"),
            take_download_notice: symbol!("ddg_cef_take_download_notice_v1"),
            bounds: symbol!("ddg_cef_bounds"),
            hide: symbol!("ddg_cef_hide"),
            set_shortcuts: symbol!("ddg_cef_set_shortcuts_v1"),
            set_shortcut_handler: symbol!("ddg_cef_set_shortcut_handler_v1"),
            has_focus: symbol!("ddg_cef_has_focus_v1"),
            blur: symbol!("ddg_cef_blur"),
            navigate: symbol!("ddg_cef_navigate"),
            current_url: symbol!("ddg_cef_current_url"),
            navigation_state: symbol!("ddg_cef_navigation_state"),
            title: symbol!("ddg_cef_title"),
            action: symbol!("ddg_cef_action"),
            send_cdp: symbol!("ddg_cef_send_cdp_v1"),
            take_cdp: symbol!("ddg_cef_take_cdp_v1"),
            zoom: symbol!("ddg_cef_zoom_v1"),
            document_revision: symbol!("ddg_cef_document_revision_v1"),
            close: symbol!("ddg_cef_close"),
            can_shutdown: symbol!("ddg_cef_can_shutdown"),
            shutdown: symbol!("ddg_cef_shutdown"),
        })
    }
}

pub(super) struct CefView {
    handle: NonNull<c_void>,
    bounds: Option<Bounds<Pixels>>,
    hidden: bool,
    shortcuts: Option<Box<UnboundedSender<BrowserShortcut>>>,
}

impl CefView {
    pub(super) fn create(
        window: &Window,
        url: &CStr,
        explicit: bool,
        launch: &crate::browser_settings::Launch,
    ) -> io::Result<Option<Self>> {
        main_thread();
        if SHUT_DOWN.with(|closed| closed.get()) {
            return Err(io::Error::other("CEF has shut down"));
        }
        let raw = HasWindowHandle::window_handle(window)
            .map_err(|_| io::Error::other("No AppKit window handle for CEF"))?
            .as_raw();
        let RawWindowHandle::AppKit(parent) = raw else {
            return Err(io::Error::other("No AppKit parent for CEF"));
        };
        API.with(|api| {
            if api.get().is_none() {
                let _ = api.set(Api::load(explicit)?);
            }
            let api = api.get().unwrap();
            let root = browser_root()?;
            let key = launch.key.as_deref().map(CString::new).transpose()?;
            let folder = CString::new(launch.folder.as_os_str().as_bytes())?;
            let options = CreateOptions {
                root: root.as_ptr(),
                profile_key: key.as_ref().map_or(std::ptr::null(), |k| k.as_ptr()),
                download_folder: folder.as_ptr(),
                ask: c_int::from(launch.ask),
            };
            let mut pending = 0;
            // SAFETY: strings are borrowed only for this call; Desktop closes the child before NSView teardown.
            let handle = unsafe { (api.create)(parent.ns_view.as_ptr(), url.as_ptr(), &options, &mut pending) };
            if handle.is_null() && pending == 1 {
                return Ok(None);
            }
            let handle = NonNull::new(handle)
                .ok_or_else(|| io::Error::other("Could not open CEF with the selected profile and download folder"))?;
            unsafe { (api.hide)(handle.as_ptr(), 1) };
            Ok(Some(Self {
                handle,
                bounds: None,
                hidden: true,
                shortcuts: None,
            }))
        })
    }

    fn call(&self, f: impl FnOnce(&Api, *mut c_void)) {
        main_thread();
        if !SHUT_DOWN.with(|closed| closed.get()) {
            API.with(|api| f(api.get().unwrap(), self.handle.as_ptr()));
        }
    }

    pub(super) fn set_bounds(&mut self, bounds: Bounds<Pixels>) {
        if self.bounds != Some(bounds) {
            let points = |value| f64::from(f32::from(value));
            self.call(|api, handle| unsafe {
                (api.bounds)(
                    handle,
                    points(bounds.origin.x),
                    points(bounds.origin.y),
                    points(bounds.size.width),
                    points(bounds.size.height),
                );
            });
            self.bounds = Some(bounds);
        }
    }

    pub(super) fn show(&mut self, bounds: Bounds<Pixels>) {
        self.set_bounds(bounds);
        if self.hidden {
            self.call(|api, handle| unsafe { (api.hide)(handle, 0) });
            self.hidden = false;
        }
    }

    pub(super) fn is_visible(&self) -> bool { !self.hidden }

    pub(super) fn hide(&mut self) {
        if !self.hidden {
            self.call(|api, handle| unsafe { (api.hide)(handle, 1) });
            self.hidden = true;
        }
    }

    pub(super) fn set_inspecting(&mut self, active: bool) -> bool {
        let mut applied = !active;
        self.call(|api, handle| {
            if let Some((set, _)) = api.inspect {
                applied = unsafe { set(handle, active) };
            }
        });
        applied
    }

    pub(super) fn take_inspect_event(&self) -> Option<(u8, f32, f32)> {
        let mut event = None;
        self.call(|api, handle| {
            if let Some((_, take)) = api.inspect {
                let (mut kind, mut x, mut y) = (0, 0.0, 0.0);
                // An older shim may still queue hover events (1/3). Never send them to the worker.
                for _ in 0..16 {
                    if !unsafe { take(handle, &mut kind, &mut x, &mut y) } {
                        break;
                    }
                    if matches!(kind, 2 | 4) {
                        event = Some((kind, x, y));
                        break;
                    }
                }
            }
        });
        event
    }

    pub(super) fn set_shortcuts(&self, mode: u8) {
        self.call(|api, handle| unsafe { (api.set_shortcuts)(handle, c_int::from(mode)) });
    }

    pub(super) fn listen_shortcuts(&mut self, sender: UnboundedSender<BrowserShortcut>) {
        let mut sender = Box::new(sender);
        let context = std::ptr::from_mut(sender.as_mut()).cast();
        self.call(|api, handle| unsafe {
            (api.set_shortcut_handler)(handle, Some(queue_shortcut), context);
        });
        self.shortcuts = Some(sender);
    }

    pub(super) fn has_focus(&self) -> bool {
        let mut focused = false;
        self.call(|api, handle| unsafe { focused = (api.has_focus)(handle) == 1 });
        focused
    }

    pub(super) fn blur(&self) {
        self.call(|api, handle| unsafe { (api.blur)(handle) });
    }

    pub(super) fn navigate(&self, url: &CStr) {
        self.call(|api, handle| unsafe { (api.navigate)(handle, url.as_ptr()) });
    }

    pub(super) fn current_url(&self) -> Option<String> {
        let mut buffer = [0_u16; 2048];
        let mut length = 0;
        self.call(|api, handle| unsafe {
            length = (api.current_url)(handle, buffer.as_mut_ptr(), buffer.len());
        });
        let url = String::from_utf16(buffer.get(..length)?).ok()?;
        navigation_url(&url)?.into_string().ok()
    }

    pub(super) fn navigation_state(&self) -> (bool, bool, bool) {
        let mut flags = 0;
        self.call(|api, handle| unsafe { flags = (api.navigation_state)(handle) });
        (flags & 1 != 0, flags & 2 != 0, flags & 4 != 0)
    }

    pub(super) fn title(&self) -> Option<String> {
        let mut buffer = [0_u16; 2048];
        let mut length = 0;
        self.call(|api, handle| unsafe {
            length = (api.title)(handle, buffer.as_mut_ptr(), buffer.len());
        });
        sanitize_title(buffer.get(..length)?)
    }

    pub(super) fn take_download_notice(&self) -> Option<&'static str> {
        let mut notice = 0;
        self.call(|api, handle| unsafe { notice = (api.take_download_notice)(handle) });
        match notice {
            1 => Some("Download could not be saved. Check that the folder is writable and the file does not already exist."),
            2 => Some("Download saved, but could not be added to history."),
            3 => Some("Download interrupted."),
            _ => None,
        }
    }

    pub(super) fn action(&self, op: c_int) {
        self.call(|api, handle| unsafe { (api.action)(handle, op) });
    }

    pub(super) fn send_cdp(&self, message: &[u8]) -> io::Result<()> {
        if message.is_empty() || message.len() > MAX_CDP_COMMAND {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid CEF CDP command size"));
        }
        let mut accepted = false;
        self.call(|api, handle| unsafe {
            accepted = (api.send_cdp)(handle, message.as_ptr(), message.len()) == 1;
        });
        accepted.then_some(()).ok_or_else(|| io::Error::other("CEF CDP command rejected"))
    }

    pub(super) fn take_cdp(&self) -> io::Result<Option<Vec<u8>>> {
        let mut result = Err(io::Error::other("CEF CDP channel closed"));
        self.call(|api, handle| unsafe {
            // Main-thread calls don't pump AppKit between peeking and consuming.
            let size = (api.take_cdp)(handle, std::ptr::null_mut(), 0);
            if size == 0 {
                result = Ok(None);
            } else if (1..=MAX_CDP_REPLY as isize).contains(&size) {
                let mut message = vec![0; size as usize];
                if (api.take_cdp)(handle, message.as_mut_ptr(), message.len()) == size {
                    result = Ok(Some(message));
                }
            }
        });
        result
    }

    pub(super) fn document_revision(&self) -> Option<u64> {
        let mut revision = 0;
        self.call(|api, handle| unsafe { revision = (api.document_revision)(handle) });
        (revision != 0).then_some(revision)
    }

    pub(super) fn address_revision(&self) -> Option<u64> {
        let mut result = None;
        self.call(|api, handle| result = api.address_revision.map(|read| unsafe { read(handle) }));
        result
    }

    pub(super) fn zoom(&self, step: i32) {
        self.call(|api, handle| unsafe { (api.zoom)(handle, step) });
    }
}

unsafe extern "C" fn queue_shortcut(
    context: *mut c_void,
    key: u16,
    flags: c_int,
    repeat: c_int,
) -> c_int {
    let Some(key) = char::from_u32(u32::from(key)) else { return 0 };
    let mut utf8 = [0; 4];
    let key = if key == '\t' { "tab" } else { key.encode_utf8(&mut utf8) };
    let modifiers = Modifiers {
        alt: flags & 1 != 0,
        control: flags & 2 != 0,
        platform: flags & 4 != 0,
        shift: flags & 8 != 0,
        function: flags & 16 != 0,
    };
    let Some(shortcut) = browser_shortcut_for(key, modifiers, true) else { return 0 };
    // The shim only calls on the main thread while the box is registered.
    let sender = unsafe { &*context.cast::<UnboundedSender<BrowserShortcut>>() };
    if repeat != 0 && !shortcut.allows_repeat() {
        return 1;
    }
    c_int::from(sender.send(shortcut).is_ok())
}

impl Drop for CefView {
    fn drop(&mut self) {
        self.call(|api, handle| unsafe {
            (api.set_shortcut_handler)(handle, None, std::ptr::null_mut());
            (api.close)(handle);
        });
    }
}

pub(super) fn loaded() -> bool {
    main_thread();
    API.with(|api| api.get().is_some()) && !SHUT_DOWN.with(|closed| closed.get())
}

pub(super) fn can_shutdown() -> bool {
    main_thread();
    !loaded() || API.with(|api| unsafe { (api.get().unwrap().can_shutdown)() == 1 })
}

pub(super) fn try_shutdown() -> bool {
    if !can_shutdown() {
        return false;
    }
    if loaded() {
        API.with(|api| unsafe { (api.get().unwrap().shutdown)() });
        SHUT_DOWN.with(|closed| closed.set(true));
    }
    true
}

pub(super) fn navigation_url(input: &str) -> Option<CString> {
    let input = input.trim();
    let (scheme, rest) = input.split_once("://")?;
    let authority = rest.split(['/', '?', '#', '\\']).next()?;
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
        || authority.is_empty()
        || authority.contains('@')
        || input.chars().any(char::is_control)
    {
        return None;
    }
    let url = url::Url::parse(input).ok()?;
    if url.host().is_none() || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    CString::new(url.as_str()).ok()
}

fn sanitize_title(title: &[u16]) -> Option<String> {
    let mut title = String::from_utf16(title).ok()?;
    title.retain(|c| {
        !c.is_control()
            && !matches!(
                c,
                '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            )
    });
    let trimmed = title.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn browser_cef_queues_distinct_shortcuts_and_repeats_only_navigation() {
        use super::super::TabAction;
        let (mut sender, mut keys) = tokio::sync::mpsc::unbounded_channel();
        let context = std::ptr::from_mut(&mut sender).cast();
        let send = |key: u8, flags, repeat| unsafe { queue_shortcut(context, u16::from(key), flags, repeat) };
        assert_eq!(send(b't', 4, 0), 1);
        assert_eq!(send(b'w', 4, 1), 1);
        assert_eq!(send(b'w', 4, 0), 1);
        assert_eq!(send(b'\t', 2, 1), 1);
        assert_eq!(send(b'\t', 2 | 8, 0), 1);
        assert_eq!(send(b'3', 4, 0), 1);
        assert_eq!(send(b'v', 4, 0), 0);
        assert!(matches!(keys.try_recv(), Ok(BrowserShortcut::New)));
        assert!(matches!(keys.try_recv(), Ok(BrowserShortcut::Close)));
        assert!(matches!(keys.try_recv(), Ok(BrowserShortcut::Select(TabAction::Next))));
        assert!(matches!(keys.try_recv(), Ok(BrowserShortcut::Select(TabAction::Previous))));
        assert!(matches!(keys.try_recv(), Ok(BrowserShortcut::Select(TabAction::Number(3)))));
        assert!(keys.try_recv().is_err());
    }

    #[test]
    fn browser_cef_sanitizes_titles() {
        let utf16 = |title: &str| title.encode_utf16().collect::<Vec<_>>();
        assert_eq!(
            sanitize_title(&utf16("  문서\n\u{202e}\0 😀  ")).as_deref(),
            Some("문서 😀")
        );
        assert_eq!(sanitize_title(&utf16(" \n\u{200f} ")), None);
        assert_eq!(sanitize_title(&[0xd800]), None);
    }

    #[test]
    fn browser_cef_accepts_only_http_urls_without_credentials() {
        assert!(navigation_url(" http://localhost:8000/page ").is_some());
        assert!(navigation_url("https://example.test/").is_some());
        for input in [
            "about:blank",
            "file:///tmp/test",
            "javascript:alert(1)",
            "https://user:secret@example.test",
            "http://@localhost",
            "http:///example.test",
            "http://local\nhost",
            "localhost:8000",
        ] {
            assert!(navigation_url(input).is_none(), "accepted {input}");
        }
    }

    #[test]
    fn browser_cef_load_path_is_fixed_and_rejects_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let contents = temp.path().canonicalize().unwrap().join("DDG.app/Contents");
        let macos = contents.join("MacOS");
        fs::create_dir_all(&macos).unwrap();
        let executable = macos.join("ddg-native");
        let shim = contents.join(LIBRARY);
        assert!(library_path(&executable, true).is_err());
        fs::write(&shim, b"test").unwrap();
        assert_eq!(library_path(&executable, true).unwrap(), shim);
        let sibling = macos.join(LIBRARY);
        symlink(&shim, &sibling).unwrap();
        assert!(library_path(&executable, true).is_err());
        fs::remove_file(&sibling).unwrap();
        fs::write(&sibling, b"test").unwrap();
        assert_eq!(library_path(&executable, true).unwrap(), sibling);
        assert!(library_path(&executable, false).is_err());

        let other = contents.join("Other");
        fs::rename(&macos, &other).unwrap();
        fs::remove_file(other.join(LIBRARY)).unwrap();
        symlink(&other, &macos).unwrap();
        assert!(library_path(&executable, true).is_err());
    }

    #[test]
    fn browser_cef_default_and_explicit_settings() {
        assert!(local_mode(None, || true));
        assert!(!local_mode(None, || false));
        for (setting, enabled) in [("0", false), ("1", true), ("invalid", false)] {
            assert_eq!(
                local_mode(Some(OsStr::new(setting)), || unreachable!()),
                enabled
            );
        }
    }

    #[test]
    fn browser_cef_staged_path_rejects_file_and_directory_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let debug = root.join("debug");
        let dir = debug.join("ddg-cef");
        let exe = debug.join("ddg-native");
        let shim = dir.join(LIBRARY);
        fs::create_dir_all(&dir).unwrap();
        fs::write(debug.join(LIBRARY), b"not the staged shim").unwrap();
        assert!(library_path(&exe, false).is_err());
        fs::write(&shim, b"test").unwrap();
        assert_eq!(library_path(&exe, false).unwrap(), shim);
        assert_eq!(library_path(&exe, true).unwrap(), shim);

        let alias = root.join("alias");
        symlink(&debug, &alias).unwrap();
        assert!(library_path(&alias.join("ddg-native"), false).is_err());
        fs::remove_file(&shim).unwrap();
        symlink(debug.join(LIBRARY), &shim).unwrap();
        assert!(library_path(&exe, false).is_err());
        fs::remove_file(&shim).unwrap();
        fs::remove_dir(&dir).unwrap();
        symlink(&debug, &dir).unwrap();
        assert!(library_path(&exe, false).is_err());
    }
}
