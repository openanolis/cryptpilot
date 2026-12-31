use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use libcryptsetup_rs::{
    consts::{
        flags::{CryptActivate, CryptDeactivate, CryptPbkdf, CryptVolumeKey},
        vals::{CryptDebugLevel, CryptKdf, EncryptionFormat},
    },
    CryptInit, CryptParamsLuks2, CryptParamsLuks2Ref, CryptPbkdfType, LibcryptErr,
};
use rand::{distributions::Alphanumeric, Rng as _};
use tokio::fs::OpenOptions;
use tokio::io::AsyncReadExt;

use crate::types::{IntegrityType, Passphrase};

use super::get_verbose;

const LUKS2_VOLUME_KEY_SIZE_BIT_WITH_INTEGRITY: usize = 768;
const LUKS2_VOLUME_KEY_SIZE_BIT_WITHOUT_INTEGRITY: usize = 512;
const LUKS2_SECTOR_SIZE: u32 = 4096;
const LUKS2_SUBSYSTEM_NAME: &str = "cryptpilot";
const LUKS2_SUBSYSTEM_INITIALIZING: &str = "cryptpilot-initializing";
const LUKS2_OTP_PBKDF_HASH: &str = "sha256";
const LUKS2_OTP_PBKDF_ITERATIONS: u32 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PbkdfPolicy {
    /// Use libcryptsetup's compiled-in default PBKDF and auto-benchmarking.
    Default,
    /// Use PBKDF2-HMAC-SHA256 with the minimum iteration count (1000) and no
    /// benchmark. Only for freshly generated 256-bit OTP secrets created inside
    /// [`format_otp`].
    OtpFast,
}

fn otp_pbkdf_type() -> CryptPbkdfType {
    CryptPbkdfType {
        type_: CryptKdf::Pbkdf2,
        hash: LUKS2_OTP_PBKDF_HASH.to_owned(),
        time_ms: 0,
        iterations: LUKS2_OTP_PBKDF_ITERATIONS,
        max_memory_kb: 0,
        parallel_threads: 0,
        flags: CryptPbkdf::NO_BENCHMARK,
    }
}

/// Represents the initialization state of a LUKS2 volume managed by cryptpilot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeInitState {
    /// No LUKS2 header, or LUKS2 header exists but has no cryptpilot subsystem marker.
    /// Safe to format.
    None,
    /// LUKS2 header exists with subsystem="cryptpilot-initializing".
    /// A previous init was interrupted mid-way. Safe to re-init.
    Initializing,
    /// LUKS2 header exists with subsystem="cryptpilot".
    /// Volume is fully initialized and ready to open.
    Ready,
}

async fn get_luks2_subsystem(dev: &Path) -> Result<Option<String>> {
    /// LUKS2 header structure according to the specification
    /// Reference: https://gitlab.com/cryptsetup/cryptsetup/-/blob/24d10f412e2ca1b0a8ed5addb1381507662a9862/lib/luks2/luks2.h
    #[repr(C, packed)]
    #[derive(Debug, Clone)]
    struct Luks2HdrDisk {
        magic: [u8; 6],
        version: u16, // big endian
        hdr_size: u64,
        seqid: u64,
        label: [u8; 48],
        checksum_alg: [u8; 32],
        salt: [u8; 64],
        uuid: [u8; 40],
        subsystem: [u8; 48],
        hdr_offset: u64,
        padding: [u8; 184],
        csum: [u8; 64],
        padding4096: [u8; 7 * 512],
    }

    let mut file = tokio::fs::File::open(dev).await?;

    let mut header_buf = vec![0u8; std::mem::size_of::<Luks2HdrDisk>()];
    file.read_exact(&mut header_buf).await?;
    if header_buf.len() < std::mem::size_of::<Luks2HdrDisk>() {
        return Err(anyhow::anyhow!(
            "Header buffer size is too small: {} bytes, expected at least {} bytes",
            header_buf.len(),
            std::mem::size_of::<Luks2HdrDisk>()
        ));
    }

    let header: &Luks2HdrDisk = unsafe { &*(header_buf.as_ptr() as *const Luks2HdrDisk) };

    let magic_bytes = &header.magic;
    if !(magic_bytes == b"LUKS\xba\xbe" || magic_bytes == b"SKUL\xba\xbe")
        || u16::from_be(header.version) != 2
    {
        return Err(anyhow::anyhow!(
            "Invalid LUKS2 header: magic='{:?}', version={}",
            magic_bytes,
            u16::from_be(header.version)
        ));
    }

    let subsystem_str = match header.subsystem.iter().position(|&x| x == 0) {
        Some(pos) => String::from_utf8_lossy(&header.subsystem[..pos]).to_string(),
        None => String::from_utf8_lossy(&header.subsystem).to_string(),
    };

    if !subsystem_str.is_empty() && subsystem_str != "-" {
        tracing::debug!("Found LUKS2 subsystem in binary header: {}", subsystem_str);
        Ok(Some(subsystem_str))
    } else {
        Ok(None)
    }
}

