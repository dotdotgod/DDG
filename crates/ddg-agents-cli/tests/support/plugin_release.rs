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
    let target = AdminTarget::new(&host).unwrap();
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
