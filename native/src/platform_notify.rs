use crate::notifications::{NotificationTarget, OsNotificationPayload};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(target_os = "macos"),
    allow(
        dead_code,
        reason = "The platform stub cannot emit macOS authorization states"
    )
)]
pub(crate) enum OsPermissionState {
    Checking,
    NotDetermined,
    Denied,
    Allowed,
    UnavailableUnbundled,
    UnavailableSystem,
    UnsupportedPlatform,
}

impl Default for OsPermissionState {
    fn default() -> Self {
        if cfg!(target_os = "macos") {
            Self::UnavailableUnbundled
        } else {
            Self::UnsupportedPlatform
        }
    }
}

#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "The platform stub has no native event producer")
)]
pub(crate) enum PlatformEvent {
    Clicked(NotificationTarget),
    Permission(OsPermissionState),
}

pub(crate) trait OsNotificationSink {
    fn post(&self, payload: &OsNotificationPayload);
    fn refresh_permission(&self) -> bool;
    fn request_permission(&self) -> bool;
    fn open_system_settings(&self);
}

pub(crate) trait AlertSoundSink {
    fn play(&self);
    fn supported(&self) -> bool;
}

#[derive(Default)]
pub(crate) struct PlatformNotifications {
    #[cfg(target_os = "macos")]
    ready: bool,
}

impl PlatformNotifications {
    // Only called from the real GPUI app startup, never from headless initialization.
    pub fn initialize() -> (
        Self,
        OsPermissionState,
        mpsc::UnboundedReceiver<PlatformEvent>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        #[cfg(target_os = "macos")]
        let state = macos::initialize(tx);
        #[cfg(not(target_os = "macos"))]
        let state = {
            drop(tx);
            OsPermissionState::UnsupportedPlatform
        };
        (
            Self {
                #[cfg(target_os = "macos")]
                ready: state == OsPermissionState::Checking,
            },
            state,
            rx,
        )
    }
}

impl OsNotificationSink for PlatformNotifications {
    fn post(&self, payload: &OsNotificationPayload) {
        #[cfg(target_os = "macos")]
        if self.ready {
            macos::post(payload);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = payload;
    }

    fn refresh_permission(&self) -> bool {
        #[cfg(target_os = "macos")]
        if self.ready {
            // SAFETY: initialized on the app main thread; the bridge owns the center.
            unsafe { macos::ddg_notify_refresh_permission() };
            return true;
        }
        false
    }

    fn request_permission(&self) -> bool {
        #[cfg(target_os = "macos")]
        if self.ready {
            // SAFETY: initialized on the app main thread; the bridge owns the center.
            unsafe { macos::ddg_notify_request_permission() };
            return true;
        }
        false
    }

    fn open_system_settings(&self) {
        #[cfg(target_os = "macos")]
        if self.ready {
            // SAFETY: called by the UI on the main thread, with no external URL input.
            unsafe { macos::ddg_notify_open_settings() };
        }
    }
}

pub(crate) struct PlatformAlertSound;

impl AlertSoundSink for PlatformAlertSound {
    fn play(&self) {
        #[cfg(all(target_os = "macos", not(test)))]
        // SAFETY: no arguments; the bridge schedules AppKit on the main queue.
        unsafe {
            macos::ddg_notify_beep();
        }
    }

