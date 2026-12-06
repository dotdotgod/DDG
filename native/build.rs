use std::{env, fs, path::PathBuf};

fn main() {
    // The build script runs on the host, but this framework links into the target.
    #[cfg(target_os = "macos")]
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/platform/macos/macos_notify.m");
        cc::Build::new()
            .file("src/platform/macos/macos_notify.m")
            .flag("-fobjc-arc")
            .compile("ddg_macos_notify");
        println!("cargo:rerun-if-changed=src/platform/macos/macos_ime.m");
        cc::Build::new()
            .file("src/platform/macos/macos_ime.m")
            .flag("-fobjc-arc")
            .compile("ddg_macos_ime");
        println!("cargo:rerun-if-changed=src/platform/macos/macos_file_drop.m");
        cc::Build::new()
            .file("src/platform/macos/macos_file_drop.m")
            .flag("-fobjc-arc")
            .compile("ddg_macos_file_drop");
        println!("cargo:rerun-if-changed=src/platform/macos/macos_clipboard.m");
        cc::Build::new()
            .file("src/platform/macos/macos_clipboard.m")
            .flag("-fobjc-arc")
            .compile("ddg_macos_clipboard");
        for framework in ["UserNotifications", "AppKit", "Foundation", "Carbon"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
    let dir = "assets/icons/programs";
    println!("cargo:rerun-if-changed={dir}");
    let mut paths: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "svg"))
        .collect();
    paths.sort_unstable();
    let mut source = String::from(
        "fn program_asset(key: &str) -> Option<(&'static str, &'static [u8])> {\n    Some(match key {\n",
    );
    for path in paths {
        let key = path.file_stem().unwrap().to_str().unwrap();
        source.push_str(&format!(
            "        {key:?} => ({name:?}, include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), {file:?}))),\n",
            name = format!("programs/{key}.svg"),
            file = format!("/{dir}/{key}.svg"),
        ));
    }
    source.push_str("        _ => return None,\n    })\n}\n");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("program_assets.rs"), source).unwrap();
}
