use super::*;
use sha2::{Digest, Sha256};

const BODY: &[u8] = include_bytes!("../fixtures/plugin-release.tar.gz");
const TAG: &str = "v2.0.0";
const META: &str = "https://api.github.com/repos/acme/demo/releases/tags/v2.0.0";
const BASE: &str = "https://github.com/acme/demo/releases/download/v2.0.0/";

struct ReleaseFixture {
    meta: Value,
    declaration: Value,
    body: Vec<u8>,
}

impl ReleaseFixture {
    fn new() -> Self {
        let declaration = json!({
            "schema_version": 1, "plugin_name":"demo", "version":"2.0.0",
            "assets":[{"name":"demo.tar.gz", "platform":"any", "size": BODY.len(),
                "asset_sha256": format!("{:x}", Sha256::digest(BODY))}]
        });
        let mut fixture = Self {
            meta: json!({"id": 42, "draft": false, "tag_name":TAG, "assets":[
                {"name":RELEASE_DECLARATION, "size":0, "browser_download_url":format!("{BASE}{RELEASE_DECLARATION}")},
                {"name":"demo.tar.gz", "size":BODY.len(), "browser_download_url":format!("{BASE}demo.tar.gz")}
            ]}),
            declaration,
            body: BODY.into(),
        };
        fixture.recount_declaration();
        fixture
    }

    fn recount_declaration(&mut self) {
        self.meta["assets"][0]["size"] = json!(self.declaration.to_string().len());
    }

    async fn fetch(&self, url: &str, limit: u64, exact: Option<u64>) -> Result<Vec<u8>> {
        if url == META || url == "https://api.github.com/repos/acme/demo/releases/latest" {
            assert_eq!((limit, exact), (MAX_JSON_BYTES, None));
            return Ok(self.meta.to_string().into_bytes());
        }
        let name = url
            .strip_prefix(BASE)
            .expect("must not fetch through another repo/tag URL");
        match name {
            RELEASE_DECLARATION => {
                assert_eq!(
                    (limit, exact),
                    (DECLARATION_LIMIT, self.meta["assets"][0]["size"].as_u64())
                );
                Ok(self.declaration.to_string().into_bytes())
            }
            "demo.tar.gz" | "specific.tar.gz" => {
                assert_eq!(limit, ASSET_LIMIT);
                assert_eq!(exact, Some(BODY.len() as u64));
                Ok(self.body.clone())
            }
            _ => panic!("unexpected package URL: {name}"),
        }
    }
}

#[tokio::test]
async fn ut07_prefers_exact_platform_and_binds_release_id_and_latest_tag() {
    let mut fixture = ReleaseFixture::new();
    let mut specific = fixture.declaration["assets"][0].clone();
    specific["name"] = json!("specific.tar.gz");
    specific["platform"] = json!("darwin-arm64");
    let mut asset = fixture.meta["assets"][1].clone();
    asset["name"] = json!("specific.tar.gz");
    asset["browser_download_url"] = json!(format!("{BASE}specific.tar.gz"));
    fixture.meta["assets"].as_array_mut().unwrap().push(asset);
    fixture.declaration["assets"]
        .as_array_mut()
        .unwrap()
        .push(specific);
    fixture.recount_declaration();
    for (platform, name) in [
        ("darwin-arm64", "specific.tar.gz"),
        ("linux-x86_64", "demo.tar.gz"),
    ] {
        let release = prepare_release(
            "acme/demo",
            async || Ok(platform),
            async |url, limit, exact| fixture.fetch(url, limit, exact).await,
        )
        .await
        .unwrap();
        assert_eq!(
            (release.meta.release_id, release.meta.tag.as_str()),
            (42, TAG)
        );
        assert_eq!(release.asset_name, name);
        assert_eq!(release.tree_sha256.len(), 64);
        assert_eq!(release.asset, BODY);
    }
}

