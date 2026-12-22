use std::{
    env,
    ffi::{CString, OsString, c_char, c_int, c_uint},
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) const BUNDLE: &str = "ddg-cef";
const LIB: &str = "libddg_cef.dylib";
const STAMP: &str = ".ddg-cef-stage-v1";
pub(crate) const FRAMEWORK: &str = "Chromium Embedded Framework.framework";
const ENGINE: &str = "Chromium Embedded Framework";
const HELPERS: [&str; 5] = [
    "DDG Helper",
    "DDG Helper (Alerts)",
    "DDG Helper (GPU)",
    "DDG Helper (Plugin)",
    "DDG Helper (Renderer)",
];

pub(crate) fn enabled(host: &str, target: &str, profile: &str) -> bool {
    host == "aarch64-apple-darwin" && target == host && profile == "debug"
}

fn watch(path: &Path) {
    println!("cargo:rerun-if-changed={}", path.display());
}

pub(crate) fn sdk_path(
    explicit: Option<OsString>,
    home: Option<OsString>,
) -> io::Result<(PathBuf, bool)> {
    if let Some(path) = explicit {
        return Ok((std::path::absolute(path)?, true));
    }
    let home = home
        .filter(|value| !value.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is unset"))?;
    Ok((
        std::path::absolute(home)?.join(".cache/ddg/cef-156-macosarm64"),
        false,
    ))
}

pub(crate) fn stage_for_cargo(out: &Path) -> io::Result<()> {
    // Cargo's dev artifacts are in debug; custom dev-derived profiles are not.
    let Some(debug) = out
        .ancestors()
        .find(|p| p.file_name().is_some_and(|name| name == "build"))
        .and_then(Path::parent)
        .filter(|parent| parent.file_name().is_some_and(|name| name == "debug"))
    else {
        return Ok(());
    };
    println!("cargo:rerun-if-env-changed=DDG_CEF_SDK");
    println!("cargo:rerun-if-env-changed=HOME");
    let (sdk, explicit) = match sdk_path(env::var_os("DDG_CEF_SDK"), env::var_os("HOME")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            println!("cargo:warning=CEF SDK unavailable ({e}); set DDG_CEF_SDK to stage CEF");
            return Ok(());
        }
        result => result?,
    };
    match fs::symlink_metadata(&sdk) {
        Err(e) if !explicit && e.kind() == io::ErrorKind::NotFound => {
            // Keep probing so a later local SDK provisioning works without cargo clean.
            watch(&sdk);
            println!(
                "cargo:warning=CEF SDK missing at {}; building core only (or set DDG_CEF_SDK)",
                sdk.display()
            );
            return Ok(());
        }
        result => {
            result.map_err(|e| at(&sdk, e))?;
        }
    }
    let resolved = sdk.canonicalize().map_err(|e| at(&sdk, e))?;
    if resolved != sdk {
        watch(&sdk);
    }
    let source = Path::new("cef").canonicalize()?;
    let debug = debug.canonicalize()?;
    stage(&source, &resolved, &debug)
}

fn at(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn invalid(path: &Path, why: &str) -> io::Error {
    at(path, io::Error::new(io::ErrorKind::InvalidData, why))
}

fn tree(path: &Path, root: &Path, hash: &mut DefaultHasher) -> io::Result<()> {
    let meta = fs::symlink_metadata(path).map_err(|e| at(path, e))?;
    path.strip_prefix(root).expect("within tree").hash(hash);
    (meta.mode(), meta.len(), meta.ino(), meta.modified()?).hash(hash);
    if meta.is_dir() {
        let mut children = fs::read_dir(path)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<io::Result<Vec<_>>>()?;
        children.sort_unstable();
        for child in children {
            tree(&child, root, hash)?;
        }
    } else if meta.is_symlink() {
        let target = fs::read_link(path)?;
        if target.is_absolute() || !path.canonicalize()?.starts_with(root) {
            return Err(invalid(path, "symlink leaves its tree"));
        }
        target.hash(hash);
    } else if !meta.is_file() {
        return Err(invalid(
            path,
            "expected a regular file, directory or internal symlink",
        ));
    }
    Ok(())
}

fn optional(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some).map_err(|e| at(path, e)),
    }
}

fn real(path: &Path, directory: bool) -> io::Result<bool> {
    match optional(path)? {
        Some(meta)
            if if directory {
                meta.is_dir()
            } else {
                meta.is_file()
            } =>
        {
            Ok(true)
        }
        Some(_) => Err(invalid(
            path,
            "unexpected file type (symlinks are not allowed here)",
        )),
        None => Ok(false),
    }
}

fn owned(bundle: &Path) -> io::Result<Option<String>> {
    if !real(bundle, true)? {
        return Ok(None);
    }
    let stamp = bundle.join(STAMP);
    if !real(&stamp, false)? {
        return Err(invalid(
            bundle,
            "refusing to replace an unowned CEF directory",
        ));
    }
    let value = fs::read_to_string(&stamp)?;
    if !matches!(value.len(), 16 | 32) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid(&stamp, "invalid CEF ownership stamp"));
    }
    for entry in fs::read_dir(bundle)? {
        let entry = entry?;
        if ![STAMP, LIB, "Frameworks"]
            .iter()
            .any(|name| entry.file_name() == *name)
        {
            return Err(invalid(&entry.path(), "unexpected CEF bundle entry"));
        }
    }
    Ok(Some(value))
}

