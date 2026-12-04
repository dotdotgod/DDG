use ddg_agents_update::{
    integrity::{RELEASE_PUBKEYS, verify_manifest},
    version::ReleaseTag,
};
use std::{env, fs, io::ErrorKind, path::PathBuf};

// DER SubjectPublicKeyInfo prefix for a raw 32-byte Ed25519 public key (RFC 8410).
const ED25519_SPKI: &[u8] = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tag = ReleaseTag::parse(&env::var("TAG")?)?;
    let dir = PathBuf::from(env::var("DIST")?);
    let detached = match fs::read(dir.join("manifest.json.sig")) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    if detached.is_some() == RELEASE_PUBKEYS.is_empty() {
        return Err("unexpected manifest signature presence for the updater signing phase".into());
    }
    let installer = fs::read(env::var("INSTALLER_DER_PATH")?)?;
    let installer_key = installer
        .strip_prefix(ED25519_SPKI)
        .filter(|key| key.len() == 32)
        .ok_or("expected an Ed25519 SPKI installer pin")?;
    if RELEASE_PUBKEYS.iter().any(|(_, key)| key == installer_key) {
        return Err("installer Ed25519 pin must not reuse an updater key".into());
    }
    verify_manifest(&fs::read(dir.join("manifest.json"))?, detached.as_deref(), &tag)?;
    Ok(())
}