/// Format a LUKS2 volume with a caller-supplied passphrase using libcryptsetup's
/// default PBKDF policy.
pub async fn format(dev: &Path, passphrase: &Passphrase, integrity: IntegrityType) -> Result<()> {
    format_with_pbkdf(dev, passphrase, integrity, PbkdfPolicy::Default).await
}

/// Format a LUKS2 volume with a freshly generated 256-bit random OTP passphrase
/// using PBKDF2-HMAC-SHA256 (`1000` iterations, no benchmark) and return the
/// generated passphrase for immediate activation.
///
/// Because the secret is generated internally from OS randomness rather than
/// supplied by a caller, skipping password-stretching calibration avoids
/// multi-second latency and transient Argon2 memory spikes without weakening
/// cryptographic strength.
pub async fn format_otp(dev: &Path, integrity: IntegrityType) -> Result<Passphrase> {
    let passphrase = Passphrase::try_random()?;
    format_with_pbkdf(dev, &passphrase, integrity, PbkdfPolicy::OtpFast).await?;
    Ok(passphrase)
}

async fn format_with_pbkdf(
    dev: &Path,
    passphrase: &Passphrase,
    integrity: IntegrityType,
    pbkdf_policy: PbkdfPolicy,
) -> Result<()> {
    let passphrase = passphrase.to_owned();
    let verbose = get_verbose().await;

    let device_path = PathBuf::from(&dev);

    tokio::task::spawn_blocking(move || {
        if verbose {
            libcryptsetup_rs::set_debug_level(CryptDebugLevel::All);
        } else {
            libcryptsetup_rs::set_debug_level(CryptDebugLevel::None);
        }

        let pbkdf = match pbkdf_policy {
            PbkdfPolicy::Default => None,
            PbkdfPolicy::OtpFast => Some(otp_pbkdf_type()),
        };

        let mut params = CryptParamsLuks2 {
            integrity: None,
            pbkdf,
            integrity_params: None,
            data_alignment: 0,
            data_device: None,
            sector_size: LUKS2_SECTOR_SIZE,
            label: None,
            subsystem: Some(LUKS2_SUBSYSTEM_INITIALIZING.to_owned()),
        };

        let volume_key = match integrity {
            IntegrityType::None => {
                libcryptsetup_rs::Either::Right(LUKS2_VOLUME_KEY_SIZE_BIT_WITHOUT_INTEGRITY / 8)
            }
            IntegrityType::Journal | IntegrityType::NoJournal => {
                params.integrity = Some("hmac(sha256)".to_owned());
                libcryptsetup_rs::Either::Right(LUKS2_VOLUME_KEY_SIZE_BIT_WITH_INTEGRITY / 8)
            }
        };

        let mut params_ref = (&params).try_into()?;

        let mut device = CryptInit::init(&device_path)?;

        device.context_handle().format::<CryptParamsLuks2Ref>(
            EncryptionFormat::Luks2,
            ("aes", "xts-plain64"),
            None,
            volume_key,
            Some(&mut params_ref),
        )?;
        device.keyslot_handle().add_by_key(
            None,
            Some(volume_key),
            passphrase.as_bytes(),
            CryptVolumeKey::empty(),
        )?;

        Ok::<_, anyhow::Error>(())
    })
    .await?
    .with_context(|| format!("Failed to format {dev:?} as LUKS2 volume"))?;

    Ok(())
}

pub async fn mark_volume_as_initialized(dev: &Path) -> Result<()> {
    let verbose = get_verbose().await;
    let dev_path = dev.to_path_buf();
    let dev_path_for_error = dev_path.clone();

    tokio::task::spawn_blocking(move || {
        if verbose {
            libcryptsetup_rs::set_debug_level(CryptDebugLevel::All);
        } else {
            libcryptsetup_rs::set_debug_level(CryptDebugLevel::None);
        }

        let mut device = CryptInit::init(&dev_path)?;

        // Load the device
        device
            .context_handle()
            .load::<()>(Some(EncryptionFormat::Luks2), None)?;

        // Mark the volume as initialized by setting the subsystem to "cryptpilot"
        device
            .context_handle()
            .set_label(None, Some(LUKS2_SUBSYSTEM_NAME))?;

        Ok::<_, anyhow::Error>(())
    })
    .await?
    .with_context(|| {
        format!(
            "Failed to mark volume as initialized for {:?}",
            dev_path_for_error
        )
    })?;

    Ok(())
}

