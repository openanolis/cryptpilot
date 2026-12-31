// LUKS2 PBKDF selection and single-pass activation integration tests

use std::path::Path;

use anyhow::{bail, Context as _, Result};
use async_trait::async_trait;
use cryptpilot::{
    config::encrypt::{EncryptConfig, KeyProviderConfig},
    fs::{
        block::dummy::DummyDevice,
        luks2::{
            close, format, format_otp, is_active, open_with_check_passphrase, VolumeInitState,
        },
    },
    provider::otp::OtpConfig,
    types::{IntegrityType, Passphrase},
};
use cryptpilot_crypt::{
    async_defer,
    cli::OpenOptions,
    cmd::{open::OpenCommand, Command as _},
    config::{
        source::{set_volume_config_source, VolumeConfigSource},
        volume::{ExtraConfig, VolumeConfig},
    },
};
use libcryptsetup_rs::{
    consts::vals::{CryptKdf, LuksType},
    CryptSettingsHandle,
};
use rstest::rstest;
use serde_json::Value;
use tokio::io::AsyncReadExt as _;

const LUKS2_BINARY_HEADER_LEN: usize = 4096;
const LUKS2_MAX_HEADER_LEN: usize = 4 * 1024 * 1024;

/// Read and parse the primary LUKS2 JSON metadata area directly from the device
/// header without invoking the external `cryptsetup` CLI (which is not required
/// in minimal runtime/CI images that only ship `libcryptsetup`).
async fn read_luks2_metadata_json(dev: &Path) -> Result<Value> {
    let mut file = tokio::fs::File::open(dev)
        .await
        .with_context(|| format!("failed to open LUKS2 device {dev:?}"))?;

    let mut bin_hdr = [0u8; LUKS2_BINARY_HEADER_LEN];
    file.read_exact(&mut bin_hdr)
        .await
        .context("failed to read LUKS2 binary header")?;

    if &bin_hdr[0..6] != b"LUKS\xba\xbe" {
        bail!("invalid LUKS2 magic: {:?}", &bin_hdr[0..6]);
    }
    let version = u16::from_be_bytes([bin_hdr[6], bin_hdr[7]]);
    if version != 2 {
        bail!("unexpected LUKS version: {version}");
    }
    let hdr_size = u64::from_be_bytes(bin_hdr[8..16].try_into()?) as usize;
    if hdr_size <= LUKS2_BINARY_HEADER_LEN || hdr_size > LUKS2_MAX_HEADER_LEN {
        bail!("unexpected LUKS2 header size: {hdr_size}");
    }

    let mut json_buf = vec![0u8; hdr_size - LUKS2_BINARY_HEADER_LEN];
    file.read_exact(&mut json_buf)
        .await
        .context("failed to read LUKS2 JSON metadata area")?;
    let json_end = json_buf
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(json_buf.len());
    let json_str = std::str::from_utf8(&json_buf[..json_end])
        .context("LUKS2 JSON metadata is not valid UTF-8")?;
    serde_json::from_str(json_str).context("failed to parse LUKS2 JSON metadata")
}

fn assert_pbkdf2_sha256_1000(obj: &Value, label: &str) {
    assert_eq!(
        obj.get("type").and_then(Value::as_str),
        Some("pbkdf2"),
        "{label} expected pbkdf2, got: {obj}"
    );
    assert_eq!(
        obj.get("hash").and_then(Value::as_str),
        Some("sha256"),
        "{label} expected sha256, got: {obj}"
    );
    assert_eq!(
        obj.get("iterations").and_then(Value::as_u64),
        Some(1000),
        "{label} expected 1000 iterations, got: {obj}"
    );
}

struct InMemoryVolumeConfigSource {
    volumes: Vec<VolumeConfig>,
}

#[async_trait]
impl VolumeConfigSource for InMemoryVolumeConfigSource {
    fn source_debug_string(&self) -> String {
        "in-memory test volume config".to_owned()
    }

    async fn get_volume_configs(&self) -> Result<Vec<VolumeConfig>> {
        Ok(self.volumes.clone())
    }
}

