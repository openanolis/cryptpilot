# CryptPilot System Disk Encryption Boot Architecture

This document describes the boot process and implementation principles of the CryptPilot system disk encryption solution, covering the complete chain from image preparation to system startup.

## 1. Overview

The CryptPilot system disk encryption solution provides boot-time integrity protection and runtime data encryption for Linux systems. It uses dm-verity technology to protect root filesystem integrity, LUKS2 for data encryption, and a difference layer mechanism (supporting overlayfs file-level overlay or dm-snapshot block-level snapshot) to build a writable runtime environment.

### 1.1 Technical Principles

The CryptPilot system disk encryption solution is implemented through Linux kernel dm-verity and LUKS2 technologies, providing both measurability and data encryption capabilities for confidential system disks.

- **Measurability**: Based on the dm-verity mechanism, the system builds a complete hash tree structure for the rootfs volume during boot, ensuring filesystem integrity through layer-by-layer verification. This mechanism combines with memory encryption technology to store the root hash value of the root filesystem in secure memory. During system startup, the kernel verifies whether the hash value of each data block in the rootfs volume matches the pre-stored root hash value. Any unauthorized modifications are detected in real-time and prevent system boot, thereby ensuring trusted measurement and tamper-proof protection for the root filesystem.

- **Data Encryption**: Through the LUKS2 standard, using AES-256 algorithm for full disk encryption. The encryption process adopts a hierarchical key system: the user-managed Master Key is used to encrypt data, while the Master Key itself is protected by another Key Encryption Key (KEK). The KEK is delivered through the remote attestation mechanism after the instance is verified. All data is automatically encrypted before being written to disk, and decrypted in the secure memory of the confidential instance when read, ensuring that encrypted data remains encrypted during cloud disk storage and meeting the requirements for autonomous control throughout the key lifecycle.

### 1.2 Volume Structure

In CryptPilot, data is encrypted in units of volumes. The confidential system disk contains two key volumes:

```txt
                                                            +-------------------------------------------+
                                                            |           Combined Root Filesystem        |
                                                            +----------------------+--------------------+
                                                            |                      |                    |
                                                            |   Root Filesystem    |   Difference Data  |
                                                            |   (Read-only Part)   |                    |
                                                            |                      |                    |
                                                            +----------------------+--------------------+
                                                            |                      |                    |
                                                            |  Read-only rootfs    |  Read-write data   |
                                                            |  (Measured, Optional |  (Encrypted,       |
                                                            |   Encryption)        |   Integrity)       |
                                                            |                      |                    |
                                                            +----------------------+--------------------+
+--------------+                                            | +--------+  +--------+                    |
|   Trustee    | <---- 1. Remote Attestation Carries ---->  | | Kernel |  | initrd |    System Disk     |
| Trust Mgmt   |          Root Filesystem Measurement       | +--------+  +----^---+                    |
+--------------+                                            +------------------+------------------------+
        |                                                                      |
        +----------------------------------------------------------------------+ 2. Obtain Volume Decryption Key
```

- **rootfs Volume**: The rootfs volume stores the read-only root filesystem.

    - Measurement: During boot, the content of this volume is measured, and a hash tree is built for the rootfs volume based on the kernel's dm-verity mechanism. Since the measurement value is stored in memory, data modification is prevented. To maintain compatibility with business applications in the system, a writable overlay layer is overlaid on the read-only root filesystem during the startup phase, allowing temporary write modifications to the root filesystem. These write modifications will not destroy the read-only layer nor affect the measurement of the read-only root filesystem.

    - Encryption: Encryption of this volume is optional, depending on your business requirements. If you need to encrypt the rootfs volume data, you can configure encryption options during the confidential system disk creation process.

- **delta Volume**: The delta volume is an encrypted volume composed of the remaining available space on the system disk, containing a read-write Ext4 filesystem.

    - Encryption: During system startup, this volume is decrypted, and after entering the system, it is mounted to the `/data` location. Any data written to the delta volume is encrypted before being written to disk. Users can write their data files here, and the data will not be lost after instance restart.

### 1.3 Core Components

The core components of the system disk encryption solution include:
- **cryptpilot-convert**: Prepares encrypted disk layout during the image conversion phase
- **cryptpilot-fde-guest**: Performs decryption and mounting operations during system boot

