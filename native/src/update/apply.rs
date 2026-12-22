use super::model::{ApplyPolicy, Change, VersionInfo, storage};
use ddg_agents_transport::{HostProfile, HostTransport, HostsConfig};
use ddg_agents_update::{ApplyOutcome, UpdateError, UpdateErrorCode as Code, manager::UpdatePaths};
use std::{path::PathBuf, process::Stdio};

fn sibling_cli() -> Result<PathBuf, UpdateError> {
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(storage)?;
    let cli = exe.with_file_name(if cfg!(windows) { "ddg.exe" } else { "ddg" });
    if !cli.is_file() {
        return Err(UpdateError::new(
            Code::AssetNotFound,
            "Could not find the ddg executable installed with the app.",
        ));
    }
    Ok(cli)
}

#[cfg(target_os = "macos")]
pub(crate) use macos::Prepared;

#[cfg(not(target_os = "macos"))]
pub(crate) struct Prepared {
    _unsupported: (),
}

pub(super) async fn prepare(
    paths: UpdatePaths,
    tag: String,
    repo: Option<String>,
) -> Result<Prepared, UpdateError> {
    #[cfg(target_os = "macos")]
    return macos::prepare(paths, tag, repo).await;
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (paths, tag, repo);
        Err(UpdateError::new(
            Code::InstallDirNotWritable,
            "Background app update preparation is only supported on macOS.",
        ))
    }
}

pub(super) async fn apply(
    paths: UpdatePaths,
    version: VersionInfo,
    change: Change,
    policy: ApplyPolicy,
    prepared: Option<&Prepared>,
) -> Result<ApplyOutcome, UpdateError> {
    match change {
        Change::LocalApply { tag, repo } => {
            #[cfg(target_os = "macos")]
            return macos::handoff(paths, version, tag, repo, policy, prepared).await;
            #[cfg(not(target_os = "macos"))]
            {
                #[cfg(windows)]
                reject_managed_windows_install(&std::env::current_exe().map_err(storage)?)?;
                let _ = (paths, version, tag, repo, prepared);
                Err(UpdateError::new(
                    Code::InstallDirNotWritable,
                    "Use the installer to update the desktop app on this platform.",
                ))
            }
        }
        Change::Rollback => {
            #[cfg(windows)]
                reject_managed_windows_install(&std::env::current_exe().map_err(storage)?)?;
            let mut command = tokio::process::Command::new(sibling_cli()?);
            command
                .arg("update")
                .arg("rollback")
                .args(["--yes", "--json"])
                .env_remove("DDG_SESSION_TOKEN")
                .stdin(Stdio::null());
            // Give the CLI the exact profile the operator saw, not a potentially changed hosts.json.
            let tmp = tempfile::tempdir().map_err(storage)?;
            let config = tmp.path().join("hosts.json");
            let hosts = HostsConfig::default();
            hosts.save(&config).map_err(storage)?;
            command.arg("--config").arg(&config);
            if policy.restart {
                command.arg("--restart-sessions");
            }
            if policy.downgrade {
                command.arg("--allow-downgrade");
            }
            let output = command.output().await.map_err(storage)?;
            #[derive(serde::Deserialize)]
            struct DaemonError {
                code: Code,
                message: String,
            }
            #[derive(serde::Deserialize)]
            struct Reply {
                result: Option<ApplyOutcome>,
                error: Option<DaemonError>,
                status: Option<String>,
            }
            let reply = serde_json::from_slice::<Reply>(&output.stdout).map_err(|_| {
                UpdateError::new(
                    Code::DaemonSwapFailedRollbackFailed,
                    "ddg did not return an update result.",
                )
            })?;
            if let Some(error) = reply.error {
                return Err(UpdateError::new(error.code, error.message));
            }
            if output.status.success() {
                if let Some(outcome) = reply.result {
                    return Ok(outcome);
                }
                if reply.status.as_deref() == Some("up_to_date") {
                    let current = version.app_version.unwrap_or_default();
                    return Ok(ApplyOutcome::Completed {
                        from_version: current.clone(),
                        to_version: current,
                        tokens_preserved: true,
                    });
                }
            }
            Err(UpdateError::new(
                Code::DaemonSwapFailedRollbackFailed,
                "ddg could not confirm that the update completed.",
            ))
        }
    }
}

