# CryptPilot系统盘加密启动架构

本文档详细阐述CryptPilot系统盘加密方案的启动流程与实现原理，涵盖从镜像准备到系统启动的完整链路。

## 1. 概述

CryptPilot系统盘加密方案旨在为Linux系统提供启动时完整性保护和运行时数据加密能力。该方案通过dm-verity技术保护根文件系统完整性，结合LUKS2实现数据加密，并通过差异层机制（支持overlayfs文件级覆盖或dm-snapshot块级快照）构建可写的运行时环境。

### 1.1 技术原理

CryptPilot系统盘加密方案通过Linux内核的dm-verity和LUKS2技术实现，能够为机密实例的系统盘提供可度量和数据加密两种能力。

- **可度量**：基于dm-verity机制，系统在启动时将对rootfs卷构建完整的哈希树结构，通过逐层校验确保文件系统的完整性。该机制将与内存加密技术相结合，将根文件系统的根哈希值存储在安全的内存中。在系统启动过程中，内核将验证rootfs卷每个数据块的哈希值是否与预存的根哈希值一致，任何未经授权的修改都会被实时检测并阻止系统启动，从而实现对根文件系统的可信度量及防篡改保障。

- **数据加密**：通过LUKS2标准，采用AES-256算法实现全盘加密。加密过程采用分层密钥体系：用户自主管理的主密钥（Master Key）用于加密数据，而主密钥本身则由另一个密钥加密密钥（KEK）进行保护。KEK通过远程证明机制在对实例进行验证后下发。所有数据在写入磁盘之前会自动进行加密，而在读取时则在机密实例的安全内存中进行解密，从而确保加密数据在云盘存储期间始终处于加密状态，并满足密钥全生命周期的自主可控需求。

### 1.2 卷结构

在CryptPilot中，数据是以卷（Volume）为单元进行加密，机密系统盘中包含两个关键卷：

```txt
                                        +-------------------------------------------+
                                        |              组合后的根文件系统              |
                                        +----------------------+--------------------+
                                        |                      |                    |
                                        |      根文件系统        |       差异数据      |
                                        |      (只读部分)       |                    |
                                        |                      |                    |
                                        +----------------------+--------------------+
                                        |                      |                    |
                                        |     只读rootfs卷      |     可读写delta卷    |
                                        | (被度量、可选加密保护)  |    (加密、完整性保护) |
                                        |                      |                    |
                                        +----------------------+--------------------+
+--------------+                        | +--------+  +--------+                    |
|    Trustee   | <-- 1. 远程证明携带 ---> | | Kernel |  | initrd |       系统盘        |
|  信任管理服务  |    根文件系统度量值       | +--------+  +----^---+                    |
+--------------+                        +------------------+------------------------+
        |                                                  |
        +--------------------------------------------------+ 2. 获取卷解密密钥
```

- **rootfs卷**：rootfs卷存放了只读的根文件系统。

    - 度量：在启动时该卷的内容会被度量，并基于内核的dm-verity机制对rootfs卷建立哈希树。由于度量值被存储在内存中，可以防止数据被修改。为了保持系统中业务程序的兼容性，在启动阶段，一个可写差异层将被应用到只读的根文件系统上，从而允许您在根文件系统上做临时性的写入修改。这些写入修改将不会破坏只读层，也不会影响只读根文件系统的度量。

    - 加密：对该卷的加密是一个可选的操作，这取决于您的业务需求。如果您需要加密rootfs卷的数据，可以在创建机密系统盘的过程中配置加密选项。

- **delta卷**：delta卷是系统盘上剩余可用空间组成的一个加密卷，包含一个可读写的Ext4文件系统。

    - 加密：在系统启动过程中，该卷会被解密，并且在进入系统后，该卷会被挂载到/data位置上。任何delta卷上写入的数据，都会被加密后落盘。用户可以将其数据文件写入到此处，在实例重新启动后，数据不会丢失。


### 1.3 核心组件

系统盘加密方案的核心组件包括：
- **cryptpilot-convert**：在镜像转换阶段准备加密磁盘布局
- **cryptpilot-fde-guest**：在系统启动时执行解密和挂载操作

整个流程分为镜像准备阶段和系统启动阶段。镜像准备阶段在离线环境中完成磁盘布局转换，系统启动阶段在每次开机时完成设备激活和文件系统挂载。

