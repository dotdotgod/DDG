//! Local, typed progress for explicit remote installation.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstallStep {
    Preparing,
    VerifyingIdentity,
    DetectingPlatform,
    ResolvingBinaries,
    Uploading,
    Restarting,
    VerifyingConnection,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransferItem {
    ReleaseArchive,
    TerminalServer,
    HostDaemon,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BuildStage {
    VtBuilder,
    RustBuilder,
    Binaries,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BuildPhase {
    Starting,
    LoadingMetadata,
    BuildingStage,
    Exporting,
    Caching,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstallProgressDetail {
    None,
    Bytes {
        item: TransferItem,
        /// One-based file position and count for a multi-file upload.
        item_index: Option<(u8, u8)>,
        transferred: u64,
        total: Option<u64>,
        /// Local writes are complete; remote verification/publication is pending.
        finalizing: bool,
    },
    BuildKit {
        stage: Option<BuildStage>,
        /// Stage-local ordinal reported by BuildKit, not a percentage.
        step: Option<(u16, u16)>,
        phase: BuildPhase,
    },
    VerifyingArtifact,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallProgress {
    pub step: InstallStep,
    /// Zero while preparing, then one-based.
    pub step_index: u8,
    /// Known after identity preflight: five for a fresh install, six for an upgrade.
    pub total_steps: Option<u8>,
    /// Use `canonical_platform_slug` rather than displaying a raw platform probe.
    pub platform: Option<&'static str>,
    pub detail: InstallProgressDetail,
}

pub fn canonical_platform_slug(slug: &str) -> Option<&'static str> {
    match slug {
        "linux-x86_64" => Some("linux-x86_64"),
        "linux-aarch64" => Some("linux-aarch64"),
        "darwin-arm64" => Some("darwin-arm64"),
        "darwin-x86_64" => Some("darwin-x86_64"),
        _ => None,
    }
}

fn percent(transferred: u64, total: u64) -> u8 {
    ((transferred as u128 * 100) / total as u128) as u8
}

pub fn format_bytes_human(bytes: u64) -> String {
    match bytes {
        0..1000 => format!("{bytes} B"),
        1000..1_000_000 => format!("{} KB", (bytes + 500) / 1000),
        _ => format!("{:.1} MB", bytes as f64 / 1_000_000.0),
    }
}

impl InstallProgress {
    pub fn preparing() -> Self {
        Self {
            step: InstallStep::Preparing,
            step_index: 0,
            total_steps: None,
            platform: None,
            detail: InstallProgressDetail::None,
        }
    }

    pub fn percent(&self) -> Option<u8> {
        match self.detail {
            InstallProgressDetail::Bytes {
                transferred,
                total: Some(total),
                finalizing: false,
                ..
            } if total > 0 && transferred <= total => Some(percent(transferred, total)),
            _ => None,
        }
    }

    pub fn format_full(&self) -> String {
        self.format(false)
    }

    pub fn format_compact(&self) -> String {
        self.format(true)
    }

    fn format(&self, compact: bool) -> String {
        use InstallProgressDetail as Detail;
        use InstallStep::*;
        let platform = self
            .platform
            .and_then(canonical_platform_slug)
            .filter(|_| !compact);
        let binaries = platform.map_or_else(|| "binaries".into(), |p| format!("{p} binaries"));
        let release = platform.map_or_else(|| "release".into(), |p| format!("{p} release"));
        let choose = |short: &str, full: &str| {
            if compact {
                short.to_owned()
            } else {
                full.to_owned()
            }
        };
        let metric = |transferred, total, separator: &str| {
            if let (Some(pct), Some(total)) = (self.percent(), total) {
                if compact {
                    format!("{separator}{pct}%")
                } else {
                    format!(
                        "{separator}{pct}% ({} / {})",
                        format_bytes_human(transferred),
                        format_bytes_human(total)
                    )
                }
            } else {
                format!("{separator}{}", format_bytes_human(transferred))
            }
        };
        let body = match (self.step, &self.detail) {
            (Preparing, _) => choose("Preparing...", "Preparing installation..."),
            (VerifyingIdentity, _) => {
                choose("Verifying identity...", "Verifying remote host identity...")
            }
            (DetectingPlatform, _) => {
                choose("Detecting platform...", "Detecting remote platform...")
            }
            (ResolvingBinaries, Detail::VerifyingArtifact) => format!("Verifying {release}..."),
            (
                ResolvingBinaries,
                Detail::Bytes {
                    transferred, total, ..
                },
            ) => {
                let label = if compact {
                    "Downloading".into()
                } else {
                    format!("Downloading {release}")
                };
                if *transferred == 0 && self.percent().is_none() {
                    format!("{label}...")
                } else {
                    format!(
                        "{label}{}",
                        metric(*transferred, *total, if compact { " " } else { " · " })
                    )
                }
            }
            (
                ResolvingBinaries,
                Detail::BuildKit {
                    stage: Some(stage),
                    step,
                    ..
                },
            ) => {
                let label = match stage {
                    BuildStage::VtBuilder => "vt-builder",
                    BuildStage::RustBuilder => "rust-builder",
                    BuildStage::Binaries => "binaries",
                };
                let ordinal = step.map_or_else(|| "...".into(), |(i, n)| format!(" {i}/{n}"));
                match platform {
                    Some(p) => format!("Building {p} · {label}{ordinal}"),
                    None => format!("Building {label}{ordinal}"),
                }
            }
            (
                ResolvingBinaries,
                Detail::BuildKit {
                    phase: BuildPhase::Exporting,
                    ..
                },
            ) => format!("Exporting {binaries}..."),
            (
                ResolvingBinaries,
                Detail::BuildKit {
                    phase: BuildPhase::Caching,
                    ..
                },
            ) => format!("Caching {binaries}..."),
            (ResolvingBinaries, Detail::BuildKit { .. }) => match platform {
                Some(p) => format!("Building {p} (Docker BuildKit)..."),
                None => choose("Building...", "Building binaries (Docker BuildKit)..."),
            },
            (ResolvingBinaries, _) => format!("Preparing {binaries}..."),
            (
                Uploading,
                Detail::Bytes {
                    item,
                    item_index,
                    transferred,
                    total,
                    finalizing,
                },
            ) => {
                let item = match item {
                    TransferItem::ReleaseArchive => "release archive",
                    TransferItem::TerminalServer => "ddg-terminal-server",
                    TransferItem::HostDaemon => "ddg-agents-host",
                };
                let item = match item_index {
                    Some((i, n)) if compact => format!("{i}/{n}"),
                    Some((i, n)) => format!("{item} ({i}/{n})"),
                    None => item.into(),
                };
                if *finalizing {
                    format!("Installing {item}...")
                } else {
                    format!("Uploading {item}{}", metric(*transferred, *total, " · "))
                }
            }
            (Uploading, _) => "Uploading binaries...".into(),
            (Restarting, _) => choose("Restarting host...", "Restarting remote host and core..."),
            (VerifyingConnection, _) => {
                choose("Verifying...", "Verifying installation and connecting...")
            }
        };
        match (self.step_index, self.total_steps) {
            (0, _) => body,
            (i, Some(n)) => format!("[{i}/{n}] {body}"),
            (i, None) => format!("[{i}] {body}"),
        }
    }
}

pub struct ByteProgressTracker {
    total: Option<u64>,
    transferred: u64,
    last_emitted: Option<(u64, Option<u8>)>,
}

impl ByteProgressTracker {
    pub fn new(primary_total: Option<u64>, secondary_total: Option<u64>) -> Self {
        let primary = primary_total.filter(|&n| n > 0);
        let secondary = secondary_total.filter(|&n| n > 0);
        let total = match (primary, secondary) {
            (Some(a), Some(b)) if a != b => None,
            _ => primary.or(secondary),
        };
        Self {
            total,
            transferred: 0,
            last_emitted: None,
        }
    }

    pub fn advance(&mut self, delta: u64) -> Option<(u64, Option<u64>)> {
        self.transferred = self.transferred.saturating_add(delta);
        let degraded = self.total.is_some_and(|n| self.transferred > n);
        if degraded {
            self.total = None;
        }
        let pct = self.total.map(|n| percent(self.transferred, n));
        if degraded
            || self.last_emitted.is_none_or(|(bytes, last_pct)| {
                if pct.is_some() {
                    pct != last_pct
                } else {
                    self.transferred - bytes >= 262_144
                }
            })
        {
            self.last_emitted = Some((self.transferred, pct));
            Some((self.transferred, self.total))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_and_degrades_totals() {
        let mut known = ByteProgressTracker::new(Some(1000), Some(0));
        assert_eq!(known.advance(0), Some((0, Some(1000))));
        assert_eq!(known.advance(9), None);
        assert_eq!(known.advance(1), Some((10, Some(1000))));
        assert_eq!(known.advance(990), Some((1000, Some(1000))));
        assert_eq!(known.advance(1), Some((1001, None)));
        for (a, b) in [(None, None), (Some(1), Some(2))] {
            let mut unknown = ByteProgressTracker::new(a, b);
            assert_eq!(unknown.advance(0), Some((0, None)));
            assert_eq!(unknown.advance(262_143), None);
            assert_eq!(unknown.advance(1), Some((262_144, None)));
            assert_eq!(unknown.advance(u64::MAX), Some((u64::MAX, None)));
            assert_eq!(unknown.advance(1), None);
        }
    }

    #[test]
    fn formats_truthful_transfer_and_finalization() {
        let mut progress = InstallProgress {
            step: InstallStep::Uploading,
            step_index: 4,
            total_steps: Some(6),
            platform: None,
            detail: InstallProgressDetail::Bytes {
                item: TransferItem::HostDaemon,
                item_index: Some((2, 2)),
                transferred: 420,
                total: Some(1000),
                finalizing: false,
            },
        };
        assert_eq!(
            progress.format_full(),
            "[4/6] Uploading ddg-agents-host (2/2) · 42% (420 B / 1 KB)"
        );
        assert_eq!(progress.format_compact(), "[4/6] Uploading 2/2 · 42%");
        let InstallProgressDetail::Bytes { finalizing, .. } = &mut progress.detail else {
            unreachable!()
        };
        *finalizing = true;
        assert_eq!(progress.percent(), None);
        assert_eq!(progress.format_compact(), "[4/6] Installing 2/2...");
        assert_eq!(percent(u64::MAX, u64::MAX), 100);
        assert_eq!(format_bytes_human(1_250_000), "1.2 MB");
        assert_eq!(
            canonical_platform_slug("darwin-arm64"),
            Some("darwin-arm64")
        );
        assert_eq!(canonical_platform_slug("secret path"), None);
    }
}