#[cfg(windows)]
pub(super) fn reject_managed_windows_install(exe: &std::path::Path) -> Result<(), UpdateError> {
    use ddg_agents_update::managed::{DAEMON_TARGETS, check_managed_target};
    let dir = exe
        .parent()
        .ok_or_else(|| storage("Executable has no install directory"))?;
    let mut targets = DAEMON_TARGETS.to_vec();
    targets.push("ddg-native.exe");
    if let Some(managed) = check_managed_target(dir, &targets)? {
        return Err(managed.into_error());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) mod macos {
    use super::super::controller::enclosing_app;
    use super::{
        ApplyOutcome, ApplyPolicy, Code, HostProfile, HostTransport, PathBuf, Stdio, UpdateError,
        UpdatePaths, VersionInfo, sibling_cli, storage,
    };
    use ddg_agents_os::{
        fs::{ensure_private_dir, write_atomic},
        process::spawn_detached,
    };
    use ddg_agents_proto::{holder::HOLDER_PROTO_VERSION, terminal::PROTOCOL_VERSION};
    use ddg_agents_update::{
        archive::{extract_tar_gz, extract_zip},
        config::{RepoSlug, UpdateChannel, UpdateConfig},
        github::{self, FetchResult},
        integrity::{RELEASE_PUBKEYS, verify_manifest, verify_sha256},
        macos::{
            EXPECTED_APPLE_TEAM_ID, EXPECTED_BUNDLE_ID, SwapJob, macos_preflight_check,
            verify_macos_app_bundle,
        },
        manager::UpdateManager,
        manifest::{ReleaseArtifact, ReleaseManifest},
        version::{ReleaseTag, validate_apply_consent},
    };
    use std::{
        collections::BTreeMap,
        fs::File,
        io::{Read, Seek},
        path::Path,
        process::Command,
    };
    use tempfile::TempDir;

    async fn fetch(url: &str) -> Result<Vec<u8>, UpdateError> {
        match github::fetch_json(url, None).await? {
            FetchResult::Modified { body, .. } => Ok(body),
            _ => Err(UpdateError::new(
                Code::NetworkError,
                "Could not load release information.",
            )),
        }
    }

    async fn live_holder(cached: &VersionInfo) -> Result<(u32, u32), UpdateError> {
        use std::os::unix::fs::FileTypeExt;
        let run = ddg_agents_os::paths::run_dir().map_err(storage)?;
        let socket = run.join("host.sock");
        let host = HostProfile {
            transport: HostTransport::Local {
                sock_path: Some(socket.to_string_lossy().into_owned()),
            },
            ..HostProfile::local_default()
        };
        let is_socket = |path: &Path| {
            path.symlink_metadata()
                .is_ok_and(|info| info.file_type().is_socket())
        };
        if is_socket(&socket)
            && let Ok(Ok(connection)) = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                ddg_agents_transport::dial_and_handshake(&host, "ddg-native-update"),
            )
            .await
            && let (Some(holder), Some(active)) = (
                connection.hello.holder_protocol_version,
                connection.hello.active_pty_count,
            )
        {
            return Ok((holder, active));
        }
        // A live runtime without a fresh count must not be treated as having no sessions.
        let live = is_socket(&socket)
            || is_socket(&run.join("terminal.sock"))
            || is_socket(&run.join("holder.sock"));
        Ok((
            cached
                .holder_protocol_version
                .unwrap_or(HOLDER_PROTO_VERSION),
            cached
                .active_pty_count
                .unwrap_or_default()
                .max(u32::from(live)),
        ))
    }

    const ARCHIVE: &str = "release.archive";

    pub(crate) struct Prepared {
        temp: TempDir,
        repo: RepoSlug,
        metadata: ManifestBytes,
    }

    impl Prepared {
        #[cfg(test)]
        pub(in crate::update) fn fixture() -> Self {
            let temp = tempfile::tempdir().unwrap();
            std::fs::write(temp.path().join(ARCHIVE), []).unwrap();
            Self {
                temp,
                repo: RepoSlug::parse("owner/repo").unwrap(),
                metadata: ManifestBytes {
                    raw: Vec::new(),
                    signature: None,
                },
            }
        }

        fn metadata_for(&self, repo: &RepoSlug) -> Result<&ManifestBytes, UpdateError> {
            if &self.repo != repo {
                return Err(source_changed());
            }
            Ok(&self.metadata)
        }

        fn copy_archive(&self, destination: &Path, sha256: &str) -> Result<File, UpdateError> {
            use std::os::unix::fs::OpenOptionsExt;
            let source = File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(self.temp.path().join(ARCHIVE))
                .map_err(storage)?;
            if !source.metadata().map_err(storage)?.is_file() {
                return Err(unsafe_path());
            }
            let mut file = File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(destination)
                .map_err(storage)?;
            // Hash the staged copy that extraction and the helper will actually use.
            let limit = github::MAX_ARCHIVE_BYTES;
            if std::io::copy(&mut source.take(limit + 1), &mut file).map_err(storage)? > limit {
                return Err(UpdateError::new(
                    Code::ResponseTooLarge,
                    "Prepared archive is too large.",
                ));
            }
            file.rewind().map_err(storage)?;
            verify_sha256(&mut file, sha256)?;
            file.rewind().map_err(storage)?;
            Ok(file)
        }
    }

    struct ManifestBytes {
        raw: Vec<u8>,
        signature: Option<Vec<u8>>,
    }

    impl ManifestBytes {
        fn verify(&self, tag: &ReleaseTag) -> Result<ReleaseManifest, UpdateError> {
            let manifest = verify_manifest(&self.raw, self.signature.as_deref(), tag)?;
            if manifest.protocol_version != PROTOCOL_VERSION {
                return Err(UpdateError::new(
                    Code::ProtocolIncompatible,
                    "The release protocol is incompatible with this app.",
                ));
            }
            Ok(manifest)
        }
    }

    fn source_changed() -> UpdateError {
        UpdateError::new(
            Code::InvalidRepo,
            "The release source changed. Check for updates again.",
        )
    }

    fn effective_repo(
        config: &UpdateConfig,
        expected: Option<&str>,
    ) -> Result<RepoSlug, UpdateError> {
        let (repo, _) = config.effective_repo()?;
        if expected.is_some_and(|shown| shown != repo.as_str()) {
            return Err(source_changed());
        }
        Ok(repo)
    }

    fn check_channel(config: &UpdateConfig, tag: &ReleaseTag) -> Result<(), UpdateError> {
        if config.channel == UpdateChannel::Stable && !tag.version().pre.is_empty() {
            return Err(UpdateError::new(
                Code::ManifestInvalid,
                "Select the prerelease channel first.",
            ));
        }
        Ok(())
    }

    fn release_url(repo: &RepoSlug, tag: &ReleaseTag) -> String {
        format!(
            "https://github.com/{}/releases/download/{}",
            repo.as_str(),
            tag.as_str().replace('+', "%2B")
        )
    }

    async fn fetch_manifest(base: &str) -> Result<ManifestBytes, UpdateError> {
        let raw = fetch(&format!("{base}/manifest.json")).await?;
        let signature = if RELEASE_PUBKEYS.is_empty() {
            None
        } else {
            Some(fetch(&format!("{base}/manifest.json.sig")).await?)
        };
        Ok(ManifestBytes { raw, signature })
    }

    fn app_artifact(manifest: &ReleaseManifest) -> Result<&ReleaseArtifact, UpdateError> {
        let platform = match std::env::consts::ARCH {
            "aarch64" => "darwin-arm64",
            "x86_64" => "darwin-x86_64",
            _ => "",
        };
        manifest
            .artifacts
            .iter()
            .find(|a| a.platform == platform)
            .filter(|a| {
                ["ddg", "ddg-host", "ddg-terminal-server", "ddg-native"]
                    .iter()
                    .all(|name| a.binaries.contains_key(*name))
            })
            .ok_or_else(|| {
                UpdateError::new(
                    Code::AssetNotFound,
                    "No complete app bundle is available for this platform.",
                )
            })
    }

    fn unsafe_path() -> UpdateError {
        UpdateError::new(Code::ArchiveUnsafe, "Invalid app bundle path.")
    }

    fn require_absent(path: &Path) -> Result<(), UpdateError> {
        match path.symlink_metadata() {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(unsafe_path()),
        }
    }

    fn extract_verified_app(
        file: File,
        unpacked: &Path,
        artifact: &ReleaseArtifact,
    ) -> Result<(PathBuf, BTreeMap<String, String>), UpdateError> {
        if artifact.name.ends_with(".zip") {
            extract_zip(file, unpacked)?;
        } else if artifact.name.ends_with(".tar.gz") {
            extract_tar_gz(file, unpacked)?;
        } else {
            return Err(UpdateError::new(
                Code::ArchiveUnsafe,
                "Unsupported archive format.",
            ));
        }
        let bundle = unpacked.join(
            enclosing_app(Path::new(&artifact.binaries["ddg"].path)).ok_or_else(unsafe_path)?,
        );
        let binary_sha256s: BTreeMap<_, _> = artifact
            .binaries
            .values()
            .map(|binary| {
                let path = unpacked.join(&binary.path);
                let relative = path
                    .strip_prefix(&bundle)
                    .ok()
                    .and_then(Path::to_str)
                    .ok_or_else(unsafe_path)?;
                if path.canonicalize().map_err(storage)? != path
                    || !path.symlink_metadata().map_err(storage)?.is_file()
                {
                    return Err(unsafe_path());
                }
                verify_sha256(File::open(&path).map_err(storage)?, &binary.sha256)?;
                Ok((relative.to_owned(), binary.sha256.clone()))
            })
            .collect::<Result<_, UpdateError>>()?;
        verify_macos_app_bundle(&bundle, EXPECTED_APPLE_TEAM_ID, EXPECTED_BUNDLE_ID)?;
        for name in ["manifest.json", "manifest.json.sig"] {
            require_absent(&unpacked.join(name))?;
        }
        Ok((bundle, binary_sha256s))
    }

    pub(super) async fn prepare(
        paths: UpdatePaths,
        tag: String,
        repo: Option<String>,
    ) -> Result<Prepared, UpdateError> {
        let tag = ReleaseTag::parse(&tag)?;
        let config = UpdateManager::new(paths).load_config()?;
        check_channel(&config, &tag)?;
        let repo = effective_repo(&config, repo.as_deref())?;
        let base = release_url(&repo, &tag);
        let metadata = fetch_manifest(&base).await?;
        let manifest = metadata.verify(&tag)?;
        let artifact = app_artifact(&manifest)?;
        let temp = tempfile::tempdir().map_err(storage)?;
        ensure_private_dir(temp.path()).map_err(storage)?;
        let temp_path = temp.path().canonicalize().map_err(storage)?;
        let archive = temp_path.join(ARCHIVE);
        github::download_archive(
            &format!("{base}/{}", artifact.name),
            &archive,
            &artifact.sha256,
        )
        .await?;
        Ok(Prepared {
            temp,
            repo,
            metadata,
        })
    }

    pub(super) async fn handoff(
        paths: UpdatePaths,
        info: VersionInfo,
        target: String,
        expected_repo: Option<String>,
        policy: ApplyPolicy,
        prepared: Option<&Prepared>,
    ) -> Result<ApplyOutcome, UpdateError> {
        let exe = std::env::current_exe()
            .and_then(|p| p.canonicalize())
            .map_err(storage)?;
        let app = enclosing_app(&exe).ok_or_else(|| {
            UpdateError::new(
                Code::InstallDirNotWritable,
                "Run the update from the installed DDG app bundle.",
            )
        })?;
        macos_preflight_check(app)?;
        verify_macos_app_bundle(app, EXPECTED_APPLE_TEAM_ID, EXPECTED_BUNDLE_ID)?;
        let cli = sibling_cli()?.canonicalize().map_err(storage)?;
        if !cli.starts_with(app) {
            return Err(UpdateError::new(
                Code::CodesignInvalid,
                "ddg is not inside a signed app bundle.",
            ));
        }
        let tag = ReleaseTag::parse(&target)?;
        let current = ReleaseTag::parse(env!("CARGO_PKG_VERSION"))?;
        let manager = UpdateManager::new(paths.clone());
        let config = manager.load_config()?;
        check_channel(&config, &tag)?;
        let install = cli
            .parent()
            .ok_or_else(|| storage("Missing app executable directory"))?;
        let (state, _) =
            ddg_agents_transport::local_update::preflight_local_update(&paths, install).await?;
        state.should_attempt(tag.as_str(), false)?;
        let repo = effective_repo(&config, expected_repo.as_deref())?;
        let base = release_url(&repo, &tag);
        let fetched;
        let metadata = match prepared {
            Some(prepared) => prepared.metadata_for(&repo)?,
            None => {
                fetched = fetch_manifest(&base).await?;
                &fetched
            }
        };
        let manifest = metadata.verify(&tag)?;
        let (holder, active) = live_holder(&info).await?;
        validate_apply_consent(
            current.version(),
            tag.version(),
            manifest.min_compatible_schema <= 1,
            manifest.holder_restart_required || manifest.holder_protocol_version != holder,
            active,
            policy.downgrade,
            policy.restart,
        )?;
        if state.pending_holder_restart.is_some() && !policy.restart {
            return Err(UpdateError::new(
                Code::HolderRestartRequired,
                "Confirmation is required to stop running sessions.",
            ));
        }
        let artifact = app_artifact(&manifest)?;
        ensure_private_dir(&paths.state_dir).map_err(storage)?;
        let staging = paths.staging_dir();
        ensure_private_dir(&staging).map_err(storage)?;
        let staging = staging.canonicalize().map_err(storage)?;
        let stage = tempfile::Builder::new()
            .prefix(".ddg-cli-")
            .tempdir_in(staging)
            .map_err(storage)?;
        ensure_private_dir(stage.path()).map_err(storage)?;
        let archive = stage.path().join(ARCHIVE);
        let unpacked = stage.path().join("unpacked");
        let file = match prepared {
            Some(prepared) => prepared.copy_archive(&archive, &artifact.sha256)?,
            None => {
                github::download_archive(
                    &format!("{base}/{}", artifact.name),
                    &archive,
                    &artifact.sha256,
                )
                .await?;
                File::open(&archive).map_err(storage)?
            }
        };
        let (bundle, binary_sha256s) = extract_verified_app(file, &unpacked, artifact)?;
        let write = |name: &str, bytes: &[u8]| {
            let dest = stage.path().join(name);
            require_absent(&dest)?;
            write_atomic(&dest, bytes).map_err(storage)
        };
        // The app helper reads the root metadata; the daemon helper reads the extracted tree.
        write("manifest.json", &metadata.raw)?;
        write_atomic(&unpacked.join("manifest.json"), &metadata.raw).map_err(storage)?;
        if let Some(signature) = &metadata.signature {
            write("manifest.json.sig", signature)?;
            write_atomic(&unpacked.join("manifest.json.sig"), signature).map_err(storage)?;
        }
        let job = SwapJob {
            staging_app_path: bundle,
            target_app_path: app.into(),
            archive_path: archive,
            archive_sha256: artifact.sha256.clone(),
            binary_sha256s,
        };
        let name = ".ddg-cli-job.json";
        write(name, &serde_json::to_vec(&job).map_err(storage)?)?;
        write(
            "cli-consent.json",
            &serde_json::to_vec(
                &serde_json::json!({"allow_downgrade": policy.downgrade, "force": false}),
            )
            .map_err(storage)?,
        )?;
        let state = paths.state_dir.canonicalize().map_err(storage)?;
        let command = helper_command(
            cli,
            &stage.path().join(name),
            &state,
            std::process::id(),
            policy,
        );
        let helper_pid = spawn_detached(command).map_err(storage)?.id();
        let _ = stage.keep();
        Ok(ApplyOutcome::HandedOffToHelper {
            helper_pid,
            to_version: tag.version().to_string(),
        })
    }

    pub(in crate::update) fn helper_command(
        cli: PathBuf,
        job: &Path,
        state: &Path,
        parent_pid: u32,
        policy: ApplyPolicy,
    ) -> Command {
        let mut command = Command::new(cli);
        command
            .arg("__update-apply-helper")
            .arg("--job")
            .arg(job)
            .arg("--state-dir")
            .arg(state)
            .arg("--parent-pid")
            .arg(parent_pid.to_string())
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("DDG_SESSION_TOKEN")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if policy.restart {
            command.arg("--restart-sessions");
        }
        if policy.relaunch {
            command.arg("--relaunch");
        }
        command
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn prepared_reuse_rejects_changed_source_and_archive() {
            fn require_send<T: Send>() {}
            require_send::<Prepared>();

            let prepared = Prepared::fixture();
            let other = RepoSlug::parse("owner/other").unwrap();
            assert_eq!(
                prepared.metadata_for(&other).err().unwrap().code,
                Code::InvalidRepo
            );

            let archive = prepared.temp.path().join(ARCHIVE);
            let staging = tempfile::tempdir().unwrap();
            let empty_sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
            let file = prepared
                .copy_archive(&staging.path().join("valid"), empty_sha256)
                .unwrap();
            assert_eq!(file.metadata().unwrap().len(), 0);
            std::fs::write(&archive, b"changed").unwrap();
            assert_eq!(
                prepared
                    .copy_archive(&staging.path().join("invalid"), empty_sha256)
                    .unwrap_err()
                    .code,
                Code::ChecksumMismatch,
            );
            let temp_path = prepared.temp.path().to_owned();
            drop(prepared);
            assert!(!temp_path.exists());
        }
    }
}