## 2. 镜像准备阶段

镜像准备阶段由`cryptpilot-convert`在离线环境中执行，负责将普通磁盘镜像转换为支持系统盘加密的布局。该阶段的核心任务是为dm-verity完整性保护准备数据结构，并规划启动时所需的元数据。

转换过程首先对原始rootfs分区进行收缩，压缩至最小尺寸以减少哈希树的存储开销。随后计算dm-verity哈希树，输出包括哈希树数据和root_hash值。哈希树数据被存储到独立的逻辑卷，而root_hash则记录到`metadata.toml`文件中。

转换后的磁盘采用LVM管理存储布局，在名为cryptpilot的卷组中创建三个逻辑卷：rootfs逻辑卷存储收缩后的rootfs数据，rootfs_hash逻辑卷存储dm-verity哈希树，delta逻辑卷作为差异层存储空间。当使用overlayfs机制时，delta卷挂载为文件系统存储可写层；当使用dm-snapshot机制时，delta卷作为块设备直接作为COW（Copy-On-Write）存储。

`metadata.toml`文件包含元数据格式版本和dm-verity的root_hash值，该文件在转换过程中被嵌入initrd镜像，启动时可在initrd环境中访问。

## 3. 启动模式与引导配置

系统盘加密方案支持两种启动模式，通过`cryptpilot-convert`的`--uki`参数选择。

### 3.1 GRUB模式（默认）

GRUB模式使用GRUB2作为引导加载程序，适用于需要多内核版本管理和启动菜单的场景。

**分区布局**：

| 分区 | 挂载点 | 用途 |
|------|--------|------|
| EFI系统分区 | `/boot/efi` | 存储shim、GRUB引导程序 |
| boot分区 | `/boot` | 存储内核、initrd、grub.cfg |
| LVM物理卷 | - | 包含rootfs、rootfs_hash、delta逻辑卷 |

**引导流程**：

```mermaid
flowchart LR
    A[EFI固件] --> B[shim]
    B --> C[GRUB]
    C --> D{启动菜单}
    D --> E[加载内核+initrd]
    E --> F[内核启动]
    F --> G[Initrd阶段]
    G --> H[系统启动]
```

GRUB模式支持多内核版本管理，用户可在启动时通过菜单选择不同内核版本。`cryptpilot-fde-host`在计算参考值时解析grubenv中的saved_entry，读取对应内核版本进行度量。对于从未启动过的镜像（grubenv为空、无saved_entry），则回退使用grub.cfg中`set default=`配置的入口（生成配置中即第一条顶层menuentry）。

### 3.2 UKI模式（`--uki`）

UKI模式使用统一内核镜像（Unified Kernel Image），将内核、initrd、内核命令行打包为单个EFI可执行文件。

**分区布局**：

| 分区 | 挂载点 | 用途 |
|------|--------|------|
| EFI系统分区 | `/boot/efi` | 存储UKI镜像(BOOTX64.EFI) |
| LVM物理卷 | - | 包含rootfs、rootfs_hash、delta逻辑卷 |

UKI模式无需独立的boot分区，分区布局更简洁。

**引导流程**：

```mermaid
flowchart LR
    A[EFI固件] --> B[UKI]
    B --> C[自解压启动内核]
    C --> D[内核启动]
    D --> E[Initrd阶段]
    E --> F[系统启动]
```

UKI生成使用dracut的`--uefi`参数，默认内核命令行为`console=tty0 console=ttyS0,115200n8`，可通过`--uki-append-cmdline`追加自定义参数。`cryptpilot-fde-host`在计算参考值时直接解析UKI镜像中的各段进行度量。

**EFI Stub 来源（`--uki-stub-version`）**：dracut 通过将内核、initrd、命令行与 systemd 的 UEFI stub（`linuxx64.efi.stub`）链接来组装 UKI。不同版本的 systemd-stub 向 PCR4/PCR8/PCR12 的度量行为不同，因此钉死 stub 版本可使度量参考值在多次构建间保持稳定。

