use super::*;
use std::io::{Cursor, Write};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

fn zip_files(names: &[&str], bytes: &[u8]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for name in names {
        zip.start_file(*name, options).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

#[test]
fn archive_streaming_limit_and_forged_size() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("extracted");
    let mut bytes = zip_files(&["binary"], &[0; 128]);
    let extract_bounded = |bytes: &[u8], max_bytes| {
        extract_zip_with_policy(
            Cursor::new(bytes),
            &dest,
            ExtractPolicy {
                max_bytes,
                ..ExtractPolicy::updater()
            },
        )
    };
    extract_bounded(&bytes, 128).unwrap();
    assert_eq!(fs::read(dest.join("binary")).unwrap(), [0; 128]);
    fs::remove_dir_all(&dest).unwrap();
    let err = extract_bounded(&bytes, 127).unwrap_err();
    assert_eq!(err.code, Code::ArchiveUnsafe);
    assert!(err.message().contains("uncompressed byte limit"), "{err}");
    assert!(!dest.exists());
    // Deliberately tiny fixture: inaccurate metadata must not set the actual-byte budget.
    let central = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    for offset in [22, central + 24] {
        bytes[offset..offset + 4].copy_from_slice(&1u32.to_le_bytes());
    }
    let error = extract_bounded(&bytes, 64).unwrap_err();
    assert_eq!(error.code, Code::ArchiveUnsafe);
    assert!(error.message().contains("uncompressed"), "{error}");
    assert!(!dest.exists());
    assert_eq!(MAX_UNCOMPRESSED_BYTES, 512 * 1024 * 1024);
}

// Independent SHA-256 vector: binary file digests, big-endian lengths, UTF-8 path order.
const PACKAGE_FILES: [(&str, u32, &[u8]); 3] = [
    ("é.txt", 0o644, b"utf8"),
    ("bin/Run.EXE", 0o754, b"run"),
    (".ddg-tree-meta.json", 0o644, b"package"),
];
const PACKAGE_DIGEST: &str = "dcbc3a4e23ecf3eca494e6d956d1c8fd568a542eef181431f0462865a920e207";

fn package_zip(files: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for &(name, mode, data) in files {
        zip.start_file(name, SimpleFileOptions::default().unix_permissions(mode))
            .unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn package_tar(files: &[(&str, u32, tar::EntryType, &[u8])]) -> Vec<u8> {
    use flate2::{Compression, write::GzEncoder};
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for &(name, mode, kind, body) in files {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_path(name).unwrap();
        header.set_mode(mode);
        header.set_size(body.len() as u64);
        if kind.is_symlink() || kind.is_hard_link() {
            header.set_link_name("elsewhere").unwrap();
        }
        header.set_cksum();
        builder.append(&header, body).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

#[test]
fn ut_02_archive_golden_external_metadata_and_reverification() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("releases").join(PACKAGE_DIGEST);
    fs::create_dir(root.parent().unwrap()).unwrap();
    let policy = ExtractPolicy::plugin();
    let zip = package_zip(&PACKAGE_FILES);
    let zip_tree = extract_zip_with_policy(Cursor::new(&zip), &root, policy)
        .unwrap()
        .unwrap();
    assert_eq!(zip_tree.package_tree_sha256, PACKAGE_DIGEST);
    assert_eq!(zip_tree.metadata.file_count, 3);
    assert!(zip_tree.metadata.exec_bits["bin/Run.EXE"]);
    assert!(!zip_tree.metadata.exec_bits["é.txt"]);
    assert!(extract_zip_with_policy(Cursor::new(&zip), &root, policy).is_err());
    let meta_dir = parent.path().join("meta");
    fs::create_dir(&meta_dir).unwrap();
    let meta = meta_dir.join(format!("{PACKAGE_DIGEST}.json"));
    fs::write(&meta, serde_json::to_vec(&zip_tree.metadata).unwrap()).unwrap();
    let metadata = serde_json::from_slice(&fs::read(meta).unwrap()).unwrap();
    assert_eq!(
        fs::read(root.join(".ddg-tree-meta.json")).unwrap(),
        b"package"
    );
    verify_package_tree(&root, PACKAGE_DIGEST, &metadata).unwrap();
    let manifest = root.join(".ddg-tree-meta.json");
    fs::write(&manifest, b"Package").unwrap();
    assert_eq!(
        verify_package_tree(&root, PACKAGE_DIGEST, &metadata)
            .unwrap_err()
            .code,
        Code::ChecksumMismatch
    );
    assert!(extract_zip_with_policy(Cursor::new(zip), &root, policy).is_err());
    assert_eq!(fs::read(&manifest).unwrap(), b"Package");
    fs::write(&manifest, b"package").unwrap();
    fs::write(root.join("extra"), b"").unwrap();
    assert!(verify_package_tree(&root, PACKAGE_DIGEST, &metadata).is_err());
    fs::remove_file(root.join("extra")).unwrap();
    fs::remove_file(&manifest).unwrap();
    assert!(verify_package_tree(&root, PACKAGE_DIGEST, &metadata).is_err());

    let tar = PACKAGE_FILES.map(|(name, mode, data)| (name, mode, tar::EntryType::Regular, data));
    let tar_tree =
        extract_tar_gz_with_policy(&package_tar(&tar)[..], &parent.path().join("tar"), policy)
            .unwrap()
            .unwrap();
    assert_eq!(tar_tree, zip_tree);
}

#[test]
fn ut_02_release_reverification_preserves_posix_modes_on_windows() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("release");
    let archive = package_zip(&[
        ("bin/run.sh", 0o755, b"shell"),
        ("bin/run.py", 0o755, b"python"),
        ("bin/data.cmd", 0o644, b"data"),
    ]);
    let tree = extract_zip_with_policy(Cursor::new(archive), &root, ExtractPolicy::plugin())
        .unwrap()
        .unwrap();
    assert!(tree.metadata.exec_bits["bin/run.sh"]);
    assert!(tree.metadata.exec_bits["bin/run.py"]);
    assert!(!tree.metadata.exec_bits["bin/data.cmd"]);
    let sidecar = serde_json::to_vec(&tree.metadata).unwrap();
    let mut metadata: PackageTreeMetadata = serde_json::from_slice(&sidecar).unwrap();
    verify_package_tree(&root, &tree.package_tree_sha256, &metadata).unwrap();

    *metadata.exec_bits.get_mut("bin/run.py").unwrap() = false;
    assert_eq!(
        verify_package_tree(&root, &tree.package_tree_sha256, &metadata)
            .unwrap_err()
            .code,
        Code::ChecksumMismatch
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.join("bin/run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            verify_package_tree(&root, &tree.package_tree_sha256, &tree.metadata)
                .unwrap_err()
                .code,
            Code::ChecksumMismatch
        );
    }
}

#[test]
fn ut_02_plugin_rejects_unsafe_paths_modes_types_and_limits() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("stage");
    let policy = ExtractPolicy::plugin();
    assert_eq!(
        (policy.max_bytes, policy.max_entries),
        (128 * 1024 * 1024, 1024)
    );
    let reject_zip = |archive| {
        assert_eq!(
            extract_zip_with_policy(Cursor::new(archive), &root, policy)
                .unwrap_err()
                .code,
            Code::ArchiveUnsafe
        );
        assert!(!root.exists());
    };
    for names in [
        vec!["A/file", "a/other"],
        vec!["é/file", "e\u{301}/other"],
        vec!["Straße/file", "STRASSE/other"],
        vec!["__MACOSX/file"],
        vec!["._file"],
        vec!["a:stream"],
        vec!["COM¹.txt"],
        vec!["bad\u{001f}name"],
        vec!["../file"],
    ] {
        reject_zip(zip_files(&names, b"x"));
    }
    let mut invalid_utf8 = zip_files(&["only-name"], b"");
    while let Some(i) = invalid_utf8.windows(9).position(|w| w == b"only-name") {
        invalid_utf8[i] = 0xff;
    }
    reject_zip(invalid_utf8);
    reject_zip(zip_links(&[("Example.app/link", "Versions/A/binary")]));
    let many: Vec<_> = (0..=policy.max_entries)
        .map(|i| format!("file{i}"))
        .collect();
    reject_zip(zip_files(
        &many.iter().map(String::as_str).collect::<Vec<_>>(),
        b"",
    ));
    let small = ExtractPolicy {
        max_bytes: 127,
        ..policy
    };
    assert_eq!(
        extract_zip_with_policy(Cursor::new(zip_files(&["file"], &[0; 128])), &root, small)
            .unwrap_err()
            .code,
        Code::ArchiveUnsafe
    );
    assert!(!root.exists());

    let reject_tar = |archive: &[u8], policy| {
        assert_eq!(
            extract_tar_gz_with_policy(archive, &root, policy)
                .unwrap_err()
                .code,
            Code::ArchiveUnsafe
        );
        assert!(!root.exists());
    };
    for kind in [
        tar::EntryType::Symlink,
        tar::EntryType::Link,
        tar::EntryType::Fifo,
        tar::EntryType::Char,
        tar::EntryType::Block,
    ] {
        reject_tar(&package_tar(&[("entry", 0o755, kind, b"")]), policy);
    }
    let files = [
        ("file", 0o644, tar::EntryType::Regular, &b"data"[..]),
        ("next", 0o644, tar::EntryType::Regular, &b""[..]),
    ];
    let archive = package_tar(&files);
    reject_tar(&archive, small);
    reject_tar(
        &archive,
        ExtractPolicy {
            max_entries: 1,
            ..policy
        },
    );
    for mode in [0o4755, 0o2755, 0o1755] {
        for (kind, data) in [
            (tar::EntryType::Regular, &b"x"[..]),
            (tar::EntryType::Directory, &b""[..]),
        ] {
            reject_tar(&package_tar(&[("entry", mode, kind, data)]), policy);
        }
        // ZipWriter masks special bits; vary the central POSIX attribute in this unit fixture.
        let mut zip = package_zip(&[("file", 0o755, b"x")]);
        let central = zip.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        zip[central + 40..central + 42].copy_from_slice(&(0o100000u16 | mode as u16).to_le_bytes());
        reject_zip(zip);
    }
}

#[test]
fn ut_02_manual_snapshot_and_cold_reverification() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let dest = dir.path().join("snapshot");
    fs::create_dir_all(source.join("bin")).unwrap();
    for (name, mode, data) in PACKAGE_FILES {
        let path = source.join(name);
        fs::write(&path, data).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(windows)]
        let _ = mode;
    }
    let tree = copy_manual_snapshot(&source, &dest).unwrap();
    assert_eq!(tree.package_tree_sha256, PACKAGE_DIGEST);
    let metadata = serde_json::from_slice(&serde_json::to_vec(&tree.metadata).unwrap()).unwrap();
    fs::write(source.join("bin/Run.EXE"), b"changed source").unwrap();
    verify_package_tree(&dest, PACKAGE_DIGEST, &metadata).unwrap();
    let mut wrong_mode = metadata;
    *wrong_mode.exec_bits.get_mut("bin/Run.EXE").unwrap() = false;
    assert!(verify_package_tree(&dest, PACKAGE_DIGEST, &wrong_mode).is_err());
    fs::hard_link(dest.join("bin/Run.EXE"), dir.path().join("outside")).unwrap();
    assert!(verify_package_tree(&dest, PACKAGE_DIGEST, &tree.metadata).is_err());
    let failed = dir.path().join("failed");
    assert!(copy_manual_snapshot(&dest, &failed).is_err());
    assert!(!failed.exists());
    #[cfg(unix)]
    {
        let linked = dir.path().join("linked");
        std::os::unix::fs::symlink(&source, &linked).unwrap();
        assert!(copy_manual_snapshot(&linked, &failed).is_err());
        std::os::unix::fs::symlink(&dest, source.join("linked-dir")).unwrap();
        assert!(copy_manual_snapshot(&source, &failed).is_err());
        assert!(!failed.exists());
    }
}