pub async fn check_passphrase(dev: &Path, passphrase: &Passphrase) -> Result<(), anyhow::Error> {
    let passphrase = passphrase.to_owned();
    let verbose = get_verbose().await;

    let device_path = PathBuf::from(&dev);

    tokio::task::spawn_blocking(move || {
        if verbose {
            libcryptsetup_rs::set_debug_level(CryptDebugLevel::All);
        } else {
            libcryptsetup_rs::set_debug_level(CryptDebugLevel::None);
        }

        let mut device = CryptInit::init(&device_path)?;

        device
            .context_handle()
            .load::<()>(Some(EncryptionFormat::Luks2), None)?;
        device.activate_handle().activate_by_passphrase(
            None,
            None,
            passphrase.as_bytes(),
            CryptActivate::empty(),
        )?;

        Ok::<_, anyhow::Error>(())
    })
    .await?
    .with_context(|| format!("Failed to check passphrase for device {dev:?}"))?;

    Ok(())
}

fn is_eperm(err: &LibcryptErr) -> bool {
    matches!(err, LibcryptErr::IOError(io_err) if io_err.raw_os_error() == Some(libc::EPERM))
}

pub async fn open_with_check_passphrase(
    volume: &str,
    dev: &Path,
    passphrase: &Passphrase,
    integrity: IntegrityType,
) -> Result<(), anyhow::Error> {
    crate::fs::kernel_module::ensure_module_loaded("dm_crypt", &[]).await;

    if !matches!(integrity, IntegrityType::None) {
        crate::fs::kernel_module::ensure_module_loaded("dm-integrity", &[]).await;
    }

    let passphrase = passphrase.to_owned();
    let verbose = get_verbose().await;
    let device_path = PathBuf::from(&dev);
    let volume_name = volume.to_owned();

    tokio::task::spawn_blocking(move || {
        if verbose {
            libcryptsetup_rs::set_debug_level(CryptDebugLevel::All);
        } else {
            libcryptsetup_rs::set_debug_level(CryptDebugLevel::None);
        }

        let mut device = CryptInit::init(&device_path)
            .with_context(|| format!("Failed to setup mapping for volume {volume_name}"))?;

        device
            .context_handle()
            .load::<()>(Some(EncryptionFormat::Luks2), None)
            .with_context(|| format!("Failed to setup mapping for volume {volume_name}"))?;

        let activate_flags = match integrity {
            IntegrityType::None | IntegrityType::Journal => CryptActivate::empty(),
            IntegrityType::NoJournal => CryptActivate::empty() | CryptActivate::NO_JOURNAL,
        };

        let Err(err) = device.activate_handle().activate_by_passphrase(
            Some(&volume_name),
            None,
            passphrase.as_bytes(),
            activate_flags,
        ) else {
            return Ok(());
        };

        // Only run a diagnostic nameless passphrase check on EPERM so the happy
        // path performs a single activation call while preserving a clear
        // passphrase diagnostic when unlock fails due to wrong credentials.
        // Note: on older libcryptsetup versions (< 2.7.3), multi-keyslot volumes
        // where an unusable trailing keyslot follows a failed attempt can
        // surface ENOENT instead of EPERM; leaving ENOENT on the mapping error
        // path avoids falsely blaming the passphrase when no usable keyslot
        // exists.
        if is_eperm(&err) {
            match device.activate_handle().activate_by_passphrase(
                None,
                None,
                passphrase.as_bytes(),
                CryptActivate::empty(),
            ) {
                Err(check_err) if is_eperm(&check_err) => {
                    return Err(anyhow::Error::new(check_err).context(format!(
                        "Passphrase verification failed for volume {volume_name}: the passphrase is likely incorrect. Please check your passphrase configuration."
                    )));
                }
                Err(check_err) => {
                    return Err(anyhow::Error::new(err).context(format!(
                        "Failed to setup mapping for volume {volume_name} (passphrase diagnostic also failed: {check_err})"
                    )));
                }
                Ok(_) => {
                    return Err(anyhow::Error::new(err).context(format!(
                        "Failed to setup mapping for volume {volume_name} (passphrase was verified)"
                    )));
                }
            }
        }

        Err(anyhow::Error::new(err)
            .context(format!("Failed to setup mapping for volume {volume_name}")))
    })
    .await??;

    Ok(())
}

pub async fn is_initialized(dev: &Path) -> Result<bool> {
    is_a_cryptpilot_initialized_luks2_volume(dev).await
}

/// Returns the initialization state of a LUKS2 volume.
///
/// - `None`: no valid LUKS2 header, or header exists but has no cryptpilot marker
/// - `Initializing`: subsystem is "cryptpilot-initializing" (partial init)
/// - `Ready`: subsystem is "cryptpilot" (fully initialized)
pub async fn get_init_state(dev: &Path) -> Result<VolumeInitState> {
    // Try to read the subsystem from the raw header.
    // If the device is not a valid LUKS2 volume or the header can't be read,
    // return None.
    let subsystem = match get_luks2_subsystem(dev).await {
        Ok(Some(s)) => s,
        Ok(None) => return Ok(VolumeInitState::None),
        Err(_) => return Ok(VolumeInitState::None),
    };

    if subsystem == LUKS2_SUBSYSTEM_NAME {
        Ok(VolumeInitState::Ready)
    } else if subsystem == LUKS2_SUBSYSTEM_INITIALIZING {
        Ok(VolumeInitState::Initializing)
    } else {
        Ok(VolumeInitState::None)
    }
}