#[rstest]
#[case::none(IntegrityType::None)]
#[case::no_journal(IntegrityType::NoJournal)]
#[case::journal(IntegrityType::Journal)]
#[serial_test::serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_format_otp_uses_pbkdf2_1000_and_activates(
    #[case] integrity: IntegrityType,
) -> Result<()> {
    let dummy = DummyDevice::setup_on_tmpfs(100 * 1024 * 1024).await?;
    let dev_path = dummy.path()?;

    let passphrase = format_otp(&dev_path, integrity).await?;
    assert_eq!(passphrase.as_bytes().len(), 64);

    assert_eq!(
        cryptpilot::fs::luks2::get_init_state(&dev_path).await?,
        VolumeInitState::Initializing
    );

    let meta = read_luks2_metadata_json(&dev_path).await?;
    let keyslot_kdf = meta
        .pointer("/keyslots/0/kdf")
        .unwrap_or_else(|| panic!("missing /keyslots/0/kdf in:\n{meta}"));
    assert_pbkdf2_sha256_1000(keyslot_kdf, "keyslot 0 kdf");

    let digest = meta
        .pointer("/digests/0")
        .unwrap_or_else(|| panic!("missing /digests/0 in:\n{meta}"));
    assert_pbkdf2_sha256_1000(digest, "digest 0");

    let volume = format!(".cryptpilot-test-otp-{}", rand::random::<u64>());
    let volume_for_cleanup = volume.clone();
    async_defer! {
        async {
            if is_active(&volume_for_cleanup) {
                let _ = close(&volume_for_cleanup).await;
            }
        }
    }

    open_with_check_passphrase(&volume, &dev_path, &passphrase, integrity).await?;
    assert!(is_active(&volume));
    close(&volume).await?;
    assert!(!is_active(&volume));

    Ok(())
}

#[serial_test::serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_format_supplied_and_random_passphrase_retain_default_pbkdf() -> Result<()> {
    let default_pbkdf = CryptSettingsHandle::get_pbkdf_default(&LuksType::Luks2)?;
    let expected_kdf_type = match default_pbkdf.type_ {
        CryptKdf::Pbkdf2 => "pbkdf2",
        CryptKdf::Argon2I => "argon2i",
        CryptKdf::Argon2Id => "argon2id",
    };

    // Even a 64-character hex passphrase supplied to format() must retain the
    // default PBKDF policy.
    let dummy_hex = DummyDevice::setup_on_tmpfs(100 * 1024 * 1024).await?;
    let hex_passphrase = Passphrase::from(
        b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_vec(),
    );
    format(&dummy_hex.path()?, &hex_passphrase, IntegrityType::None).await?;
    let meta = read_luks2_metadata_json(&dummy_hex.path()?).await?;
    let keyslot_kdf = meta
        .pointer("/keyslots/0/kdf")
        .unwrap_or_else(|| panic!("missing /keyslots/0/kdf in:\n{meta}"));
    assert_eq!(
        keyslot_kdf.get("type").and_then(Value::as_str),
        Some(expected_kdf_type),
        "format() with supplied 64-char hex passphrase must keep runtime default PBKDF {expected_kdf_type}, got {keyslot_kdf}"
    );
    assert!(
        !(keyslot_kdf.get("type").and_then(Value::as_str) == Some("pbkdf2")
            && keyslot_kdf.get("iterations").and_then(Value::as_u64) == Some(1000)),
        "format() with supplied 64-char hex passphrase must keep default PBKDF, got {keyslot_kdf}"
    );

    // Ordinary format() must also retain default PBKDF even if caller passes Passphrase::random().
    let dummy_rand = DummyDevice::setup_on_tmpfs(100 * 1024 * 1024).await?;
    let random_passphrase = Passphrase::random();
    format(&dummy_rand.path()?, &random_passphrase, IntegrityType::None).await?;
    let meta = read_luks2_metadata_json(&dummy_rand.path()?).await?;
    let keyslot_kdf = meta
        .pointer("/keyslots/0/kdf")
        .unwrap_or_else(|| panic!("missing /keyslots/0/kdf in:\n{meta}"));
    assert_eq!(
        keyslot_kdf.get("type").and_then(Value::as_str),
        Some(expected_kdf_type),
        "ordinary format() must keep runtime default PBKDF {expected_kdf_type}, got {keyslot_kdf}"
    );
    assert!(
        !(keyslot_kdf.get("type").and_then(Value::as_str) == Some("pbkdf2")
            && keyslot_kdf.get("iterations").and_then(Value::as_u64) == Some(1000)),
        "ordinary format() must keep default PBKDF, got {keyslot_kdf}"
    );

    Ok(())
}