- `--uki-stub-version distro`（默认）：从发行版自身仓库安装 `systemd-boot-unsigned`。版本随发行版浮动，因此 PCR 参考值仅在发行版包不变时才稳定。
- `--uki-stub-version <version>`：从公开的 [Arch Linux Archive](https://archive.archlinux.org/packages/s/systemd/) 下载一个钉死的 unsigned stub。取值为版本前缀，解析为最高匹配的包——`261` 选最新 `261.x`，`261.2-1` 选该精确包（完全钉死）。stub 下载后用于构建 UKI，随后删除，故转换后的镜像保持不变。解析到的精确版本与 stub 的 SHA-256 会被记录到日志，便于你验证一次后把精确值固化下来。

**节区布局**：dracut 组装出 UKI 后，转换脚本会重新组装一遍，把 `.osrel`/`.cmdline`/`.linux`/`.initrd` 按对齐后的绝对 VMA 紧挨在 stub 自身节区之后。059 及更早版本的 dracut 硬编码 VMA，且假设 stub 的 `ImageBase` 为 0（上游 dracut-ng 自 060 起改为动态计算）；而 systemd v254 及以后的 stub 的 `ImageBase` 很大，这些 VMA 会回卷，把 `.linux`/`.initrd` 推到约 2.8 GiB 处：真实数据约 0.12 GiB，`SizeOfImage` 却涨到约 2.93 GiB，导致启动变慢，严格的固件还会直接报 `Load error`（见 dracut#2431 与 systemd#28419）。重新组装无需改动 rootfs 即可绕开该问题，并使布局只取决于钉死的 stub，而不再取决于镜像内的 dracut 版本。最终的 `SizeOfImage` 与文件大小会记录到日志，若仍存在空洞则转换直接失败。

### 3.3 模式对比

| 特性 | GRUB模式 | UKI模式 |
|------|---------|---------|
| 分区数量 | 3个（EFI、boot、LVM） | 2个（EFI、LVM） |
| 引导文件 | 多个（shim、GRUB、内核、initrd） | 单个UKI文件 |
| 多内核支持 | 是 | 否 |
| 启动菜单 | 有 | 无 |
| 命令行定制 | 通过grub.cfg | 通过`--uki-append-cmdline` |

两种模式在Initrd阶段之后的处理流程完全相同，差异主要体现在镜像转换阶段的分区布局和引导文件生成方式。

## 4. Initrd阶段

Initrd阶段是系统盘加密方案的核心执行阶段，由systemd服务编排完成设备激活和文件系统挂载。该阶段通过两个服务协同工作：`cryptpilot-fde-before-sysroot`负责准备块设备，`cryptpilot-fde-after-sysroot`负责构建可写的运行时环境。

### 3.1 启动前准备（cryptpilot-fde-before-sysroot）

该服务在`initrd-root-device.target`之前执行，是设备准备的关键阶段。服务首先激活LVM卷组，使所有逻辑卷可见。随后从`metadata.toml`读取root_hash，该值是dm-verity设备激活时的完整性校验依据。

rootfs设备链的构建根据加密配置有所不同。若配置了rootfs加密，服务首先通过密钥提供者获取passphrase并打开LUKS2加密卷，再在该解密设备上建立dm-verity。若未配置加密，则直接在rootfs逻辑卷上建立dm-verity。

**dm-verity与dm-crypt的分层顺序**

- CryptPilot采用"先解密、后校验"的顺序：dm-crypt位于下层（紧贴磁盘，负责解密），dm-verity位于上层（靠近文件系统，对明文校验），哈希树针对明文构建。该选择主要基于两点考量：其一，root_hash与加密密钥无关，轮换密钥或重新加密时无需重建哈希树，运维成本更低；其二，同一份参考值可度量使用不同密钥的多个实例，便于在多租户远程证明场景下统一管理参考值。

- 作为对比，另一种顺序是将dm-verity置于dm-crypt之下，哈希树针对密文构建。该顺序符合"先认证后解密"（Encrypt-then-MAC）的密码学原则，可在不解锁的情况下校验磁盘完整性，避免对可能被篡改的密文执行解密，安全性组合更严谨；但其代价是密钥轮换会导致全盘密文变化而必须重建整棵哈希树，且root_hash依赖加密密钥，每个使用独立密钥的实例都需要独立的参考值，不利于多租户统一度量。综合机密计算场景的实际需求，CryptPilot选择了前者。


#### 3.1.1 delta卷的初始化和扩容

服务会先检查LVM物理卷所在磁盘是否有未分配空间，若有则扩展分区表，并扩容LVM物理卷，这一机制使系统能够自动适应云环境中磁盘扩容的场景。

delta卷的初始化也在此一阶段完成。服务会先检查delta逻辑卷是否存在，若不存在则创建并占用卷组全部剩余空间。若delta卷已存在，则将其扩容至卷组剩余空间。

在扩容 ext4 文件系统前，服务先清除其只读特性，再对尚未挂载的可写块设备执行 `e2fsck -f -p`。仅退出码 0（正常）和 1（错误已修复）允许继续扩容，其他退出码会终止启动。即使文件系统处于 clean 状态或容量没有变化，也会执行强制检查，因此大文件系统的启动时间可能增加。

**delta卷解密流程**：

```text
delta_lv → dm-crypt → dm-integrity(可选) → 解密后的delta卷块设备
```

在delta逻辑卷创建或扩容后，服务准备其LUKS2加密并打开解密后的delta卷块设备：当使用`otp`密钥提供者时，每次启动都会生成新的256位随机口令并使用迭代`1000`次的PBKDF2-HMAC-SHA256（跳过PBKDF校准）重新格式化LUKS2卷；使用其他密钥提供者时，先获取passphrase，再判断是否需要重新初始化，并在需要重建时使用默认PBKDF策略格式化LUKS2卷。解密后的delta卷块设备将用于承载差异层数据。系统支持两种差异层实现机制，通过`delta_backend`配置选择，默认为dm-snapshot。

#### 3.1.2 overlayfs delta卷准备（当使用overlayfs机制时）

当配置`delta_backend = "overlayfs"`时，服务会在解密后的delta卷块设备上创建ext4文件系统，用于存储overlay upperdir和workdir。

**设备链结构**：

```text
rootfs_lv → [dm-crypt] → dm-verity ──┬─→ overlayfs ──→ /sysroot
                                     │
                               upper layer
                          (解密后的delta卷 或 tmpfs)
```

#### 3.1.3 dm-snapshot设备链准备（当使用dm-snapshot机制时）

当配置`delta_backend = "dm-snapshot"`（默认）时，服务会将解密后的delta卷块设备直接作为COW存储使用。随后继续构建dm-snapshot设备链，使dracut能够直接挂载可写的根文件系统。

**设备链结构**：

```text
rootfs_lv → [dm-crypt] → dm-verity ──┬─→ dm-linear ──→ dm-snapshot ──→ /sysroot
                                     │                      ↑
                                  dm-zero                   │
                                     │                   COW设备
                              (大小等于COW设备)    (解密后的delta卷 或 zram)
```

构建过程分为以下步骤：

1. **准备COW设备**：根据`delta_location`配置准备写时复制存储
   - `delta_location = "ram"`：创建zram内存块设备，大小等于系统内存
   - `delta_location = "disk"`或`"disk-persist"`：使用delta逻辑卷作为COW设备

2. **创建dm-zero设备**：创建与COW设备等大的dm-zero设备，用于扩展origin设备大小

3. **创建dm-linear设备**：将dm-verity设备和dm-zero设备线性拼接，得到一个比原始rootfs更大的虚拟设备

4. **创建dm-snapshot设备**：在dm-linear设备上建立快照，使用COW设备存储变更数据

**持久化策略**：

- `disk`模式：每次启动重新初始化COW设备，丢弃所有变更
- `disk-persist`模式：在使用持久化密钥提供者时保留COW设备内容，重启后恢复变更（若使用`otp`等临时密钥提供者，每次启动仍会重建delta卷）

dm-snapshot机制无需容器运行时目录的特殊处理，所有写入操作直接在块层完成。

### 3.2 dracut挂载sysroot

`cryptpilot-fde-before-sysroot`完成后，dracut接管执行。dracut识别dm-verity设备为root设备，将其挂载到`/sysroot`。由于dm-verity的特性，此挂载为只读。此时`/sysroot`呈现的是受完整性保护的原始rootfs内容。

### 3.3 差异层建立（cryptpilot-fde-after-sysroot）

该服务在`sysroot.mount`之后执行，解决dm-verity只读限制与系统运行时写入需求的矛盾。

#### 3.3.1 overlayfs delta卷启用（当使用overlayfs机制时）

当配置`delta_backend = "overlayfs"`时，使用文件级覆盖机制。服务将原始dm-verity设备挂载的目录作为overlayfs的lowerdir。

可写层的准备根据配置`delta_location`进行。配置为`ram`时使用内存中的tmpfs作为upperdir，数据在重启后丢失。配置为`disk`或`disk-persist`时使用delta卷中的overlay目录作为upperdir，`disk`模式在每次启动时清空，而`disk-persist`模式在使用持久化密钥提供者时保留数据（若使用`otp`等临时密钥提供者，每次启动仍会重建delta卷）。

overlayfs挂载将lowerdir、upperdir和workdir组合，将联合视图挂载到`/sysroot`覆盖原有的只读挂载。挂载后读取操作透传到dm-verity保护的lowerdir，写入操作重定向到可写的upperdir。

对于容器运行时等场景，以下目录会被bind mount到可写层内的独立子目录，首次启动时从lowerdir复制原始内容：
- `/var/lib/containerd/io.containerd.snapshotter.v1.overlayfs/snapshots/`
- `/var/lib/containers/`
- `/var/lib/docker/`

这些目录的bind mount失败不会阻止系统启动，仅记录错误日志。

#### 3.3.2 dm-snapshot delta卷启用（当使用dm-snapshot机制时）

当配置`delta_backend = "dm-snapshot"`（默认）时，dm-snapshot设备链已在`cryptpilot-fde-before-sysroot`阶段准备完成。dracut直接挂载dm-snapshot设备到`/sysroot`，该挂载即为可写状态。

此阶段无需额外操作，所有写入操作已在块设备层通过dm-snapshot的COW机制处理。

## 5. 系统切换阶段

`cryptpilot-fde-after-sysroot`完成后，initrd阶段结束。dracut执行清理工作，将控制权交给systemd。systemd将`/sysroot`作为真实根文件系统切换，系统进入正常的System Manager阶段。此时运行的根文件系统根据配置可能是overlayfs联合视图（overlayfs机制）或dm-snapshot设备（dm-snapshot机制），既受dm-verity完整性保护又支持正常写入操作。

## 静态链接内核配置

CryptPilot支持静态链接内核（所有内核模块编译进内核）。如果您的内核采用静态链接方式，需要确保以下内核模块已内联到内核中：

### 6.1 必需的内核模块

| 模块名 | 用途 | 配置选项 |
|--------|------|----------|
| **dm_mod** | Device Mapper 核心 | `CONFIG_BLK_DEV_DM=y` |
| **dm_linear** | 线性设备映射 | 内建 |
| **dm_verity** | 完整性验证 | `CONFIG_DM_VERITY=y` |
| **dm_snapshot** | 快照支持（dm-snapshot后端） | `CONFIG_DM_SNAPSHOT=y` |
| **dm_zero** | Zero 目标设备（dm-snapshot后端） | `CONFIG_DM_ZERO=y` |
| **dm_crypt** | LUKS/dm-crypt 加密 | `CONFIG_DM_CRYPT=y` |
| **dm_integrity** | dm-integrity 完整性保护 | `CONFIG_DM_INTEGRITY=y` |
| **overlay** | OverlayFS 文件系统（overlayfs后端） | `CONFIG_OVERLAY_FS=y` |
| **zram** | 压缩 RAM 块设备（ram模式） | `CONFIG_ZRAM=y` |
| **loop** | 回环设备 | `CONFIG_BLK_DEV_LOOP=y` |

### 6.2 可选的内核模块

| 模块名 | 用途 | 配置选项 |
|--------|------|----------|
| **nbd** | 网络块设备（外部磁盘使用） | `CONFIG_BLK_DEV_NBD=y` |

### 6.3 配置示例

在 `.config` 文件中启用静态链接：

```
# Device Mapper 支持
CONFIG_BLK_DEV_DM=y
CONFIG_DM_VERITY=y
CONFIG_DM_CRYPT=y
CONFIG_DM_INTEGRITY=y
CONFIG_DM_SNAPSHOT=y
CONFIG_DM_ZERO=y

# 文件系统支持
CONFIG_OVERLAY_FS=y

# 块设备支持
CONFIG_ZRAM=y
CONFIG_BLK_DEV_LOOP=y
CONFIG_BLK_DEV_NBD=y
```