async fn is_a_cryptpilot_initialized_luks2_volume(dev: &Path) -> Result<bool> {
    let state = get_init_state(dev).await?;
    Ok(state == VolumeInitState::Ready)
}

pub fn is_active(volume: &str) -> bool {
    PathBuf::from(format!("/dev/mapper/{}", volume)).exists()
}

pub async fn is_dev_in_use(dev: &Path) -> Result<bool> {
    let mut options = OpenOptions::new();
    options.read(true);
    options.custom_flags(libc::O_EXCL);
    match options.open(dev).await {
        Ok(_) => Ok(false),
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => Ok(true),
        Err(e) => Err(e.into()),
    }
}

pub async fn close(volume: &str) -> Result<()> {
    let verbose = get_verbose().await;
    let volume_name = volume.to_owned();

    tokio::task::spawn_blocking(move || {
        if verbose {
            libcryptsetup_rs::set_debug_level(CryptDebugLevel::All);
        } else {
            libcryptsetup_rs::set_debug_level(CryptDebugLevel::None);
        }

        let mut device = CryptInit::init_by_name_and_header(&volume_name, None)?;
        device
            .activate_handle()
            .deactivate(&volume_name, CryptDeactivate::empty())?;

        Ok::<_, anyhow::Error>(())
    })
    .await?
    .with_context(|| format!("Failed to close volume `{volume}`"))?;

    Ok(())
}

pub struct TempLuksVolume(String);

impl TempLuksVolume {
    pub async fn open(
        dev: &Path,
        passphrase: &Passphrase,
        integrity: IntegrityType,
    ) -> Result<Self> {
        let name = format!(
            ".cryptpilot-{}",
            rand::thread_rng()
                .sample_iter(&Alphanumeric)
                .take(20)
                .map(char::from)
                .collect::<String>()
        );
        tracing::info!("Setting up a temporary luks volume {name}",);
        crate::fs::luks2::open_with_check_passphrase(&name, dev, passphrase, integrity).await?;
        Ok(Self(name))
    }

    pub fn volume_path(&self) -> PathBuf {
        Path::new("/dev/mapper").join(&self.0)
    }
}

impl Drop for TempLuksVolume {
    fn drop(&mut self) {
        let name = self.0.clone();
        crate::async_defer!(async {
            tracing::info!("Closing the temporary luks volume {name}");
            let _ = crate::fs::luks2::close(&name).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_volume_init_state_variants() {
        // Verify enum derives and values are correct
        assert_eq!(VolumeInitState::None, VolumeInitState::None);
        assert_ne!(VolumeInitState::Ready, VolumeInitState::Initializing);
        assert_ne!(VolumeInitState::Ready, VolumeInitState::None);
    }

    #[test]
    fn test_subsystem_constants() {
        assert_eq!(LUKS2_SUBSYSTEM_NAME, "cryptpilot");
        assert_eq!(LUKS2_SUBSYSTEM_INITIALIZING, "cryptpilot-initializing");
        assert_ne!(LUKS2_SUBSYSTEM_NAME, LUKS2_SUBSYSTEM_INITIALIZING);
    }

    #[test]
    fn test_otp_pbkdf_type_parameters() {
        let pbkdf = otp_pbkdf_type();
        assert_eq!(pbkdf.type_, CryptKdf::Pbkdf2);
        assert_eq!(pbkdf.hash, "sha256");
        assert_eq!(pbkdf.time_ms, 0);
        assert_eq!(pbkdf.iterations, 1000);
        assert_eq!(pbkdf.max_memory_kb, 0);
        assert_eq!(pbkdf.parallel_threads, 0);
        assert_eq!(pbkdf.flags.bits(), CryptPbkdf::NO_BENCHMARK.bits());
    }

    #[test]
    fn test_is_eperm() {
        let eperm = LibcryptErr::IOError(std::io::Error::from_raw_os_error(libc::EPERM));
        let eexist = LibcryptErr::IOError(std::io::Error::from_raw_os_error(libc::EEXIST));
        let einval = LibcryptErr::IOError(std::io::Error::from_raw_os_error(libc::EINVAL));
        assert!(is_eperm(&eperm));
        assert!(!is_eperm(&eexist));
        assert!(!is_eperm(&einval));
        assert!(!is_eperm(&LibcryptErr::InvalidConversion));
    }
}
