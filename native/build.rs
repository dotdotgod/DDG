use std::{env, fs, path::PathBuf};

#[cfg(unix)]
mod browser_bundle;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod cef_bundle;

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

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if cef_bundle::enabled(
        env::var("HOST").as_deref().unwrap_or_default(),
        env::var("TARGET").as_deref().unwrap_or_default(),
        env::var("PROFILE").as_deref().unwrap_or_default(),
    ) {
        cef_bundle::stage_for_cargo(&out)
            .unwrap_or_else(|error| panic!("CEF development bundle not staged: {error}"));
    }

    println!("cargo:rerun-if-env-changed=DDG_REQUIRE_BROWSER");
    let required = env::var("DDG_REQUIRE_BROWSER").as_deref() == Ok("1");
    let skipped = if !cfg!(unix) || env::var_os("HOST") != env::var_os("TARGET") {
        Some("staging is only supported for same-target Unix builds")
    } else if !required && env::var("PROFILE").as_deref() != Ok("debug") {
        Some("set DDG_REQUIRE_BROWSER=1 to stage for this profile")
    } else {
        None
    };
    let result: std::io::Result<()> = if let Some(reason) = skipped {
        Err(std::io::Error::other(reason))
    } else {
        #[cfg(unix)]
        {
            browser_bundle::stage_for_cargo(&out)
        }
        #[cfg(not(unix))]
        unreachable!()
    };
    if let Err(error) = result {
        if required {
            panic!("Browser bundle required (DDG_REQUIRE_BROWSER=1): {error}");
        }
        println!("cargo:warning=Browser bundle not staged: {error}");
    }
}