#[test]
fn ut_02_windows_manual_mode_vector() {
    for name in ["run.EXE", "run.CmD", "run.bat", "run.PS1", "run.CoM"] {
        assert!(windows_exec_bit(Path::new(name)), "{name}");
    }
    for name in ["run", "run.sh", "run.exe.txt", "run.exe/regular"] {
        assert!(!windows_exec_bit(Path::new(name)), "{name}");
    }
}

#[test]
fn archive_rejects_unsafe_paths_duplicates_and_entry_count() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("extracted");
    for names in [
        vec!["a", "./a"],
        vec!["__MACOSX/file"],
        vec!["nested/._name"],
        vec!["../relative"],
        vec!["/absolute"],
        vec!["C:/drive"],
        vec!["a:stream"],
        vec!["NUL.txt"],
        vec!["CON"],
        vec!["LPT9.log"],
        vec!["COM1 .txt"],
        vec!["trailing."],
        vec!["trailing "],
        vec![r"\\server\share"],
        vec!["a\0b"],
    ] {
        assert_eq!(
            extract_zip(Cursor::new(zip_files(&names, b"x")), &dest)
                .unwrap_err()
                .code,
            Code::ArchiveUnsafe,
            "{names:?}"
        );
        assert!(!dest.exists());
    }
    let many: Vec<_> = (0..=MAX_ENTRIES).map(|i| format!("file{i}")).collect();
    let names: Vec<_> = many.iter().map(String::as_str).collect();
    assert_eq!(
        extract_zip(Cursor::new(zip_files(&names, b"")), &dest)
            .unwrap_err()
            .code,
        Code::ArchiveUnsafe
    );
    assert!(!dest.exists());
    // Verify detection before zip's central-directory name deduplication can hide a record.
    let mut bytes = zip_files(&["alpha", "bravo"], b"");
    let entry = bytes.windows(5).rposition(|w| w == b"bravo").unwrap();
    bytes[entry..entry + 5].copy_from_slice(b"alpha");
    assert_eq!(
        extract_zip(Cursor::new(bytes), &dest).unwrap_err().code,
        Code::ArchiveUnsafe
    );
}