The entire process is divided into the image preparation phase and the system startup phase. The image preparation phase completes disk layout conversion in an offline environment, while the system startup phase completes device activation and filesystem mounting on each boot.

## 2. Image Preparation Phase

The image preparation phase is executed by `cryptpilot-convert` in an offline environment, responsible for converting ordinary disk images into layouts that support system disk encryption. The core tasks of this phase are to prepare data structures for dm-verity integrity protection and plan metadata required for startup.

The conversion process first shrinks the original rootfs partition to its minimum size to reduce the storage overhead of the hash tree. Then the dm-verity hash tree is calculated, outputting hash tree data and root_hash values. The hash tree data is stored in a separate logical volume, while root_hash is recorded in the `metadata.toml` file.

The converted disk uses LVM to manage storage layout, creating three logical volumes in a volume group named "cryptpilot": the rootfs logical volume stores the shrunk rootfs data, the rootfs_hash logical volume stores the dm-verity hash tree, and the delta logical volume serves as difference layer storage space. When using the overlayfs mechanism, the delta volume is mounted as a filesystem to store the writable layer; when using the dm-snapshot mechanism, the delta volume is used directly as a block device for COW (Copy-On-Write) storage.

The `metadata.toml` file contains metadata format version and dm-verity root_hash values. This file is embedded into the initrd image during the conversion process and can be accessed in the initrd environment during startup.

## 3. Boot Modes and Boot Configuration

The system disk encryption solution supports two boot modes, selected through the `--uki` parameter of `cryptpilot-convert`.

### 3.1 GRUB Mode (Default)

GRUB mode uses GRUB2 as the bootloader, suitable for scenarios requiring multi-kernel version management and boot menus.

**Partition Layout**:

| Partition | Mount Point | Purpose |
|-----------|-------------|---------|
| EFI System Partition | `/boot/efi` | Stores shim, GRUB bootloader |
| Boot Partition | `/boot` | Stores kernel, initrd, grub.cfg |
| LVM Physical Volume | - | Contains rootfs, rootfs_hash, delta logical volumes |

**Boot Flow**:

```mermaid
flowchart LR
    A[EFI Firmware] --> B[shim]
    B --> C[GRUB]
    C --> D{Boot Menu}
    D --> E[Load Kernel+initrd]
    E --> F[Kernel Startup]
    F --> G[Initrd Stage]
    G --> H[System Startup]
```

GRUB mode supports multi-kernel version management, allowing users to select different kernel versions through the menu during boot. `cryptpilot-fde-host` parses saved_entry in grubenv when calculating reference values, reading the corresponding kernel version for measurement. For an image that has never been booted (empty grubenv, no saved_entry), the entry configured as `set default=` in grub.cfg (the first top-level menuentry on generated configs) is used instead.

### 3.2 UKI Mode (`--uki`)

UKI mode uses Unified Kernel Image, packaging the kernel, initrd, and kernel command line into a single EFI executable file.

**Partition Layout**:

| Partition | Mount Point | Purpose |
|-----------|-------------|---------|
| EFI System Partition | `/boot/efi` | Stores UKI image (BOOTX64.EFI) |
| LVM Physical Volume | - | Contains rootfs, rootfs_hash, delta logical volumes |

UKI mode does not require an independent boot partition, resulting in a more concise partition layout.

**Boot Flow**:

```mermaid
flowchart LR
    A[EFI Firmware] --> B[UKI]
    B --> C[Self-extract and Start Kernel]
    C --> D[Kernel Startup]
    D --> E[Initrd Stage]
    E --> F[System Startup]
```

UKI generation uses dracut's `--uefi` parameter. The default kernel command line is `console=tty0 console=ttyS0,115200n8`, and custom parameters can be appended via `--uki-append-cmdline`. `cryptpilot-fde-host` parses segments in the UKI image directly when calculating reference values.

**EFI Stub Source (`--uki-stub-version`)**: dracut assembles the UKI by linking the kernel, initrd, and cmdline with the systemd UEFI stub (`linuxx64.efi.stub`). Different systemd-stub versions measure into PCR4/PCR8/PCR12 differently, so pinning the stub keeps the measurement reference values stable across builds.

