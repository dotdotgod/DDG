use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{self, Command},
};

pub(crate) const BUNDLE_DIR: &str = "ddg-plugin-browser";
// Keep in sync with test/bundle-browser.mjs and transport's service_bridge.rs.
pub(crate) const MODULES: [&str; 8] = [
    "service-browser.mjs",
    "local-browser.mjs",
    "host-browser.mjs",
    "policy.mjs",
    "proxy.mjs",
    "runtime.mjs",
    "service-sdk.mjs",
    "embedded.mjs",
];

// Allow these names only when refreshing a Cargo output from an older build.
const RETIRED_MODULES: [&str; 6] = [
    "dev-tabs.mjs",
    "inspector.mjs",
    "notes.mjs",
    "drafts.mjs",
    "submit.mjs",
    "native-feedback.mjs",
];

fn names() -> impl Iterator<Item = &'static str> {
    MODULES.into_iter().chain(["node"])
}

fn watch(path: &Path) {
    println!("cargo:rerun-if-changed={}", path.display());
}

pub(crate) fn stage_for_cargo(out: &Path) -> io::Result<()> {
    let native = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).canonicalize()?;
    let source = native.ancestors().nth(2).unwrap().join(BUNDLE_DIR);
    // Cargo sets OUT_DIR to <profile>/build/<unit>/out (or build/<pkg>/<unit>/out).
    let output = out
        .ancestors()
        .skip(1)
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(Path::parent)
        .ok_or_else(|| io::Error::other(format!("unexpected Cargo OUT_DIR: {}", out.display())))?;
    let output = output.canonicalize()?;
    let bundle = output.join(BUNDLE_DIR);
    for name in MODULES {
        watch(&source.join(name));
    }
    for name in names() {
        watch(&bundle.join(name));
    }
    // Watch the bundle itself for additions, but never recurse through a foreign directory.
    if directory_exists(&bundle)? {
        validate_output(&bundle)?;
        watch(&bundle);
    }
    if !directory_exists(&source)? {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("private Browser checkout missing: {}", source.display()),
        ));
    }
    println!("cargo:rerun-if-env-changed=PATH");
    let node = find_node()?;
    stage(&source, &node, &output)?;
    watch(&bundle);
    Ok(())
}

fn find_node() -> io::Result<PathBuf> {
    let mut missing = Vec::new();
    for dir in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        // PATH entries can be relative to the build script's working directory.
        let candidate = std::path::absolute(dir.join("node"))?;
        let Ok(node) = candidate.canonicalize() else {
            missing.push(candidate);
            continue;
        };
        watch(&candidate);
        if candidate != node {
            watch(&node);
        }
        if executable(&node).is_ok_and(|m| m.is_some()) && node_22_or_later(&node) {
            return Ok(node);
        }
    }
    for path in missing {
        watch(&path);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no installed Node.js 22 or newer found on PATH",
    ))
}

fn node_22_or_later(node: &Path) -> bool {
    let Ok(mut file) = fs::File::open(node) else {
        return false;
    };
    // Reject launcher scripts: only the executable itself can be bundled.
    let mut magic = [0; 4];
    if file.read_exact(&mut magic).is_err()
        || !matches!(
            u32::from_be_bytes(magic),
            0x7f454c46
                | 0xfeedface
                | 0xcefaedfe
                | 0xfeedfacf
                | 0xcffaedfe
                | 0xcafebabe
                | 0xbebafeca
                | 0xcafebabf
                | 0xbfbafeca
        )
    {
        return false;
    }
    Command::new(node)
        .arg("--version")
        .env_clear() // In particular, never load JavaScript through NODE_OPTIONS.
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && std::str::from_utf8(&output.stdout)
                    .ok()
                    .and_then(|v| v.trim().strip_prefix('v')?.split_once('.'))
                    .and_then(|(major, _)| major.parse::<u32>().ok())
                    .is_some_and(|major| major >= 22)
        })
}

fn unexpected(path: &Path, expected: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("expected {expected} at {}", path.display()),
    )
}

fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn directory_exists(path: &Path) -> io::Result<bool> {
    match metadata(path)? {
        Some(meta) if meta.is_dir() => Ok(true),
        None => Ok(false),
        _ => Err(unexpected(path, "a real directory")),
    }
}

fn regular(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match metadata(path)? {
        Some(meta) if meta.is_file() => Ok(Some(meta)),
        None => Ok(None),
        _ => Err(unexpected(path, "a regular file")),
    }
}