fn output_id(bundle: &Path) -> io::Result<Option<u64>> {
    let library = bundle.join(LIB);
    let mut complete = real(&library, false)?;
    let frameworks = bundle.join("Frameworks");
    if !real(&frameworks, true)? {
        return Ok(None);
    }
    let mut fingerprint = DefaultHasher::new();
    for entry in fs::read_dir(&frameworks)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir()
            || (entry.file_name() != FRAMEWORK
                && !HELPERS
                    .iter()
                    .any(|name| entry.file_name() == format!("{name}.app").as_str()))
        {
            return Err(invalid(&entry.path(), "unexpected CEF framework or helper"));
        }
    }
    tree(&frameworks, &frameworks, &mut fingerprint)?;
    complete &= frameworks.join(FRAMEWORK).join(ENGINE).is_file();
    for name in HELPERS {
        let contents = frameworks.join(format!("{name}.app/Contents"));
        complete &=
            contents.join("Info.plist").is_file() && contents.join("MacOS").join(name).is_file();
    }
    if complete {
        tree(&library, &library, &mut fingerprint)?;
    }
    Ok(complete.then(|| fingerprint.finish()))
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

unsafe extern "C" {
    fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
}

fn publish(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    const RENAME_SWAP: c_uint = 0x02;
    const RENAME_EXCL: c_uint = 0x04;
    let from = CString::new(from.as_os_str().as_bytes())?;
    let dest = CString::new(to.as_os_str().as_bytes())?;
    // Swap keeps the previous complete bundle live until the replacement is ready;
    // EXCL never overwrites a directory that appeared after the initial check.
    let result = unsafe {
        renamex_np(
            from.as_ptr(),
            dest.as_ptr(),
            if replace { RENAME_SWAP } else { RENAME_EXCL },
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(at(to, io::Error::last_os_error()))
    }
}

pub(crate) fn stage(source: &Path, sdk: &Path, debug: &Path) -> io::Result<()> {
    if debug.starts_with(sdk) {
        return Err(invalid(debug, "CEF output cannot be inside SDK_ROOT"));
    }
    let bundle = debug.join(BUNDLE);
    let old = owned(&bundle)?;
    let existing = if old.is_some() {
        output_id(&bundle)?
    } else {
        None
    };
    let include = sdk.join("include");
    let framework = sdk.join("Release").join(FRAMEWORK);
    for path in [&include, &framework] {
        if !real(path, true)? || !path.canonicalize()?.starts_with(sdk) {
            return Err(invalid(path, "expected a directory within the CEF SDK"));
        }
    }
    let version = include.join("cef_version.h");
    let mut fingerprint = DefaultHasher::new();
    for path in [source, &include, &framework] {
        path.hash(&mut fingerprint);
        tree(path, path, &mut fingerprint)?;
        watch(path);
    }
    if !fs::read_to_string(&version)
        .map_err(|e| at(&version, e))?
        .lines()
        .any(|line| {
            line.split_whitespace()
                .eq(["#define", "CEF_VERSION_MAJOR", "156"])
        })
    {
        return Err(invalid(&version, "expected CEF SDK major version 156"));
    }
    let input_id = fingerprint.finish();
    let stamp = |output_id| format!("{input_id:016x}{output_id:016x}");
    if existing
        .map(stamp)
        .as_ref()
        .is_none_or(|id| Some(id) != old.as_ref())
    {
        let temp = Command::new("/usr/bin/mktemp")
            .arg("-d")
            .arg(debug.join(".ddg-cef.XXXXXXXX"))
            .output()?;
        if !temp.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&temp.stderr).into_owned(),
            ));
        }
        let path = temp.stdout.strip_suffix(b"\n").unwrap_or(&temp.stdout);
        let scratch = Scratch(PathBuf::from(std::ffi::OsStr::from_bytes(path)));
        let fresh = scratch.0.join(BUNDLE);
        let result = Command::new("/bin/bash")
            .arg(source.join("build.sh"))
            .arg(sdk)
            .arg(&fresh)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .output()?;
        if !result.status.success() {
            return Err(io::Error::other(format!(
                "{} failed ({}): {}",
                source.join("build.sh").display(),
                result.status,
                String::from_utf8_lossy(&result.stderr).trim()
            )));
        }
        let output_id = output_id(&fresh)?
            .ok_or_else(|| invalid(&fresh, "build.sh produced an incomplete CEF bundle"))?;
        fs::write(fresh.join(STAMP), stamp(output_id))?;
        if owned(&bundle)? != old {
            return Err(invalid(&bundle, "CEF output changed during staging"));
        }
        publish(&fresh, &bundle, old.is_some())?;
    }
    watch(&bundle);
    Ok(())
}
