use std::fmt::{Debug, Display};

use anyhow::Context as _;
use rand::{rngs::OsRng, RngCore as _};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

const GENERATED_PASSPHRASE_LEN: usize = 64;

#[derive(Zeroize, ZeroizeOnDrop, Clone)]
pub struct Passphrase(Vec<u8>);

impl Passphrase {
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }

    pub fn try_random() -> anyhow::Result<Self> {
        let mut passphrase = Zeroizing::new([0u8; GENERATED_PASSPHRASE_LEN / 2]);
        OsRng
            .try_fill_bytes(&mut *passphrase)
            .context("Failed to generate random passphrase from OS entropy source")?;
        // According to https://man7.org/linux/man-pages/man8/cryptsetup.8.html, it is highly recommended to select passphrase characters only from 7-bit ASCII.
        let passphrase = hex::encode(passphrase.as_slice());

        Ok(Passphrase::from(passphrase.into_bytes()))
    }

    pub fn random() -> Self {
        Self::try_random().expect("Failed to generate random passphrase from OS entropy source")
    }
}

impl From<Vec<u8>> for Passphrase {
    fn from(value: Vec<u8>) -> Self {
        Self(value)
    }
}

/// Data integrity verification type for LUKS2 encrypted volumes.
///
/// Corresponds to the `--integrity` option in cryptsetup. When enabled,
/// integrity verification is performed on every I/O to prevent silent
/// data corruption.
#[derive(Debug, Clone, Copy)]
pub enum IntegrityType {
    /// Do not enable integrity verification.
    None,
    /// Enable integrity verification with journaling (default).
    ///
    /// Provides stronger data consistency guarantees and allows recovery
    /// via the journal after a crash. Suitable for persistent storage.
    /// But it will write data twice, one for journal and one for actual
    /// data area.
    Journal,
    /// Enable integrity verification without journaling.
    ///
    /// Lower write overhead compared to `Journal`, but does not support
    /// crash recovery. Suitable for performance-sensitive scenarios where
    /// some consistency risk is acceptable.
    NoJournal,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
#[serde(deny_unknown_fields)]
pub enum MakeFsType {
    Swap,
    Ext4,
    Xfs,
    Vfat,
}

impl Display for MakeFsType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(serde_variant::to_variant_name(self).unwrap_or("<unknown>"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_random_passphrase_format_and_uniqueness() {
        let first = Passphrase::try_random().expect("try_random should succeed");
        let second = Passphrase::random();

        assert_eq!(first.as_bytes().len(), GENERATED_PASSPHRASE_LEN);
        assert_eq!(second.as_bytes().len(), GENERATED_PASSPHRASE_LEN);
        assert!(first
            .as_bytes()
            .iter()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_ne!(first.as_bytes(), second.as_bytes());
    }
}