fn zip_links(links: &[(&str, &str)]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default();
    zip.start_file("Example.app/Versions/A/binary", options)
        .unwrap();
    zip.write_all(b"binary").unwrap();
    zip.start_file("not-in-bundle", options).unwrap();
    for (name, target) in links {
        zip.add_symlink(*name, *target, options).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

#[test]
fn archive_rejects_symlink_chain_escape_and_children() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("extracted");
    for links in [
        vec![
            ("Example.app/Versions/Current", "A"),
            (
                "Example.app/link",
                "Versions/Current/../../../not-in-bundle",
            ),
        ],
        vec![("Example.app/a", "b"), ("Example.app/b", "a")],
        vec![("Example.app/Versions", "link")],
        vec![("other-link", "not-in-bundle")],
    ] {
        assert_eq!(
            extract_zip(Cursor::new(zip_links(&links)), &dest)
                .unwrap_err()
                .code,
            Code::ArchiveUnsafe
        );
        assert!(!dest.exists());
    }
    #[cfg(unix)]
    {
        let links = [
            ("Example.app/Versions/Current", "A"),
            ("Example.app/link", "Versions/Current/binary"),
        ];
        extract_zip(Cursor::new(zip_links(&links)), &dest).unwrap();
        assert_eq!(fs::read(dest.join("Example.app/link")).unwrap(), b"binary");
    }
}

fn tar_gz(kind: tar::EntryType) -> Vec<u8> {
    use flate2::{Compression, write::GzEncoder};
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(kind);
    header.set_path("entry").unwrap();
    header.set_mode(0o755);
    let body: &[u8] = if kind.is_file() { b"tar" } else { b"" };
    header.set_size(body.len() as u64);
    if kind.is_hard_link() {
        header.set_link_name("elsewhere").unwrap();
    }
    header.set_cksum();
    builder.append(&header, body).unwrap();
    builder.into_inner().unwrap().finish().unwrap()
}

#[test]
fn archive_tar_and_disk_space() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("extracted");
    for kind in [
        tar::EntryType::Link,
        tar::EntryType::Fifo,
        tar::EntryType::Char,
        tar::EntryType::Block,
    ] {
        assert_eq!(
            extract_tar_gz(&tar_gz(kind)[..], &dest).unwrap_err().code,
            Code::ArchiveUnsafe
        );
        assert!(!dest.exists());
    }
    extract_tar_gz(&tar_gz(tar::EntryType::Regular)[..], &dest).unwrap();
    assert_eq!(fs::read(dest.join("entry")).unwrap(), b"tar");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_ne!(
            fs::metadata(dest.join("entry"))
                .unwrap()
                .permissions()
                .mode()
                & 0o100,
            0
        );
    }
    assert!(check_disk_space(dir.path(), 0).is_ok());
    assert_eq!(
        check_disk_space(dir.path(), u64::MAX).unwrap_err().code,
        Code::InsufficientDiskSpace
    );
}