#[serial_test::serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_open_with_check_passphrase_error_diagnostics() -> Result<()> {
    // 1. Non-LUKS2 raw device: must fail with mapping error and NOT a misleading
    // passphrase diagnostic.
    let raw_dummy = DummyDevice::setup_on_tmpfs(32 * 1024 * 1024).await?;
    let raw_volume = format!(".cryptpilot-test-raw-{}", rand::random::<u64>());
    let err = open_with_check_passphrase(
        &raw_volume,
        &raw_dummy.path()?,
        &Passphrase::from(b"any".to_vec()),
        IntegrityType::None,
    )
    .await
    .unwrap_err();
    let err_msg = format!("{err:#}");
    assert!(
        err_msg.contains("Failed to setup mapping"),
        "expected mapping error for non-LUKS2 device, got: {err_msg}"
    );
    assert!(
        !err_msg.contains("Passphrase verification failed"),
        "unexpected passphrase hint for non-LUKS2 device: {err_msg}"
    );
    assert!(!is_active(&raw_volume));

    // 2. Valid LUKS2 volume (formatted fast with format_otp):
    let dummy = DummyDevice::setup_on_tmpfs(100 * 1024 * 1024).await?;
    let dev_path = dummy.path()?;
    let passphrase = format_otp(&dev_path, IntegrityType::None).await?;

    let volume = format!(".cryptpilot-test-diag-{}", rand::random::<u64>());
    let volume_for_cleanup = volume.clone();
    async_defer! {
        async {
            if is_active(&volume_for_cleanup) {
                let _ = close(&volume_for_cleanup).await;
            }
        }
    }

    // 2a. Wrong passphrase must report passphrase verification failure and leave no mapping.
    let wrong = Passphrase::from(b"wrong-passphrase".to_vec());
    let err = open_with_check_passphrase(&volume, &dev_path, &wrong, IntegrityType::None)
        .await
        .unwrap_err();
    let err_msg = format!("{err:#}");
    assert!(
        err_msg.contains("Passphrase verification failed"),
        "expected passphrase verification failure, got: {err_msg}"
    );
    assert!(!is_active(&volume));

    // 2b. Correct passphrase activates the mapping cleanly.
    open_with_check_passphrase(&volume, &dev_path, &passphrase, IntegrityType::None).await?;
    assert!(is_active(&volume));

    // 2c. Re-opening an already active mapping name (EEXIST) must report mapping failure,
    // not passphrase failure.
    let err = open_with_check_passphrase(&volume, &dev_path, &passphrase, IntegrityType::None)
        .await
        .unwrap_err();
    let err_msg = format!("{err:#}");
    assert!(
        err_msg.contains("Failed to setup mapping"),
        "expected mapping error for existing volume, got: {err_msg}"
    );
    assert!(
        !err_msg.contains("Passphrase verification failed"),
        "unexpected passphrase hint for existing volume: {err_msg}"
    );

    close(&volume).await?;
    assert!(!is_active(&volume));

    Ok(())
}

#[rstest]
#[case::no_integrity(false)]
#[case::with_integrity(true)]
#[serial_test::serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_open_command_otp_uses_fast_pbkdf2(#[case] integrity: bool) -> Result<()> {
    let dummy = DummyDevice::setup_on_tmpfs(100 * 1024 * 1024).await?;
    let dev_path = dummy.path()?;
    let volume = format!(".cryptpilot-test-cmd-otp-{}", rand::random::<u64>());

    let volume_config = VolumeConfig {
        volume: volume.clone(),
        dev: dev_path.clone(),
        extra_config: ExtraConfig {
            auto_open: Some(false),
            makefs: None,
            integrity: Some(integrity),
        },
        encrypt: EncryptConfig {
            key_provider: KeyProviderConfig::Otp(OtpConfig {}),
        },
    };

    set_volume_config_source(InMemoryVolumeConfigSource {
        volumes: vec![volume_config],
    })
    .await;

    let volume_for_cleanup = volume.clone();
    async_defer! {
        async {
            if is_active(&volume_for_cleanup) {
                let _ = close(&volume_for_cleanup).await;
            }
        }
    }

    OpenCommand {
        open_options: OpenOptions {
            volume: vec![volume.clone()],
            check_fs: false,
        },
    }
    .run()
    .await?;

    assert!(is_active(&volume));

    let meta = read_luks2_metadata_json(&dev_path).await?;
    let keyslot_kdf = meta
        .pointer("/keyslots/0/kdf")
        .unwrap_or_else(|| panic!("missing /keyslots/0/kdf in:\n{meta}"));
    assert_pbkdf2_sha256_1000(keyslot_kdf, "keyslot 0 kdf");
    let digest = meta
        .pointer("/digests/0")
        .unwrap_or_else(|| panic!("missing /digests/0 in:\n{meta}"));
    assert_pbkdf2_sha256_1000(digest, "digest 0");

    close(&volume).await?;
    assert!(!is_active(&volume));

    Ok(())
}