    fn supported(&self) -> bool {
        cfg!(target_os = "macos")
    }
}

#[cfg(any(target_os = "macos", test))]
const MAX_RESPONSE_BYTES: usize = 2048;

#[cfg(any(target_os = "macos", test))]
fn decode_response(is_default_action: bool, bytes: &[u8]) -> Option<NotificationTarget> {
    #[derive(serde::Deserialize)]
    struct UserInfo {
        v: u8,
        host_id: String,
        host_identity: String,
        tab_id: String,
        run_generation: u64,
    }
    if !is_default_action || bytes.len() > MAX_RESPONSE_BYTES {
        return None;
    }
    let info: UserInfo = serde_json::from_slice(bytes).ok()?;
    let valid_host_id = |id: &str| {
        (1..=128).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if info.v != 1
        || info.run_generation == 0
        || !valid_host_id(&info.host_id)
        || !valid_host_id(&info.host_identity)
        || ddg_agents_proto::id::parse_session_id(&info.tab_id).is_err()
    {
        return None;
    }
    Some(NotificationTarget {
        host_id: info.host_id,
        host_identity: info.host_identity,
        tab_id: info.tab_id,
        run_generation: info.run_generation,
    })
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::{
        ffi::{CString, c_char},
        panic::catch_unwind,
        sync::Mutex,
    };

    static EVENTS: Mutex<Option<mpsc::UnboundedSender<PlatformEvent>>> = Mutex::new(None);

    unsafe extern "C" {
        fn ddg_notify_init(
            click: extern "C" fn(*const u8, usize),
            permission: extern "C" fn(u8),
        ) -> u8;
        fn ddg_notify_post(
            identifier: *const c_char,
            title: *const c_char,
            body: *const c_char,
            host_id: *const c_char,
            host_identity: *const c_char,
            tab_id: *const c_char,
            generation: u64,
            sound: bool,
        );
        pub(super) fn ddg_notify_refresh_permission();
        pub(super) fn ddg_notify_request_permission();
        pub(super) fn ddg_notify_open_settings();
        #[cfg(not(test))]
        pub(super) fn ddg_notify_beep();
    }

    pub(super) fn initialize(tx: mpsc::UnboundedSender<PlatformEvent>) -> OsPermissionState {
        if let Ok(mut slot) = EVENTS.lock() {
            *slot = Some(tx);
        }
        // SAFETY: stable C ABI callbacks, invoked only after GPUI has launched the app.
        let state = match unsafe { ddg_notify_init(click, permission) } {
            0 => OsPermissionState::UnavailableUnbundled,
            1 => OsPermissionState::Checking,
            _ => OsPermissionState::UnavailableSystem,
        };
        if state != OsPermissionState::Checking
            && let Ok(mut slot) = EVENTS.lock()
        {
            *slot = None;
        }
        state
    }

    fn emit(event: PlatformEvent) {
        if let Ok(slot) = EVENTS.lock()
            && let Some(tx) = slot.as_ref()
        {
            let _ = tx.send(event);
        }
    }

    extern "C" fn click(bytes: *const u8, len: usize) {
        let _ = catch_unwind(|| {
            if bytes.is_null() || len == 0 || len > MAX_RESPONSE_BYTES {
                return;
            }
            // SAFETY: the bridge holds its NSData alive for this synchronous callback.
            let bytes = unsafe { std::slice::from_raw_parts(bytes, len) };
            if let Some(target) = decode_response(true, bytes) {
                emit(PlatformEvent::Clicked(target));
            }
        });
    }

    extern "C" fn permission(code: u8) {
        let _ = catch_unwind(|| {
            emit(PlatformEvent::Permission(match code {
                0 => OsPermissionState::NotDetermined,
                1 => OsPermissionState::Denied,
                2 => OsPermissionState::Allowed,
                _ => OsPermissionState::UnavailableSystem,
            }))
        });
    }

    pub(super) fn post(payload: &OsNotificationPayload) {
        let fields = [
            &payload.identifier,
            &payload.title,
            &payload.body,
            &payload.target.host_id,
            &payload.target.host_identity,
            &payload.target.tab_id,
        ]
        .map(|s| CString::new(s.as_str()));
        let [Ok(id), Ok(title), Ok(body), Ok(host), Ok(identity), Ok(tab)] = fields else {
            return;
        };
        // SAFETY: NUL-terminated arguments held until the bridge has copied the data.
        unsafe {
            ddg_notify_post(
                id.as_ptr(),
                title.as_ptr(),
                body.as_ptr(),
                host.as_ptr(),
                identity.as_ptr(),
                tab.as_ptr(),
                payload.target.run_generation,
                payload.sound,
            )
        };
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    #[derive(Default)]
    pub(crate) struct FakeNotificationSink {
        pub posts: RefCell<Vec<OsNotificationPayload>>,
        pub refreshes: Cell<usize>,
        pub requests: Cell<usize>,
        pub opens: Cell<usize>,
    }

    impl OsNotificationSink for Rc<FakeNotificationSink> {
        fn post(&self, payload: &OsNotificationPayload) {
            self.posts.borrow_mut().push(payload.clone());
        }
        fn refresh_permission(&self) -> bool {
            self.refreshes.set(self.refreshes.get() + 1);
            true
        }
        fn request_permission(&self) -> bool {
            self.requests.set(self.requests.get() + 1);
            true
        }
        fn open_system_settings(&self) {
            self.opens.set(self.opens.get() + 1);
        }
    }

    #[derive(Default)]
    pub(crate) struct FakeSoundSink(pub Cell<usize>);

    impl AlertSoundSink for Rc<FakeSoundSink> {
        fn play(&self) {
            self.0.set(self.0.get() + 1);
        }
        fn supported(&self) -> bool {
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn user_info() -> Value {
        json!({
            "v": 1,
            "host_id": "local",
            "host_identity": "host-1",
            "tab_id": "ses_00000000000000000000000001",
            "run_generation": u64::MAX
        })
    }

    #[test]
    fn u08_notification_response_decodes_only_valid_default_clicks() {
        let info = user_info();
        let bytes = serde_json::to_vec(&info).unwrap();
        let target = decode_response(true, &bytes).expect("valid userInfo");
        assert_eq!(
            target,
            NotificationTarget {
                host_id: "local".into(),
                host_identity: "host-1".into(),
                tab_id: "ses_00000000000000000000000001".into(),
                run_generation: u64::MAX,
            }
        );
        assert!(decode_response(false, &bytes).is_none());
        assert!(decode_response(true, b"\xff").is_none());
        assert!(decode_response(true, &[]).is_none());
        let mut padded = bytes;
        padded.resize(2049, b' ');
        assert!(decode_response(true, &padded).is_none());
        for (key, value) in [
            ("v", json!(2)),
            ("v", json!(true)),
            ("v", json!(1.0)),
            ("host_id", json!("")),
            ("host_id", json!("../config")),
            ("host_id", json!("x".repeat(129))),
            ("host_identity", json!(7)),
            ("host_identity", json!("host\u{0000}identity")),
            ("host_identity", json!("x".repeat(129))),
            ("tab_id", json!("ses_bad")),
            ("tab_id", json!(false)),
            ("run_generation", json!(-1)),
            ("run_generation", json!(0)),
            ("run_generation", json!("1")),
            ("run_generation", json!(1.0)),
        ] {
            let mut bad = info.clone();
            bad[key] = value;
            assert!(
                decode_response(true, &serde_json::to_vec(&bad).unwrap()).is_none(),
                "{key}: {}",
                bad[key]
            );
        }
        let overflow = info
            .to_string()
            .replace("18446744073709551615", "18446744073709551616");
        assert!(decode_response(true, overflow.as_bytes()).is_none());
        let mut incomplete = info;
        incomplete.as_object_mut().unwrap().remove("tab_id");
        assert!(decode_response(true, &serde_json::to_vec(&incomplete).unwrap()).is_none());
    }
}
