use std::{env, fs, io, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=DDG_HOST_BROWSER_ARCHIVE");
    println!("cargo:rustc-check-cfg=cfg(ddg_host_browser_embedded)");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
        && let Some(path) = env::var_os("DDG_HOST_BROWSER_ARCHIVE")
    {
        embed_browser(path.into());
    }
}

fn embed_browser(path: PathBuf) {
    let path = path
        .canonicalize()
        .expect("DDG_HOST_BROWSER_ARCHIVE must point to a build-time archive");
    let info = path.metadata().expect("read host browser archive metadata");
    assert!(
        info.is_file() && info.len() != 0,
        "expected a nonempty host browser archive"
    );
    let len = info.len();
    let display = path
        .to_str()
        .filter(|path| !path.contains(['\r', '\n']))
        .expect("DDG_HOST_BROWSER_ARCHIVE must be a printable UTF-8 path");
    println!("cargo:rerun-if-changed={display}");

    let target = env::var("TARGET").unwrap();
    let target_cc = format!("CC_{}", target.replace('-', "_"));
    println!("cargo:rerun-if-env-changed={target_cc}");
    let cc = env::var_os(&target_cc)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            assert_eq!(
                target,
                env::var("HOST").unwrap(),
                "set {target_cc} to a compiler for the target"
            );
            println!("cargo:rerun-if-env-changed=CC");
            env::var_os("CC")
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "cc".into())
        });

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap())
        .canonicalize()
        .unwrap();
    let staged = out.join("ddg-host-browser.tar.gz");
    if path != staged {
        // Use a fixed assembler filename; never put the environment path into assembly text.
        if let Err(error) = fs::remove_file(&staged)
            && error.kind() != io::ErrorKind::NotFound
        {
            panic!("remove previous staged host browser archive: {error}");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&path, &staged).expect("stage host browser archive link");
        #[cfg(not(unix))]
        fs::copy(&path, &staged).expect("stage host browser archive");
    }
    let source = format!(
        r#".section .rodata.ddg_host_browser,"a",%progbits
.globl ddg_host_browser_archive
.hidden ddg_host_browser_archive
.type ddg_host_browser_archive,%object
ddg_host_browser_archive:
.incbin "ddg-host-browser.tar.gz"
.size ddg_host_browser_archive, . - ddg_host_browser_archive
.if (. - ddg_host_browser_archive) != {len}
.error "host browser archive changed size during build"
.endif
.section .note.GNU-stack,"",%progbits
"#,
    );
    fs::write(out.join("ddg-host-browser.s"), source).expect("write host browser assembly");
    let status = Command::new(cc)
        .current_dir(&out)
        .args(["-c", "ddg-host-browser.s", "-o", "ddg-host-browser.o"])
        .status()
        .expect("run assembler for host browser archive");
    assert!(status.success(), "assemble host browser archive: {status}");

    fs::write(
        out.join("ddg-host-browser.rs"),
        format!("const ARCHIVE_LEN: usize = {len};\n"),
    )
    .expect("write host browser archive size");
    println!(
        "cargo:rustc-link-arg-bin=ddg-host={}",
        out.join("ddg-host-browser.o").display()
    );
    println!("cargo:rustc-cfg=ddg_host_browser_embedded");
}
