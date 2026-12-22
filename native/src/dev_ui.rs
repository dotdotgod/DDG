use gpui::App;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Style {
    pub browser_bar_color: u32,
    pub address_color: u32,
    pub browser_padding_px: Option<f32>,
    pub address_font_px: Option<f32>,
    pub accent_color: u32,
    pub sidebar_color: u32,
    pub sidebar_padding_px: Option<f32>,
    pub sidebar_font_px: Option<f32>,
}

impl Style {
    pub(super) fn current(cx: &App) -> Option<Self> {
        #[cfg(debug_assertions)]
        return cx.try_global::<Self>().copied();
        #[cfg(not(debug_assertions))]
        {
            let _ = cx;
            None
        }
    }
}

#[cfg(debug_assertions)]
mod debug {
    use super::*;
    use crate::Desktop;
    use gpui::{Context, Global, WeakEntity};
    use notify::{
        Event, EventKind, RecursiveMode, Watcher,
        event::{AccessKind, AccessMode},
    };
    use serde::Deserialize;
    use std::{
        io::Read,
        path::{Path, PathBuf},
        time::Duration,
    };
    use tokio::sync::mpsc;

    impl Global for Style {}

    #[derive(Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct Values {
        browser_bar_color: String,
        address_color: String,
        browser_padding_px: Option<f32>,
        address_font_px: Option<f32>,
        accent_color: String,
        sidebar_color: String,
        sidebar_padding_px: Option<f32>,
        sidebar_font_px: Option<f32>,
    }

    impl Default for Values {
        fn default() -> Self {
            Self {
                browser_bar_color: "#242a33".into(),
                address_color: "#15191f".into(),
                browser_padding_px: None,
                address_font_px: None,
                accent_color: "#5c8aff".into(),
                sidebar_color: "#191919".into(),
                sidebar_padding_px: None,
                sidebar_font_px: None,
            }
        }
    }

    fn color(value: &str, field: &str) -> Result<u32, String> {
        if let Some(hex) = value.strip_prefix('#')
            && hex.len() == 6
            && hex.bytes().all(|c| c.is_ascii_hexdigit())
            && let Ok(value) = u32::from_str_radix(hex, 16)
        {
            return Ok(value);
        }
        Err(format!("{field} must be #RRGGBB"))
    }

    fn dimension(
        value: Option<f32>,
        field: &str,
        min: f32,
        max: f32,
    ) -> Result<Option<f32>, String> {
        if value.is_some_and(|v| !(min..=max).contains(&v)) {
            return Err(format!("{field} must be null or within {min}..={max}"));
        }
        Ok(value)
    }

    fn parse(bytes: &[u8]) -> Result<Style, String> {
        if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err("expected a JSON object".into());
        }
        let v: Values = serde_json::from_slice(bytes).map_err(|err| err.to_string())?;
        Ok(Style {
            browser_bar_color: color(&v.browser_bar_color, "browser_bar_color")?,
            address_color: color(&v.address_color, "address_color")?,
            browser_padding_px: dimension(v.browser_padding_px, "browser_padding_px", 0., 32.)?,
            address_font_px: dimension(v.address_font_px, "address_font_px", 8., 32.)?,
            accent_color: color(&v.accent_color, "accent_color")?,
            sidebar_color: color(&v.sidebar_color, "sidebar_color")?,
            sidebar_padding_px: dimension(v.sidebar_padding_px, "sidebar_padding_px", 0., 32.)?,
            sidebar_font_px: dimension(v.sidebar_font_px, "sidebar_font_px", 8., 32.)?,
        })
    }

    fn load(path: &Path) -> Result<Style, String> {
        const LIMIT: u64 = 4096;
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .and_then(|file| file.take(LIMIT + 1).read_to_end(&mut bytes))
            .map_err(|err| err.to_string())?;
        if bytes.len() as u64 > LIMIT {
            return Err("config exceeds 4096 bytes".into());
        }
        parse(&bytes)
    }

    fn reload(path: &Path, last_good: &mut Style) -> bool {
        match load(path) {
            Ok(next) if next != *last_good => {
                *last_good = next;
                true
            }
            Ok(_) => false,
            Err(err) => {
                eprintln!(
                    "ddg-native: dev UI {}: {err}; keeping last valid styles",
                    path.display()
                );
                false
            }
        }
    }

    fn absolute_env(name: &str) -> Option<PathBuf> {
        let path = PathBuf::from(std::env::var_os(name)?);
        if !path.is_absolute() {
            eprintln!("ddg-native: ignoring {name}: expected an absolute path");
            return None;
        }
        Some(path)
    }

    fn watch_file(
        path: &Path,
        send: mpsc::Sender<()>,
    ) -> notify::Result<notify::RecommendedWatcher> {
        // Watch the directory, not the file's inode: editors can save by renaming.
        let parent = path.parent().unwrap_or(path).canonicalize()?;
        let watched_path = parent.join(path.file_name().unwrap_or_default());
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
            if let Ok(e) = event {
                let write_close = e.kind == EventKind::Access(AccessKind::Close(AccessMode::Write));
                if !e.need_rescan()
                    && ((!write_close && e.kind.is_access()) || !e.paths.contains(&watched_path))
                {
                    return;
                }
            } else if let Err(err) = event {
                eprintln!("ddg-native: dev UI watch event: {err}");
            }
            let _ = send.try_send(());
        })?;
        watcher.watch(&parent, RecursiveMode::NonRecursive)?;
        Ok(watcher)
    }

    pub(crate) fn start_style(cx: &mut App) {
        let Some(path) = absolute_env("DDG_DEV_UI_FILE") else {
            return;
        };
        let mut last_good = parse(b"{}").expect("valid dev UI defaults");
        let (send, mut events) = mpsc::channel(1);
        let watch = watch_file(&path, send);
        reload(&path, &mut last_good);
        cx.set_global(last_good);
        let watcher = match watch {
            Ok(watcher) => watcher,
            Err(err) => {
                eprintln!(
                    "ddg-native: could not watch dev UI {}: {err}",
                    path.display()
                );
                return;
            }
        };
        cx.spawn(async move |cx| {
            let _watcher = watcher;
            while events.recv().await.is_some() {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                let _ = events.try_recv();
                let path = path.clone();
                let (changed, next) = cx
                    .background_executor()
                    .spawn(async move { (reload(&path, &mut last_good), last_good) })
                    .await;
                last_good = next;
                if changed
                    && cx
                        .update(|cx| {
                            cx.set_global(last_good);
                            // Refresh the cached Desktop and any already-painted BrowserView.
                            cx.refresh_windows();
                        })
                        .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn quit_marker(dir: &Path, pid: u32) -> PathBuf {
        dir.join(format!("{pid}.quit"))
    }

    pub(crate) fn start_control(desktop: WeakEntity<Desktop>, cx: &App) {
        let Some(dir) = absolute_env("DDG_DEV_CONTROL_DIR") else {
            return;
        };
        let marker = quit_marker(&dir, std::process::id());
        cx.spawn(async move |cx| {
            let mut was_requested = false;
            loop {
                let requested =
                    std::fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file() && m.len() == 0);
                if requested && !was_requested && desktop.update(cx, try_quit).unwrap_or(true) {
                    break;
                }
                was_requested = requested;
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
            }
        })
        .detach();
    }

    fn try_quit(this: &mut Desktop, cx: &mut Context<Desktop>) -> bool {
        // Use the same applying state as hold_update_quit without queuing a later quit.
        if this.update.controller.is_applying()
            || this.update.controller.quitting_for_update_restart
        {
            eprintln!("ddg-native: dev quit declined: an update is applying or restarting");
            return false;
        }
        if this.recovery.blocks_dev_quit() {
            eprintln!("ddg-native: dev quit declined: recovery is active or awaiting confirmation");
            return false;
        }
        #[cfg(target_os = "macos")]
        if this.defer_cef_exit(None, cx) {
            return true;
        }
        cx.quit();
        true
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn defaults_and_validation() {
            let defaults = parse(b"{}").unwrap();
            assert_eq!(defaults.sidebar_color, 0x191919);
            assert_eq!(defaults.address_font_px, None);
            for data in [
                "[]",
                "{",
                r##"{"accent_color":"#+abcde"}"##,
                r##"{"address_color":"#12345678"}"##,
                r#"{"browser_padding_px":-1}"#,
                r#"{"sidebar_padding_px":33}"#,
                r#"{"address_font_px":0}"#,
                r#"{"sidebar_font_px":"12"}"#,
                r#"{"sidebar_font_px":1e38}"#,
                r#"{"unknown":1}"#,
            ] {
                assert!(parse(data.as_bytes()).is_err(), "accepted {data}");
            }
        }

        #[test]
        fn keeps_last_good_until_atomic_replacement() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("dev-ui.json");
            let mut last = parse(b"{}").unwrap();
            std::fs::write(
                &path,
                br##"{"sidebar_color":"#a1b2c3","address_font_px":14}"##,
            )
            .unwrap();
            assert!(reload(&path, &mut last));
            assert!(!reload(&path, &mut last));
            std::fs::write(
                &path,
                br##"{"sidebar_color":"#000000","address_font_px":99}"##,
            )
            .unwrap();
            assert!(!reload(&path, &mut last));
            assert_eq!(last.sidebar_color, 0xa1b2c3);
            assert_eq!(last.address_font_px, Some(14.));
            let replacement = dir.path().join("replacement");
            std::fs::write(
                &replacement,
                br#"{"address_font_px":null,"sidebar_padding_px":6.5}"#,
            )
            .unwrap();
            std::fs::rename(&replacement, &path).unwrap();
            assert!(reload(&path, &mut last));
            assert_eq!(last.address_font_px, None);
            assert_eq!(last.sidebar_padding_px, Some(6.5));
        }

        #[tokio::test]
        async fn watcher_sees_atomic_replacement() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("dev-ui.json");
            let replacement = dir.path().join("replacement");
            std::fs::write(&path, b"{}").unwrap();
            std::fs::write(&replacement, br##"{"sidebar_color":"#123456"}"##).unwrap();
            let (send, mut events) = mpsc::channel(1);
            let _watcher = watch_file(&path, send).unwrap();
            std::fs::rename(replacement, &path).unwrap();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), events.recv())
                    .await
                    .unwrap(),
                Some(())
            );
            assert_eq!(load(&path).unwrap().sidebar_color, 0x123456);
        }

        #[test]
        fn marker_is_scoped_to_control_directory_and_pid() {
            let dir = tempfile::tempdir().unwrap();
            assert_eq!(quit_marker(dir.path(), 1234), dir.path().join("1234.quit"));
        }
    }
}

#[cfg(debug_assertions)]
pub(super) use debug::{start_control, start_style};