#[cfg(unix)]
#[test]
fn ut07_remote_release_has_no_upload_until_approved() {
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "DDG_UT07_FIXTURE_ROOT";
    if let Some(root) = std::env::var_os(CHILD) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(remote_release_fixture(Path::new(&root)));
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let ssh = root.path().join("ssh");
    std::fs::write(&ssh, r#"#!/bin/sh
for last do :; done
printf '%s\n' "$last" >> "$DDG_UT07_FIXTURE_ROOT/trace"
IFS= read -r params || exit 2
mode=$(/bin/cat "$DDG_UT07_FIXTURE_ROOT/mode")
case "$last" in
  'sh -c '"'"'PATH="$HOME/.local/bin:$PATH"; p=$(command -v ddg-agents-host 2>/dev/null) || p="$HOME/.local/bin/ddg-agents-host"; [ -x "$p" ] || { echo "DDG_HOST_NOT_INSTALLED" >&2; exit 127; }; exec "$p" plugin-admin inspect-readonly --expected-host-id host-123'"'"'')
    [ "$params" = '{"name":"demo"}' ] || exit 2
    case "$mode" in
      stopped) printf '%s\n' 'ddg-agents-host: {"code":-32004,"message":"no daemon","data":{"kind":"unavailable","code":"host_not_running"}}' >&2; exit 1;;
      mismatch) id=host-unrelated;;
      *) id=host-123;;
    esac
    printf '{"host_id":"%s","old_state":{"kind":"absent","last_tombstone_revision":7}}\n' "$id";;
  'sh -c '"'"'PATH="$HOME/.local/bin:$PATH"; p=$(command -v ddg-agents-host 2>/dev/null) || p="$HOME/.local/bin/ddg-agents-host"; [ -x "$p" ] || { echo "DDG_HOST_NOT_INSTALLED" >&2; exit 127; }; exec "$p" plugin-admin release-install --expected-host-id host-123'"'"'')
    printf '%s\n' "$params" > "$DDG_UT07_FIXTURE_ROOT/commit"
    /bin/cat > "$DDG_UT07_FIXTURE_ROOT/upload"
    [ "$mode" != uncertain ] || exit 255
    printf '%s\n' '{"ok":true}';;
  *) exit 2;;
