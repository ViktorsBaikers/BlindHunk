use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvHash {
    pub name: String,
    pub hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvFingerprint {
    pub entries: Vec<EnvHash>,
    /// BLAKE3 hex over the canonical JSON of `entries`.
    pub digest: String,
}

/// Names plus BLAKE3 keyed hashes of `name\0value` under the per-store key; values are never kept.
pub fn env_fingerprint(key: &[u8; 32], env: &[(String, String)]) -> EnvFingerprint {
    let mut entries: Vec<EnvHash> = env
        .iter()
        .map(|(name, value)| {
            let mut h = blake3::Hasher::new_keyed(key);
            h.update(name.as_bytes())
                .update(&[0])
                .update(value.as_bytes());
            EnvHash {
                name: name.clone(),
                hash: h.finalize().to_hex().to_string(),
            }
        })
        .collect();
    entries.sort_by(|a, b| (&a.name, &a.hash).cmp(&(&b.name, &b.hash)));
    let json = serde_json::to_vec(&entries).expect("entries serialize");
    EnvFingerprint {
        digest: blake3::hash(&json).to_hex().to_string(),
        entries,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Vec<(String, String)> {
        vec![("API_TOKEN".into(), "value".into())]
    }

    #[test]
    fn hash_is_keyed_blake3_of_name_nul_value() {
        let fp = env_fingerprint(&[7; 32], &env());
        // Computed independently with `blake3::keyed_hash(&[7; 32], b"API_TOKEN\0value")`.
        assert_eq!(
            fp.entries[0].hash,
            "1876b81d894255761b768a96051055f064eeffdcbb186116f12b30ea70139468"
        );
        assert_eq!(
            fp.entries[0].hash,
            blake3::keyed_hash(&[7; 32], b"API_TOKEN\0value")
                .to_hex()
                .as_str()
        );
        let other = env_fingerprint(&[8; 32], &env());
        assert_ne!(fp.entries[0].hash, other.entries[0].hash);
        assert_ne!(fp.digest, other.digest);
        assert_ne!(
            fp.entries[0].hash,
            blake3::hash(b"API_TOKEN\0value").to_hex().as_str()
        );
    }
}
