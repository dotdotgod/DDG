#![cfg(unix)]

#[allow(dead_code)]
#[path = "../browser_bundle.rs"]
mod browser_bundle;

use browser_bundle::{BUNDLE_DIR, MODULES, stage};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::PathBuf,
};

struct Fixture {
    _temp: tempfile::TempDir,
    source: PathBuf,
    node: PathBuf,
    output: PathBuf,
    bundle: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let node = temp.path().join("node");
        let output = temp.path().join("output");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&output).unwrap();
        for name in MODULES {
            fs::write(source.join(name), name).unwrap();
        }
        fs::write(source.join("do-not-copy.mjs"), "extra").unwrap();
        fs::write(&node, "fake executable for copy tests").unwrap();
        fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();
        let bundle = output.join(BUNDLE_DIR);
        Self {
            _temp: temp,
            source,
            node,
            output,
            bundle,
        }
    }

    fn stage(&self) -> std::io::Result<()> {
        stage(&self.source, &self.node, &self.output)
    }
}

#[test]
fn stages_exact_bundle_then_updates_only_changed_files() {
    let f = Fixture::new();
    f.stage().unwrap();
    let mut entries: Vec<_> = fs::read_dir(&f.bundle)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    entries.sort_unstable();
    let mut expected: Vec<_> = MODULES.into_iter().chain(["node"]).collect();
    expected.sort_unstable();
    assert_eq!(entries, expected);
    for name in MODULES {
        assert_eq!(fs::read_to_string(f.bundle.join(name)).unwrap(), name);
    }
    let node = f.bundle.join("node");
    let meta = fs::metadata(&node).unwrap();
    assert_eq!(meta.mode() & 0o777, 0o755);
    assert_eq!(fs::read(&node).unwrap(), fs::read(&f.node).unwrap());

    let entry = f.bundle.join(MODULES[0]);
    let old = fs::File::open(&entry).unwrap();
    let alias = f.output.join("hard-link-to-old-entry");
    fs::hard_link(&entry, &alias).unwrap();
    let new = "x".repeat(MODULES[0].len()); // A same-size edit must not be skipped.
    fs::write(f.source.join(MODULES[0]), &new).unwrap();
    fs::remove_file(f.bundle.join(MODULES[1])).unwrap();
    f.stage().unwrap();
    assert_eq!(fs::read_to_string(&entry).unwrap(), new);
    assert_ne!(
        fs::metadata(&entry).unwrap().ino(),
        old.metadata().unwrap().ino()
    );
    assert_eq!(fs::read_to_string(&alias).unwrap(), MODULES[0]);
    assert_eq!(
        fs::read_to_string(f.bundle.join(MODULES[1])).unwrap(),
        MODULES[1]
    );
    assert_eq!(fs::metadata(&node).unwrap().ino(), meta.ino());
}

#[test]
fn refreshes_legacy_bundle_without_touching_other_files() {
    let f = Fixture::new();
    f.stage().unwrap();
    let obsolete = ["dev-tabs.mjs", "inspector.mjs", "notes.mjs", "drafts.mjs", "submit.mjs", "native-feedback.mjs"];
    for name in obsolete {
        fs::write(f.bundle.join(name), name).unwrap();
    }
    let unknown = f.bundle.join("unrecognized");
    fs::write(&unknown, "keep").unwrap();
    assert!(f.stage().is_err());
    assert!(obsolete.iter().all(|name| f.bundle.join(name).is_file()));
    fs::remove_file(&unknown).unwrap();
    let old = f.bundle.join(obsolete[0]);
    let outside = f.output.join("outside");
    fs::write(&outside, "keep").unwrap();
    fs::remove_file(&old).unwrap();
    symlink(&outside, &old).unwrap();
    assert!(f.stage().is_err());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
    fs::remove_file(&old).unwrap();
    fs::hard_link(&outside, &old).unwrap();
    f.stage().unwrap();
    assert!(obsolete.iter().all(|name| !f.bundle.join(name).exists()));
    assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
    assert_eq!(fs::read_dir(&f.bundle).unwrap().count(), MODULES.len() + 1);
    assert_eq!(fs::read_to_string(f.bundle.join("host-browser.mjs")).unwrap(), "host-browser.mjs");
}

#[test]
fn rejects_symlink_bundle_and_symlink_entries_without_writing() {
    let f = Fixture::new();
    let outside = f.output.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &f.bundle).unwrap();
    assert!(f.stage().is_err());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    fs::remove_file(&f.bundle).unwrap();

    f.stage().unwrap();
    let entry = f.bundle.join(MODULES[0]);
    fs::write(f.source.join(MODULES[0]), "changed").unwrap();
    let last = f.bundle.join("node");
    fs::remove_file(&last).unwrap();
    symlink(outside.join("missing"), &last).unwrap();
    assert!(f.stage().is_err());
    assert!(fs::symlink_metadata(last).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(entry).unwrap(), MODULES[0]);
}

#[test]
fn rejects_unknown_output_and_symlink_input_without_writing() {
    let f = Fixture::new();
    let input = f.source.join(MODULES[0]);
    fs::remove_file(&input).unwrap();
    symlink(f.source.join(MODULES[1]), &input).unwrap();
    assert!(f.stage().is_err());
    assert!(!f.bundle.exists());
    fs::remove_file(&input).unwrap();
    fs::write(&input, MODULES[0]).unwrap();

    f.stage().unwrap();
    fs::write(&input, "changed").unwrap();
    let unknown = f.bundle.join("user-file");
    fs::write(&unknown, "keep").unwrap();
    assert!(f.stage().is_err());
    assert_eq!(fs::read_to_string(&unknown).unwrap(), "keep");
    assert_eq!(
        fs::read_to_string(f.bundle.join(MODULES[0])).unwrap(),
        MODULES[0]
    );
}