esac
"#).unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "plugin::release_tests::ut07_remote_release_has_no_upload_until_approved",
            "--nocapture",
        ])
        .env(CHILD, root.path())
        .env("PATH", root.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

#[cfg(unix)]
async fn remote_release_fixture(root: &Path) {
    let host: HostProfile = serde_json::from_value(json!({
        "id":"prod", "label":"Fixture", "transport":{"kind":"ssh", "target":"fixture.invalid"}, "expected_host_id":"host-123"
    })).unwrap();
    let target = AdminTarget::new(&host, crate::Action::PluginInstall).unwrap();
    let spec = "acme/demo@v2.0.0";
    let trace = root.join("trace");
    let upload = root.join("upload");
    let header = root.join("commit");
    for failure in [
        "draft",
        "id",
        "tag",
        "foreign_repo",
        "foreign_tag",
        "foreign_name",
        "cdn_initial",
        "missing_decl",
        "dup_decl",
        "dup_package",
        "dup_platform",
        "decl_big",
        "asset_big",
        "unequal_size",
        "short_body",
        "extra_body",
        "digest",
        "schema",
        "name",
        "version",
        "private",
        "redirect_limit",
    ] {
        let mut fixture = ReleaseFixture::new();
        match failure {
            "draft" => fixture.meta["draft"] = json!(true),
            "id" => fixture.meta["id"] = json!(0),
            "tag" => fixture.meta["tag_name"] = json!("v1.0.0"),
            "foreign_repo" => {
                fixture.meta["assets"][1]["browser_download_url"] =
                    json!("https://github.com/acme/other/releases/download/v2.0.0/demo.tar.gz")
            }
            "foreign_tag" => {
                fixture.meta["assets"][1]["browser_download_url"] =
                    json!("https://github.com/acme/demo/releases/download/v1/demo.tar.gz")
            }
            "foreign_name" => {
                fixture.meta["assets"][1]["browser_download_url"] =
                    json!(format!("{BASE}different.tar.gz"))
            }
            "cdn_initial" => {
                fixture.meta["assets"][1]["browser_download_url"] =
                    json!("https://objects.githubusercontent.com/opaque")
            }
            "missing_decl" => {
                fixture.meta["assets"].as_array_mut().unwrap().remove(0);
            }
            "dup_decl" | "dup_package" => {
                let duplicate =
                    fixture.meta["assets"][usize::from(failure == "dup_package")].clone();
                fixture.meta["assets"]
                    .as_array_mut()
                    .unwrap()
                    .push(duplicate);
            }
            "dup_platform" => {
                let mut duplicate = fixture.declaration["assets"][0].clone();
                duplicate["name"] = json!("other.tar.gz");
                fixture.declaration["assets"]
                    .as_array_mut()
                    .unwrap()
                    .push(duplicate);
                fixture.recount_declaration();
            }
            "decl_big" => fixture.meta["assets"][0]["size"] = json!(DECLARATION_LIMIT + 1),
            "asset_big" => fixture.meta["assets"][1]["size"] = json!(ASSET_LIMIT + 1),
            "unequal_size" => fixture.declaration["assets"][0]["size"] = json!(BODY.len() + 1),
            "short_body" => {
                fixture.body.pop();
            }
            "extra_body" => fixture.body.push(0),
            "digest" => fixture.declaration["assets"][0]["asset_sha256"] = json!("0".repeat(64)),
            "schema" => fixture.declaration["schema_version"] = json!(2),
            "name" => fixture.declaration["plugin_name"] = json!("other"),
            "version" => fixture.declaration["version"] = json!("1.0.0"),
            "private" | "redirect_limit" => {}
            _ => unreachable!(),
        }
        if matches!(
            failure,
            "unequal_size" | "digest" | "schema" | "name" | "version"
        ) {
            fixture.recount_declaration();
        }
        let error = install_from(
            &target,
            &host,
            spec,
            async |u, l, e| {
                use ddg_agents_update::UpdateErrorCode;
                match (failure, u) {
                    ("private", META) => Err(Error::update(
                        UpdateErrorCode::AssetNotFound,
                        "GitHub resource not found",
                    )),
                    ("redirect_limit", u) if u.ends_with(".tar.gz") => Err(Error::update(
                        UpdateErrorCode::RedirectLimitExceeded,
                        "GitHub redirect limit exceeded",
                    )),
                    _ => fixture.fetch(u, l, e).await,
                }
            },
            |_| panic!("prompt before validation: {failure}"),
        )
        .await
        .expect_err(failure);
        if matches!(failure, "schema" | "name" | "version") {
            assert_eq!(
                error.code, "release_manifest_mismatch",
                "{failure}: {error:?}"
            );
        }
        assert!(
            !trace.exists() && !upload.exists() && !header.exists(),
            "unexpected SSH/helper traffic: {failure}"
        );
    }

    let fixture = ReleaseFixture::new();
    for (mode, answer, code) in [
        ("stopped", "", "host_not_running"),
        ("mismatch", "", "host_id_mismatch"),
        ("reject", "n\n", "approval_rejected"),
        ("uncertain", "y\n", "commit_uncertain"),
        ("approve", "y\n", "ok"),
    ] {
        std::fs::write(root.join("mode"), mode).unwrap();
        let mut prompted = false;
        let result = install_from(
            &target,
            &host,
            spec,
            async |u, l, e| fixture.fetch(u, l, e).await,
            |prompt| {
                prompted = true;
                assert!(!upload.exists() && !header.exists());
                let mut review = Vec::new();
                let result = prompt.prompt(answer.as_bytes(), &mut review);
                let review = String::from_utf8(review).unwrap();
                assert!(
                    review.contains(r#"Command: ["./demo","arg\n\u202e\u001b[31m"]"#),
                    "{review}"
                );
                assert!(review.contains(r"Line\n\u2067"));
                assert!(!review.contains(['\u{202e}', '\u{2067}', '\x1b']));
                assert!(review.ends_with("Approve and activate on \"prod\"? [y/N]: "));
                for label in ["Asset SHA256: ", "Package tree SHA256: "] {
                    let digest = review
                        .lines()
                        .find_map(|line| line.strip_prefix(label))
                        .unwrap();
                    assert_eq!(digest.len(), 64);
                    assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
                }
                result
            },
        )
        .await;
        if code == "ok" {
            assert_eq!(result.unwrap()["ok"], true);
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code, code, "{mode}: {error:?}");
            if mode == "uncertain" {
                assert!(error.message.contains("ddg plugin ls -H"));
            }
        }
        assert_eq!(prompted, matches!(mode, "reject" | "uncertain" | "approve"));
        let history = std::fs::read_to_string(&trace).unwrap();
        assert_eq!(
            history.lines().next().unwrap(),
            r#"sh -c 'PATH="$HOME/.local/bin:$PATH"; p=$(command -v ddg-agents-host 2>/dev/null) || p="$HOME/.local/bin/ddg-agents-host"; [ -x "$p" ] || { echo "DDG_HOST_NOT_INSTALLED" >&2; exit 127; }; exec "$p" plugin-admin inspect-readonly --expected-host-id host-123'"#
        );
        if answer == "y\n" {
            assert_eq!(history.lines().count(), 2, "no automatic retry");
            let committed: ReleaseInstallParams =
                serde_json::from_slice(&std::fs::read(&header).unwrap()).unwrap();
            assert_eq!(
                committed.expected_old_state,
                ExpectedOldState::Absent {
                    last_tombstone_revision: Some(7)
                }
            );
            assert_eq!(committed.expected_host_id, "host-123");
            assert_eq!(committed.expected_release_meta.release_id, 42);
            assert_eq!(
                committed.expected_asset_sha256,
                format!("{:x}", Sha256::digest(BODY))
            );
            assert_eq!(std::fs::read(&upload).unwrap(), BODY);
            std::fs::remove_file(&upload).unwrap();
            std::fs::remove_file(&header).unwrap();
        } else {
            assert_eq!(history.lines().count(), 1);
            assert!(!upload.exists() && !header.exists());
        }
        std::fs::remove_file(&trace).unwrap();
    }
}

#[tokio::test]
async fn ut07_local_install_never_creates_a_daemon_directory() {
    let root = tempfile::tempdir().unwrap();
    let absent = root.path().join("absent");
    let host = HostProfile {
        transport: HostTransport::Local {
            sock_path: Some(absent.join("host.sock").to_string_lossy().into()),
        },
        ..HostProfile::local_default()
    };
    let target = AdminTarget::new(&host, crate::Action::PluginInstall).unwrap();
    let fixture = ReleaseFixture::new();
    let error = install_from(
        &target,
        &host,
        "acme/demo@v2.0.0",
        async |u, l, e| fixture.fetch(u, l, e).await,
        |_| panic!("cannot prompt without a running host"),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "host_not_running");
    assert!(!absent.exists());
}

#[tokio::test]
async fn ut07_release_replacement_requires_name_not_yes_and_displays_capability_diff() {
    let fixture = ReleaseFixture::new();
    let release = prepare_release(
        "acme/demo",
        async || Ok("any"),
        async |u, l, e| fixture.fetch(u, l, e).await,
    )
    .await
    .unwrap();
    let source = PluginSource::Release {
        repo: "acme/demo".into(),
        release_id: 42,
        tag: TAG.into(),
        asset_name: release.asset_name.clone(),
        asset_sha256: release.asset_sha256.clone(),
        package_tree_sha256: release.tree_sha256.clone(),
    };
    let mut old: InspectReadonlyResult = serde_json::from_value(json!({
        "host_id":"local-test", "old_state":{"kind":"present","entry_revision":5},
        "plugin":{"name":"demo","version":"1.0.0","source":{
            "kind":"release","repo":"other/demo","release_id":3,"tag":"v1.0.0","asset_name":"demo.tar.gz",
            "asset_sha256":"a".repeat(64),"package_tree_sha256":"b".repeat(64)
        },"status":"running","capabilities":["ui_badge"],"methods":[],"actions":[]}
    })).unwrap();
    let host = HostProfile::local_default();
    let review = |old: &InspectReadonlyResult, answer: &[u8]| {
        let mut out = Vec::new();
        let result = Approval {
            host: &host,
            manifest: &release.manifest,
            old,
            source: &source,
            hashes: &[
                ("Asset SHA256", &release.asset_sha256),
                ("Package tree SHA256", &release.tree_sha256),
            ],
        }
        .prompt(answer, &mut out);
        (result, String::from_utf8(out).unwrap())
    };
    let (denied, rendered) = review(&old, b"y\n");
    assert_eq!(denied.unwrap_err().code, "approval_rejected");
    assert!(rendered.contains(r#"added ["host_read"], removed ["ui_badge"]"#));
    assert!(rendered.contains("other/demo") && rendered.contains("acme/demo"));
    assert!(rendered.ends_with(r#"retype "demo" (empty to reject): "#));
    assert!(review(&old, b"demo\n").0.is_ok());
    let PluginSource::Release { repo, .. } = &mut old.plugin.as_mut().unwrap().source else {
        unreachable!()
    };
    *repo = "Acme/Demo".into();
    assert!(review(&old, b"y\n").0.is_ok());
}