fn executable(path: &Path) -> io::Result<Option<fs::Metadata>> {
    let meta = regular(path)?;
    if meta.as_ref().is_some_and(|m| m.mode() & 0o111 == 0) {
        return Err(unexpected(path, "an executable file"));
    }
    Ok(meta)
}

fn validate_output(bundle: &Path) -> io::Result<Vec<(PathBuf, fs::Metadata)>> {
    let mut retired = Vec::new();
    for entry in fs::read_dir(bundle)? {
        let entry = entry?;
        let name = entry.file_name();
        let obsolete = RETIRED_MODULES.iter().any(|&module| name == module);
        if !entry.file_type()?.is_file() || !(obsolete || names().any(|module| name == module)) {
            return Err(unexpected(&entry.path(), "an allowlisted regular bundle file"));
        }
        if obsolete {
            let path = entry.path();
            if let Some(meta) = regular(&path)? {
                retired.push((path, meta));
            }
        }
    }
    Ok(retired)
}

pub(crate) fn stage(source: &Path, node: &Path, output: &Path) -> io::Result<()> {
    if !directory_exists(source)? {
        return Err(unexpected(source, "a Browser checkout directory"));
    }
    let bundle = output.join(BUNDLE_DIR);
    let existing = directory_exists(&bundle)?;
    let retired = if existing { validate_output(&bundle)? } else { Vec::new() };
    let mut changes = Vec::new();
    for name in names() {
        let input = if name == "node" {
            node.to_owned()
        } else {
            source.join(name)
        };
        let input_meta = if name == "node" {
            executable(&input)?
        } else {
            regular(&input)?
        }
        .ok_or_else(|| unexpected(&input, "an existing bundle input"))?;
        let dest = bundle.join(name);
        let dest_meta = regular(&dest)?;
        let mode = input_meta.mode() & 0o777;
        if let Some(meta) = &dest_meta
            && meta.mode() & 0o7777 == mode
            && meta.len() == input_meta.len()
            && same_contents(&input, &dest)?
        {
            continue;
        }
        changes.push((input, dest, dest_meta, mode));
    }
    if changes.is_empty() {
        return remove_retired(retired);
    }

    // Prepare every copy off to the side before publishing any of them.
    let scratch = Scratch::new(output)?;
    for (input, dest, _, mode) in &changes {
        let temp = scratch.0.join(dest.file_name().unwrap());
        fs::copy(input, &temp)?;
        fs::set_permissions(&temp, fs::Permissions::from_mode(*mode))?;
    }
    if !existing {
        fs::create_dir(&bundle)?;
    }
    if !directory_exists(&bundle)? {
        return Err(unexpected(&bundle, "a real directory"));
    }
    validate_output(&bundle)?;
    for (_, dest, previous, _) in changes {
        let temp = scratch.0.join(dest.file_name().unwrap());
        match previous {
            // Exclusive publication cannot overwrite a file that appeared since preflight.
            None => fs::hard_link(&temp, &dest)?,
            Some(previous) => {
                if !regular(&dest)?
                    .is_some_and(|m| m.dev() == previous.dev() && m.ino() == previous.ino())
                {
                    return Err(unexpected(
                        &dest,
                        "the same bundle file checked before copying",
                    ));
                }
                // Replace the inode, not its contents (it may have other hard links).
                fs::rename(&temp, &dest)?;
            }
        }
    }
    remove_retired(retired)
}

fn remove_retired(retired: Vec<(PathBuf, fs::Metadata)>) -> io::Result<()> {
    for (path, previous) in retired {
        match regular(&path)? {
            Some(m) if m.dev() == previous.dev() && m.ino() == previous.ino() => fs::remove_file(path)?,
            None => {}
            _ => return Err(unexpected(&path, "the same retired bundle file checked before copying")),
        }
    }
    Ok(())
}

fn same_contents(a: &Path, b: &Path) -> io::Result<bool> {
    let (mut a, mut b) = (
        BufReader::new(fs::File::open(a)?),
        BufReader::new(fs::File::open(b)?),
    );
    loop {
        let (left, right) = (a.fill_buf()?, b.fill_buf()?);
        let n = left.len().min(right.len());
        if n == 0 {
            return Ok(left.is_empty() && right.is_empty());
        }
        if left[..n] != right[..n] {
            return Ok(false);
        }
        a.consume(n);
        b.consume(n);
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(parent: &Path) -> io::Result<Self> {
        for id in 0.. {
            let path = parent.join(format!(".{BUNDLE_DIR}-{}-{id}", process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        unreachable!()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for name in names() {
            let _ = fs::remove_file(self.0.join(name));
        }
        let _ = fs::remove_dir(&self.0);
    }
}
