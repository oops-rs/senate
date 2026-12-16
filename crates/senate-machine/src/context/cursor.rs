//! Agentamer cursor internals contain private native identifiers and equality
//! digests. Authenticate and encrypt the entire projection (including the
//! optional per-session fingerprint key) before it reaches SQLite or its WAL.
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Result, ensure};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use serde::{Serialize, de::DeserializeOwned};

pub(super) fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("context entropy unavailable"))?;
    Ok(bytes)
}

pub(super) struct Vault(LessSafeKey);

impl Vault {
    // Index::open already verified the directory is owner-only. Publish the
    // complete key once, even if simultaneous readers initialize the index.
    pub fn open(home: &Path) -> Result<Self> {
        let dir = home.join("history");
        let path = dir.join("context.key");
        if !path.try_exists()? {
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            tmp.write_all(&random::<32>()?)?;
            tmp.as_file().sync_all()?;
            if let Err(e) = tmp.persist_noclobber(&path)
                && e.error.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(e.error.into());
            }
        }
        let mut file = crate::fsmode::no_follow(OpenOptions::new().read(true)).open(&path)?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() == 32 && crate::fsmode::private(&path, &meta),
            "invalid context storage key"
        );
        let mut bytes = [0; 32];
        file.read_exact(&mut bytes)?;
        Ok(Self(LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, &bytes)
                .map_err(|_| anyhow::anyhow!("invalid storage key"))?,
        )))
    }

    pub fn seal(&self, id: &str, value: &impl Serialize) -> Result<Vec<u8>> {
        let nonce = random::<12>()?;
        let mut blob = serde_json::to_vec(value)?;
        self.0
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(id.as_bytes()),
                &mut blob,
            )
            .map_err(|_| anyhow::anyhow!("context encryption failed"))?;
        blob.extend_from_slice(&nonce);
        Ok(blob)
    }

    pub fn decode<T: DeserializeOwned>(&self, id: &str, mut blob: Vec<u8>) -> Option<T> {
        let (data, nonce) = blob.split_last_chunk_mut::<12>()?;
        let plain = self
            .0
            .open_in_place(
                Nonce::assume_unique_for_key(*nonce),
                Aad::from(id.as_bytes()),
                data,
            )
            .ok()?;
        serde_json::from_slice(plain).ok()
    }
}