- `--uki-stub-version distro` (default): installs `systemd-boot-unsigned` from the distro's own repo. The version floats with the distro, so PCR reference values are only stable as long as the distro package does not change.
- `--uki-stub-version <version>`: downloads a pinned, unsigned stub from the public [Arch Linux Archive](https://archive.archlinux.org/packages/s/systemd/). The value is a version prefix resolved to the highest matching package — `261` selects the latest `261.x`, `261.2-1` selects that exact package (fully pinned). The stub is downloaded, used to build the UKI, then removed, so the converted image is left unchanged. The resolved exact version and stub SHA-256 are logged, which lets you fix an exact value after verifying once.

**Section layout**: after dracut has assembled the UKI, the conversion script rebuilds it, placing `.osrel`/`.cmdline`/`.linux`/`.initrd` directly behind the stub's own sections at aligned absolute VMAs. dracut 059 and older hardcode VMAs that assume the stub's `ImageBase` is 0 (upstream dracut-ng computes them dynamically since 060). Stubs from systemd v254 and later have a large `ImageBase`, so those VMAs wrap around and push `.linux`/`.initrd` about 2.8 GiB up: `SizeOfImage` grows to ~2.93 GiB for ~0.12 GiB of data, which slows boot down and makes stricter firmware fail with `Load error` (see dracut#2431 and systemd#28419). Rebuilding avoids that without touching the rootfs, and makes the layout a function of the pinned stub alone instead of the dracut version inside the image. The final `SizeOfImage` and file size are logged, and the conversion aborts if a hole remains.

### 3.3 Mode Comparison

| Feature | GRUB Mode | UKI Mode |
|---------|-----------|----------|
| Partition Count | 3 (EFI, boot, LVM) | 2 (EFI, LVM) |
| Boot Files | Multiple (shim, GRUB, kernel, initrd) | Single UKI file |
| Multi-kernel Support | Yes | No |
| Boot Menu | Yes | No |
| Command Line Customization | Through grub.cfg | Through `--uki-append-cmdline` |

Both modes have identical processing flows after the Initrd stage, with differences mainly in partition layout and boot file generation during the image conversion phase.

## 4. Initrd Stage

The Initrd stage is the core execution phase of the system disk encryption solution, with device activation and filesystem mounting orchestrated by systemd services. This stage operates through two services working together: `cryptpilot-fde-before-sysroot` prepares block devices, and `cryptpilot-fde-after-sysroot` builds the writable runtime environment.

### 4.1 Pre-boot Preparation (cryptpilot-fde-before-sysroot)

This service executes before `initrd-root-device.target` and is the key stage for device preparation. The service first activates the LVM volume group, making all logical volumes visible. Then it reads root_hash from `metadata.toml`, which serves as the integrity verification basis for dm-verity device activation.

The construction of the rootfs device chain varies depending on encryption configuration. If rootfs encryption is configured, the service first obtains the passphrase through a key provider and opens the LUKS2 encrypted volume, then establishes dm-verity on the decrypted device. If encryption is not configured, dm-verity is established directly on the rootfs logical volume.

**Layering Order of dm-verity and dm-crypt**

- CryptPilot adopts a "decrypt-then-verify" order: dm-crypt sits on the lower layer (close to the disk, performing decryption) and dm-verity sits on the upper layer (close to the filesystem, verifying plaintext), with the hash tree built over plaintext. This choice is based on two considerations: first, the root_hash is independent of the encryption key, so rotating keys or re-encrypting does not require rebuilding the hash tree, which lowers operational cost; second, a single reference value can attest multiple instances that use different keys, simplifying reference-value management in multi-tenant remote attestation scenarios.

- By comparison, an alternative order places dm-verity below dm-crypt and builds the hash tree over ciphertext. This order follows the Encrypt-then-MAC cryptographic principle: it can verify disk integrity without unlocking the volume and avoids decrypting potentially tampered ciphertext, yielding a more rigorous security composition. The trade-off is that key rotation changes the entire on-disk ciphertext and forces a full rebuild of the hash tree, and the root_hash depends on the encryption key, requiring a separate reference value for each instance that uses an independent key, which is inconvenient for unified multi-tenant attestation. Weighing the practical requirements of the confidential computing scenario, CryptPilot chose the former.

#### 4.1.1 Delta Volume Initialization and Expansion

The service first checks whether the disk where the LVM physical volume resides has unallocated space, and if so, extends the partition table and expands the LVM physical volume. This mechanism enables the system to automatically adapt to disk expansion scenarios in cloud environments.

Delta volume initialization is also completed at this stage. The service checks whether the delta logical volume exists, creating it if it does not and occupying all remaining space in the volume group. If the delta volume already exists, it is expanded to the remaining space in the volume group.

Before resizing an ext4 filesystem, the service clears its read-only feature and runs `e2fsck -f -p` on the unmounted writable device. Only exit statuses 0 (clean) and 1 (errors corrected) permit resizing; other statuses stop boot. This forced check also runs when the filesystem is clean or its size has not changed, and can increase boot time for large filesystems.

**Delta Volume Decryption Flow**:

```text
delta_lv → dm-crypt → dm-integrity(optional) → decrypted delta volume block device
```

After the delta logical volume is created or expanded, the service prepares its LUKS2 encryption and opens the decrypted delta volume block device: with the `otp` key provider, it generates a fresh 256-bit random passphrase and formats the LUKS2 volume on every boot using PBKDF2-HMAC-SHA256 (`1000` iterations, no benchmark); with other key providers, it fetches the passphrase first, determines whether reinitialization is needed, and formats the LUKS2 volume with default PBKDF settings when recreating. The decrypted delta volume block device will be used to carry the difference layer data. The system supports two difference layer implementation mechanisms, selected through the `delta_backend` configuration, with dm-snapshot as the default.

#### 4.1.2 Overlayfs Delta Volume Preparation (When Using Overlayfs Mechanism)

When configured with `delta_backend = "overlayfs"`, the service creates an ext4 filesystem on the decrypted delta volume block device for storing overlay upperdir and workdir.

**Device Chain Structure**:

```text
rootfs_lv → [dm-crypt] → dm-verity ──┬─→ overlayfs ──→ /sysroot
                                     │
                               upper layer
                     (decrypted delta volume or tmpfs)
```

#### 4.1.3 dm-snapshot Device Chain Preparation (When Using dm-snapshot Mechanism)

When configured with `delta_backend = "dm-snapshot"` (default), the service uses the decrypted delta volume block device directly as COW storage. It then continues to build the dm-snapshot device chain, enabling dracut to mount a writable root filesystem directly.

**Device Chain Structure**:

```text
rootfs_lv → [dm-crypt] → dm-verity ──┬─→ dm-linear ──→ dm-snapshot ──→ /sysroot
                                     │                      ↑
                                  dm-zero                   │
                                     │                   COW device
                        (size equals COW device)    (decrypted delta volume or zram)
```

The build process is divided into the following steps:

1. **Prepare COW Device**: Prepare copy-on-write storage according to the `delta_location` configuration
   - `delta_location = "ram"`: Create zram memory block device with size equal to system memory
   - `delta_location = "disk"` or `"disk-persist"`: Use delta logical volume as COW device

2. **Create dm-zero Device**: Create a dm-zero device of the same size as the COW device to extend the origin device size

3. **Create dm-linear Device**: Linearly concatenate the dm-verity device and dm-zero device to obtain a virtual device larger than the original rootfs

4. **Create dm-snapshot Device**: Establish a snapshot on the dm-linear device, using the COW device to store change data

**Persistence Strategy**:

- `disk` mode: Reinitialize COW device on each boot, discarding all changes
- `disk-persist` mode: Retain COW device content across reboots when using a persistent key provider (temporary key providers such as `otp` still recreate the delta volume on each boot)

The dm-snapshot mechanism requires no special handling for container runtime directories; all write operations are completed directly at the block layer.

### 4.2 dracut Mounts Sysroot

After `cryptpilot-fde-before-sysroot` completes, dracut takes over execution. dracut identifies the dm-verity device as the root device and mounts it to `/sysroot`. Due to the nature of dm-verity, this mount is read-only. At this point, `/sysroot` presents the original rootfs content protected by integrity verification.

### 4.3 Difference Layer Establishment (cryptpilot-fde-after-sysroot)

This service executes after `sysroot.mount`, resolving the conflict between dm-verity read-only restrictions and system runtime write requirements.

#### 4.3.1 Overlayfs Delta Volume Enablement (When Using Overlayfs Mechanism)

When configured with `delta_backend = "overlayfs"`, a file-level overlay mechanism is used. The service uses the directory mounted by the original dm-verity device as the lowerdir for overlayfs.

Writable layer preparation is performed according to the `delta_location` configuration. When configured as `ram`, tmpfs in memory is used as upperdir, with data lost after reboot. When configured as `disk` or `disk-persist`, the overlay directory in the delta volume is used as upperdir, with `disk` mode clearing on each boot while `disk-persist` mode retains data when using a persistent key provider (temporary key providers such as `otp` recreate the delta volume on each boot).

Overlayfs mounting combines lowerdir, upperdir, and workdir, mounting the unified view to `/sysroot` to override the original read-only mount. After mounting, read operations are passed through to the dm-verity protected lowerdir, while write operations are redirected to the writable upperdir.

For container runtime scenarios, the following directories are bind mounted to independent subdirectories within the writable layer, with original content copied from lowerdir on first boot:
- `/var/lib/containerd/io.containerd.snapshotter.v1.overlayfs/snapshots/`
- `/var/lib/containers/`
- `/var/lib/docker/`

Failure to bind mount these directories will not prevent system startup, only error logs are recorded.

#### 4.3.2 dm-snapshot Delta Volume Enablement (When Using dm-snapshot Mechanism)

When configured with `delta_backend = "dm-snapshot"` (default), the dm-snapshot device chain has already been prepared during the `cryptpilot-fde-before-sysroot` stage. dracut mounts the dm-snapshot device directly to `/sysroot`, and this mount is already writable.

No additional operations are required at this stage; all write operations are handled at the block device layer through the dm-snapshot COW mechanism.

## 5. System Switch Stage

After `cryptpilot-fde-after-sysroot` completes, the initrd stage ends. dracut performs cleanup work and hands over control to systemd. systemd switches `/sysroot` as the real root filesystem, and the system enters the normal System Manager stage. At this point, the running root filesystem may be either the overlayfs unified view (overlayfs mechanism) or the dm-snapshot device (dm-snapshot mechanism), protected by dm-verity integrity while supporting normal write operations.

## 6. Statically Linked Kernel Configuration

CryptPilot supports statically linked kernels (all kernel modules compiled into the kernel). If your kernel uses static linking, ensure the following kernel modules are built-in:

### 6.1 Required Kernel Modules

| Module Name | Purpose | Config Option |
|-------------|---------|---------------|
| **dm_mod** | Device Mapper core | `CONFIG_BLK_DEV_DM=y` |
| **dm_linear** | Linear device mapping | Builtin |
| **dm_verity** | Integrity verification | `CONFIG_DM_VERITY=y` |
| **dm_snapshot** | Snapshot support (dm-snapshot backend) | `CONFIG_DM_SNAPSHOT=y` |
| **dm_zero** | Zero target device (dm-snapshot backend) | `CONFIG_DM_ZERO=y` |
| **dm_crypt** | LUKS/dm-crypt encryption | `CONFIG_DM_CRYPT=y` |
| **dm_integrity** | dm-integrity protection | `CONFIG_DM_INTEGRITY=y` |
| **overlay** | OverlayFS filesystem (overlayfs backend) | `CONFIG_OVERLAY_FS=y` |
| **zram** | Compressed RAM block device (ram mode) | `CONFIG_ZRAM=y` |

### 6.2 Optional Kernel Modules

| Module Name | Purpose | Config Option |
|-------------|---------|---------------|
| **loop** | Loop device (testing/debugging) | `CONFIG_BLK_DEV_LOOP=y` |
| **nbd** | Network block device (external disk) | `CONFIG_BLK_DEV_NBD=y` |

### 6.3 Configuration Example

Enable static linking in your `.config` file:

```
# Device Mapper support
CONFIG_BLK_DEV_DM=y
CONFIG_DM_VERITY=y
CONFIG_DM_SNAPSHOT=y
CONFIG_DM_ZERO=y

# Filesystem support
CONFIG_OVERLAY_FS=y

# Block device support
CONFIG_ZRAM=y
CONFIG_BLK_DEV_LOOP=y
CONFIG_BLK_DEV_NBD=y
```
