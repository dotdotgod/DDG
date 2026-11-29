#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "The platform stub cannot emit macOS installer outcomes")
)]
pub(crate) enum ImeInstallOutcome {
    Installed,
    #[cfg_attr(
        target_os = "macos",
        allow(dead_code, reason = "The macOS installer always has an outcome")
    )]
    UnsupportedPlatform,
    NotMainThread,
    ViewClassUnavailable,
    AlreadyOverridden,
    Failed,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn ddg_ime_install() -> u8;
}

#[cfg(any(target_os = "macos", test))]
fn install_outcome(code: u8) -> ImeInstallOutcome {
    use ImeInstallOutcome::*;
    match code {
        0 => Installed,
        1 => NotMainThread,
        2 => ViewClassUnavailable,
        3 => AlreadyOverridden,
        _ => Failed,
    }
}

pub(crate) fn install() -> ImeInstallOutcome {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: no arguments; the bridge rejects calls off the main thread.
        install_outcome(unsafe { ddg_ime_install() })
    }
    #[cfg(not(target_os = "macos"))]
    {
        ImeInstallOutcome::UnsupportedPlatform
    }
}

#[cfg(test)]
mod tests {
    use super::{ImeInstallOutcome::*, install, install_outcome};

    #[test]
    fn maps_native_status_codes_and_unknown_failures() {
        assert_eq!(
            [0, 1, 2, 3, 4, u8::MAX].map(install_outcome),
            [
                Installed,
                NotMainThread,
                ViewClassUnavailable,
                AlreadyOverridden,
                Failed,
                Failed,
            ]
        );
    }

    #[test]
    fn install_on_worker_does_not_need_a_gui() {
        let outcome = std::thread::spawn(install).join().unwrap();
        if cfg!(target_os = "macos") {
            assert_eq!(outcome, NotMainThread);
        } else {
            assert_eq!(outcome, UnsupportedPlatform);
        }
    }
}
