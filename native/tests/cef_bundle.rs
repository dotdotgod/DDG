#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

#[path = "../cef_bundle.rs"]
mod cef_bundle;

use cef_bundle::{BUNDLE, FRAMEWORK};
use std::{
    fs,
    os::unix::fs::{MetadataExt, symlink},
    path::PathBuf,
};

const ENGINE: &str = "Chromium Embedded Framework";
const LIB: &str = "libddg_cef.dylib";

struct Fixture {
    _temp: tempfile::TempDir,
    source: PathBuf,
    sdk: PathBuf,
    debug: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = root.join("cef");
        let sdk = root.join("SDK with spaces");
        let debug = root.join("debug");
        let framework = sdk.join("Release").join(FRAMEWORK);
        for dir in [&source, &sdk.join("include"), &debug, &framework] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(
            sdk.join("include/cef_version.h"),
            "#define CEF_VERSION_MAJOR 156\n",
        )
        .unwrap();
        fs::write(framework.join("binary"), "engine").unwrap();
        symlink("binary", framework.join(ENGINE)).unwrap();
        fs::write(source.join("build.sh"), r#"set -euo pipefail
out=$2
mkdir -p "$out/Frameworks"
cp -R "$1/Release/Chromium Embedded Framework.framework" "$out/Frameworks/"
printf shim > "$out/libddg_cef.dylib"
for name in 'DDG Helper' 'DDG Helper (Alerts)' 'DDG Helper (GPU)' 'DDG Helper (Plugin)' 'DDG Helper (Renderer)'; do
    contents="$out/Frameworks/$name.app/Contents"
    mkdir -p "$contents/MacOS"
    touch "$contents/Info.plist" "$contents/MacOS/$name"
done
"#).unwrap();
        Self {
            _temp: temp,
            source,
            sdk,
            debug,
        }
    }

    fn stage(&self) -> std::io::Result<()> {
        cef_bundle::stage(&self.source, &self.sdk, &self.debug)
    }

    fn bundle(&self) -> PathBuf {
        self.debug.join(BUNDLE)
    }
}

#[test]
fn only_same_host_arm64_macos_debug() {
    let arm = "aarch64-apple-darwin";
    let intel = "x86_64-apple-darwin";
    assert!(cef_bundle::enabled(arm, arm, "debug"));
    assert!(!cef_bundle::enabled(arm, arm, "release"));
    assert!(!cef_bundle::enabled(arm, intel, "debug"));
    assert!(!cef_bundle::enabled(intel, arm, "debug"));
    assert!(!cef_bundle::enabled(intel, intel, "debug"));
}

#[test]
fn incremental_and_rebuilds_when_inputs_or_outputs_change() {
    let f = Fixture::new();
    let lib = f.bundle().join(LIB);
    let engine = f.bundle().join("Frameworks").join(FRAMEWORK).join(ENGINE);
    f.stage().unwrap();
    let original = fs::metadata(&lib).unwrap();
    f.stage().unwrap();
    assert_eq!(original.ino(), fs::metadata(&lib).unwrap().ino());
    assert_eq!(
        original.modified().unwrap(),
        fs::metadata(&lib).unwrap().modified().unwrap()
    );
    assert!(engine.is_symlink());

    fs::write(
        f.sdk.join("Release").join(FRAMEWORK).join("binary"),
        "updated engine",
    )
    .unwrap();
    f.stage().unwrap();
    assert_eq!(fs::read_to_string(&engine).unwrap(), "updated engine");
    let updated = fs::metadata(&lib).unwrap();
    assert_ne!(updated.ino(), original.ino());

    fs::remove_file(engine.with_file_name("binary")).unwrap();
    fs::remove_file(&engine).unwrap();
    f.stage().unwrap();
    assert_eq!(fs::read_to_string(engine).unwrap(), "updated engine");
    assert_ne!(updated.ino(), fs::metadata(lib).unwrap().ino());
}

#[test]
fn invalid_sdk_and_failed_build_leave_previous_bundle_intact() {
    let f = Fixture::new();
    f.stage().unwrap();
    let lib = f.bundle().join(LIB);
    let original = fs::metadata(&lib).unwrap();
    let version = f.sdk.join("include/cef_version.h");
    fs::write(&version, "#define CEF_VERSION_MAJOR 155\n").unwrap();
    assert!(
        f.stage()
            .unwrap_err()
            .to_string()
            .contains("major version 156")
    );
    fs::write(version, "#define CEF_VERSION_MAJOR 156\n").unwrap();
    fs::write(
        f.source.join("build.sh"),
        "echo 'fixture build failure' >&2; exit 7\n",
    )
    .unwrap();
    assert!(
        f.stage()
            .unwrap_err()
            .to_string()
            .contains("fixture build failure")
    );
    assert_eq!(fs::metadata(lib).unwrap().ino(), original.ino());
    assert_eq!(fs::read_dir(&f.debug).unwrap().count(), 1);
}

#[test]
fn refuses_unowned_output_and_output_symlinks() {
    let f = Fixture::new();
    let bundle = f.bundle();
    fs::create_dir(&bundle).unwrap();
    assert!(f.stage().unwrap_err().to_string().contains("unowned"));
    fs::remove_dir(&bundle).unwrap();
    symlink(&f.sdk, &bundle).unwrap();
    assert!(f.stage().is_err());
    assert_eq!(fs::read_link(&bundle).unwrap(), f.sdk);
    fs::remove_file(&bundle).unwrap();

    f.stage().unwrap();
    let lib = bundle.join(LIB);
    fs::remove_file(&lib).unwrap();
    symlink(f.sdk.join("include/cef_version.h"), &lib).unwrap();
    assert!(f.stage().is_err());
    assert!(lib.is_symlink());
}

#[test]
fn refuses_escaping_framework_symlinks() {
    let f = Fixture::new();
    let sdk_framework = f.sdk.join("Release").join(FRAMEWORK);
    symlink(
        "../../include/cef_version.h",
        sdk_framework.join("external"),
    )
    .unwrap();
    assert!(
        f.stage()
            .unwrap_err()
            .to_string()
            .contains("symlink leaves its tree")
    );
    assert!(!f.bundle().exists());
}

#[test]
fn sdk_precedence_and_absence() {
    let f = Fixture::new();
    let home = Some(f.debug.clone().into_os_string());
    assert_eq!(
        cef_bundle::sdk_path(None, home.clone()).unwrap(),
        (f.debug.join(".cache/ddg/cef-156-macosarm64"), false)
    );
    assert_eq!(
        cef_bundle::sdk_path(Some(f.sdk.clone().into_os_string()), home).unwrap(),
        (f.sdk.clone(), true)
    );
    assert!(cef_bundle::sdk_path(None, None).is_err());
    assert!(cef_bundle::sdk_path(Some("".into()), None).is_err());
    // Non-Cargo profiles must not inspect the SDK or attempt to stage.
    cef_bundle::stage_for_cargo(&f.debug.join("target/release/build/native/out")).unwrap();
}
