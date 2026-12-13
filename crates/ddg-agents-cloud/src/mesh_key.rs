use crate::{
    Result, Secret,
    store::{Locked, StoreError},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

pub struct MeshStateKey(Zeroizing<[u8; 32]>);

impl std::fmt::Debug for MeshStateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

impl MeshStateKey {
    pub fn to_hex(&self) -> Zeroizing<String> {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut hex = Zeroizing::new(String::with_capacity(64));
        for &byte in self.0.iter() {
            hex.push(HEX[(byte >> 4) as usize] as char);
            hex.push(HEX[(byte & 0xf) as usize] as char);
        }
        hex
    }
}

#[derive(Deserialize, Serialize)]
struct Record {
    kek: Secret,
}

pub(crate) async fn derive(lock: &Locked, info: &str) -> Result<MeshStateKey> {
    let kek = if let Some(Record { kek }) = lock.read().await? {
        kek
    } else {
        let kek = Secret::random("")?;
        lock.write(Record { kek: kek.clone() }).await?;
        kek
    };
    let mut raw = Zeroizing::new([0; 32]);
    if URL_SAFE_NO_PAD
        .decode_slice(kek.raw(), raw.as_mut())
        .map_err(|_| StoreError::Record)?
        != raw.len()
    {
        return Err(StoreError::Record.into());
    }
    Ok(hkdf(&[], raw.as_slice(), info.as_bytes()))
}

fn hmac(key: &[u8], parts: &[&[u8]]) -> Zeroizing<[u8; 32]> {
    let mut block = Zeroizing::new([0; 64]);
    if key.len() > block.len() {
        let mut hash = Sha256::digest(key);
        block[..hash.len()].copy_from_slice(&hash);
        hash.as_mut_slice().zeroize();
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    for byte in block.iter_mut() {
        *byte ^= 0x36;
    }
    let mut inner = Sha256::new();
    inner.update(block.as_slice());
    for part in parts {
        inner.update(part);
    }
    let mut hash = inner.finalize();
    for byte in block.iter_mut() {
        *byte ^= 0x36 ^ 0x5c;
    }
    let mut outer = Sha256::new();
    outer.update(block.as_slice());
    outer.update(hash.as_slice());
    hash.as_mut_slice().zeroize();
    let mut hash = outer.finalize();
    let mut result = Zeroizing::new([0; 32]);
    result.copy_from_slice(&hash);
    hash.as_mut_slice().zeroize();
    result
}

// RFC 5869: empty salt pads to an all-zero HMAC key. A 32-byte
// output uses exactly the first expansion block, T(1).
fn hkdf(salt: &[u8], ikm: &[u8], info: &[u8]) -> MeshStateKey {
    let prk = hmac(salt, &[ikm]);
    MeshStateKey(hmac(prk.as_slice(), &[info, &[1]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc5869_sha256_vectors() {
        // A.1 and A.3, truncated to the required 32-byte output.
        let salt: Vec<u8> = (0..=12).collect();
        let info: Vec<u8> = (0xf0..=0xf9).collect();
        let ikm = [0x0b; 22];
        let key = hkdf(&salt, &ikm, &info);
        assert_eq!(
            &*key.to_hex(),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf"
        );
        assert_eq!(format!("{key:?}"), "[redacted]");
        assert_eq!(
            &*hkdf(&[], &ikm, &[]).to_hex(),
            "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_stored_kek_is_not_replaced() {
        use crate::{
            Error,
            origin::{Audience, OperatorKind, Origin},
            tests::fixture_store,
        };

        let (_dir, store) = fixture_store();
        let audience = Audience::mesh_state_operator(
            Origin::parse("https://example.com").unwrap(),
            OperatorKind::Cli,
        );
        let lock = store.lock(&audience).await.unwrap();
        for encoded in ["!", "AA"] {
            lock.write(Record {
                kek: Secret(Zeroizing::new(encoded.into())),
            })
            .await
            .unwrap();
            assert_eq!(
                derive(&lock, "fixture").await.unwrap_err(),
                Error::Store(StoreError::Record)
            );
            assert!(lock.read::<Record>().await.unwrap().unwrap().kek.raw() == encoded);
        }
    }
}
