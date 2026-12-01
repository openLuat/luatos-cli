//! F101（F101S3 / F101S4）原生 USB FEL + 串口加载器 + SPI NOR 烧录。
//!
//! USB FEL 只提供「刷 Bootloader」这一条上层入口（仅 F101S3）：镜像、地址、容量全部来自
//! [`F101Package`] 的元数据，调用方无法指定任意 flash 地址。
//!
//! 串口加载器见 [`uart`]：按分区写 app/script/kv/littlefs、显式请求时单次 `MAINTAIN` 写 res、
//! 擦除 kv/littlefs、软件复位与启动标记等待；bootloader/upgrade 不经 UART 写入。
//!
//! 完整 run 对 F101S3/S4 一致：只要求分区读写、只写 app/script。旧 S3 包里的 res 镜像/分区
//! 仍可解析，但 run 不会写入。F101S4 另外没有可用的 FEL 恢复路径，
//! Bootloader 必须是设备上已安装的兼容版本，任何请求都不会枚举 FEL 或写 SPI NOR。
//!
//! 协议参考 xfel v1.4.0（MIT，见 `XFEL-LICENSE`）：USB 帧与 SPI helper 见
//! [`fel`] / [`spinor`] 模块文档。

pub mod controller;
pub mod fel;
pub(crate) mod payload;
pub(crate) mod spinor;
pub mod uart;
pub mod workflow;

#[cfg(test)]
pub(crate) mod mock;

pub use controller::{ChannelPair, Controller, ControllerLink, ControllerReply, ResetControl};
pub use fel::{FelDevice, FelProbeError, FelVersion};
pub use uart::{BootMarkers, Codec, EraseReport, HelloInfo, PartitionInfo, ProtocolVersionError, UartLink, UartLoader, UartTiming, WriteReport};
pub use workflow::{
    bootloader_only, erase_partition, execute, run, run_with_script, script, write_partition, F101Config, F101Hardware, F101Options, F101Report, F101Request, FlashBackend,
    LoaderSession, ResetSource,
};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use luatos_soc::F101Package;
use sha2::{Digest, Sha256};

use crate::{FlashProgress, ProgressCallback};
use spinor::{erase_window, NorAccess, SpiNor, SpinorInfo};

/// 只允许烧录的分区名。
pub const BOOTLOADER_PARTITION: &str = "bootloader";
/// 等待 FEL 设备出现的默认超时（无控制器时覆盖人工按住 FEL 再复位的动作时间）。
pub const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(120);
/// 完整 run（F101S3/S4 一致）只需要分区读写：run 只写 app/script。
///
/// res 维护写只在显式 `WritePartition { partition: "res" }` 时要求，run 不再写 res。
pub const RUN_REQUIRED_CAPABILITIES: u32 = uart::CAP_PARTITION;
/// 写入与校验的进度分块（同时也是取消检查粒度）。
const IO_CHUNK: usize = 4096;

// ─── eGON 引导镜像（与 SDK `main.c::boot_image_valid` 对齐） ──────────────────

/// eGON 引导镜像的最小长度（SDK `size < 8192` 判据）。
const EGON_MIN_BYTES: u32 = 8192;
/// eGON 引导镜像必须按 8192 字节对齐（SDK `size % 8192` 判据）。
const EGON_ALIGN: u32 = 8192;
/// eGON magic 在镜像里的偏移（SDK `memcmp(image + 4, "eGON.BT0", 8)`）。
const EGON_MAGIC: &[u8] = b"eGON.BT0";
/// magic 的偏移。
const EGON_MAGIC_OFFSET: usize = 4;
/// 长度字段偏移（SDK `get32(image + 16) == size`）。
const EGON_SIZE_OFFSET: usize = 16;
/// 校验和字段偏移；这一个字在求和时被常数替换。
const EGON_CHECKSUM_OFFSET: usize = 12;
/// 校验和里第 3 个字的固定种子（SDK `0x5f0a6c39`）。
const EGON_CHECKSUM_SEED: u32 = 0x5f0a_6c39;
/// `JAL` 的 opcode（指令低 12 位）。
const EGON_JAL_OPCODE: u32 = 0x6f;
/// 镜像头长度：跳转目标必须越过头部。
const EGON_HEADER_BYTES: u32 = 0x40;

fn egon_word(image: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([image[offset], image[offset + 1], image[offset + 2], image[offset + 3]])
}

/// SDK `boot_image_valid` 的宿主端等价校验。
///
/// 只核对包内 SHA-256 不够：SHA 对得上只说明「镜像与元数据一致」，说明不了它是不是
/// BROM 能引导的 eGON 镜像。这里与设备侧逐条对齐（长度 >= 8192 且按 8192 对齐、
/// 不超过 bootloader 分区、`image+4` 是 `"eGON.BT0"`、长度字段等于实际字节数、
/// 首指令是 `JAL` 且跳转目标落在 `[0x40, size)`、以及 BROM 的校验和），
/// 任何一条不符都在打开 USB 之前拒绝，绝不把坏 Bootloader 写进 NOR。
pub(crate) fn egon_image_valid(image: &[u8], partition_size: u32) -> Result<()> {
    let size = u32::try_from(image.len()).context("F101 Bootloader 镜像长度超出 32 位")?;
    ensure!(
        size >= EGON_MIN_BYTES,
        "F101 Bootloader 镜像只有 {size} 字节，小于 eGON 引导镜像的最小长度 {EGON_MIN_BYTES} 字节"
    );
    ensure!(size % EGON_ALIGN == 0, "F101 Bootloader 镜像 {size} 字节没有按 {EGON_ALIGN} 字节对齐（eGON 要求整块对齐）");
    ensure!(size <= partition_size, "F101 Bootloader 镜像 {size} 字节超过 bootloader 分区容量 {partition_size} 字节");
    let magic = &image[EGON_MAGIC_OFFSET..EGON_MAGIC_OFFSET + EGON_MAGIC.len()];
    ensure!(
        magic == EGON_MAGIC,
        "F101 Bootloader 不是 eGON 引导镜像：偏移 {EGON_MAGIC_OFFSET} 处应为 {:?}，实际 {:02X?}",
        String::from_utf8_lossy(EGON_MAGIC),
        magic
    );
    let declared = egon_word(image, EGON_SIZE_OFFSET);
    ensure!(declared == size, "F101 Bootloader 镜像头声明的长度 {declared} 与实际 {size} 字节不一致");
    let instruction = egon_word(image, 0);
    ensure!(
        instruction & 0xfff == EGON_JAL_OPCODE,
        "F101 Bootloader 首指令不是 JAL（低 12 位 0x{:03X}，应为 0x{EGON_JAL_OPCODE:03X}）",
        instruction & 0xfff
    );
    // RISC-V JAL 的立即数按 [20|10:1|11|19:12] 分散存储。
    let offset = ((instruction >> 31) << 20) | (((instruction >> 21) & 0x3ff) << 1) | (((instruction >> 20) & 1) << 11) | (((instruction >> 12) & 0xff) << 12);
    ensure!(
        (EGON_HEADER_BYTES..size).contains(&offset),
        "F101 Bootloader 的 JAL 跳转目标 0x{offset:X} 不在 [0x{EGON_HEADER_BYTES:X}, 0x{size:X}) 内"
    );
    let mut sum = 0u32;
    for offset in (0..image.len()).step_by(4) {
        sum = sum.wrapping_add(if offset == EGON_CHECKSUM_OFFSET { EGON_CHECKSUM_SEED } else { egon_word(image, offset) });
    }
    let stored = egon_word(image, EGON_CHECKSUM_OFFSET);
    ensure!(sum == stored, "F101 Bootloader eGON 校验和不符：计算 0x{sum:08X}，镜像记录 0x{stored:08X}");
    Ok(())
}

/// 校验完整 run 所需的加载器能力：只要分区读写（app/script）。
///
/// deflate、NORREAD、INFO/RESET 都是可选增强：缺少时只放弃对应优化或附加命令，
/// 不因此把加载器判成「低版本」。
pub fn ensure_run_capabilities(hello: &HelloInfo) -> Result<()> {
    hello.require_capability(uart::CAP_PARTITION, "分区读写（app/script 写入）")?;
    Ok(())
}

// ─── 烧录计划 ───────────────────────────────────────────────────────────────

/// Bootloader 烧录计划：全部是 flash 绝对地址，构建时已完成越界与完整性校验。
#[derive(Debug, Clone, PartialEq, Eq)]
struct BootloaderPlan {
    /// 镜像在 flash 中的起始地址。
    offset: u32,
    /// 镜像字节数。
    len: u32,
    /// 擦除区间起点（按擦除块对齐，只会比镜像更宽）。
    erase_base: u32,
    /// 擦除区间长度。
    erase_len: u32,
    /// bootloader 分区范围。
    partition_start: u32,
    partition_end: u32,
    /// SOC 声明的 flash 容量。
    flash_size: u32,
    /// 镜像 SHA-256（小写）。
    sha256: String,
}

impl BootloaderPlan {
    /// 用包元数据与镜像字节构建计划；任何不一致都在访问硬件前拒绝。
    fn build(package: &F101Package, image: &[u8]) -> Result<Self> {
        let bootloader = package.require_image(BOOTLOADER_PARTITION)?;
        let partition = package
            .partition(BOOTLOADER_PARTITION)
            .with_context(|| format!("F101 SOC 缺少 {BOOTLOADER_PARTITION} 分区"))?;
        ensure!(!image.is_empty(), "F101 Bootloader 镜像为空");
        ensure!(
            image.len() == bootloader.bytes as usize,
            "F101 Bootloader 镜像大小 {} 与分区元数据的 bytes {} 不一致",
            image.len(),
            bootloader.bytes
        );
        let sha256 = format!("{:x}", Sha256::digest(image));
        ensure!(
            sha256.eq_ignore_ascii_case(&bootloader.sha256),
            "F101 Bootloader 镜像 SHA-256 校验失败（期望 {}，实际 {sha256}）",
            bootloader.sha256
        );
        ensure!(
            partition.contains(bootloader.offset, bootloader.bytes),
            "F101 Bootloader 镜像 0x{:X}+0x{:X} 超出分区 {} [0x{:X},0x{:X})",
            bootloader.offset,
            bootloader.bytes,
            partition.name,
            partition.offset,
            partition.end()
        );
        // 设备侧 `boot_image_valid` 的宿主端等价校验：镜像必须是 BROM 能引导的 eGON。
        egon_image_valid(image, partition.size)?;

        let (erase_base, erase_len) = erase_window(bootloader.offset, bootloader.bytes, package.erase_size())?;
        let plan = Self {
            offset: bootloader.offset,
            len: bootloader.bytes,
            erase_base,
            erase_len: u32::try_from(erase_len).context("F101 Bootloader 擦除范围超出 32 位地址空间")?,
            partition_start: partition.offset,
            partition_end: partition.end(),
            flash_size: package.flash_size(),
            sha256,
        };
        plan.check_partition()?;
        Ok(plan)
    }

    /// 用芯片实际的擦除块大小重算擦除区间（SOC 声明的 erase_size 可能比芯片小）。
    fn rebase(self, erase_size: u32) -> Result<Self> {
        if erase_size == 0 {
            bail!("SPI NOR 擦除块大小为 0");
        }
        let (erase_base, erase_len) = erase_window(self.offset, self.len, erase_size)?;
        let plan = Self {
            erase_base,
            erase_len: u32::try_from(erase_len).context("F101 Bootloader 擦除范围超出 32 位地址空间")?,
            ..self
        };
        plan.check_partition()?;
        Ok(plan)
    }

    /// 擦除区间与镜像区间必须完全落在 bootloader 分区内。
    fn check_partition(&self) -> Result<()> {
        ensure!(
            self.erase_base >= self.partition_start,
            "F101 擦除区间起点 0x{:X} 越过 bootloader 分区起点 0x{:X}",
            self.erase_base,
            self.partition_start
        );
        let erase_end = u64::from(self.erase_base) + u64::from(self.erase_len);
        ensure!(
            erase_end <= u64::from(self.partition_end),
            "F101 擦除区间 0x{:X}+0x{:X} 越过 bootloader 分区终点 0x{:X}",
            self.erase_base,
            self.erase_len,
            self.partition_end
        );
        let image_end = u64::from(self.offset) + u64::from(self.len);
        ensure!(
            image_end <= u64::from(self.partition_end),
            "F101 Bootloader 镜像 0x{:X}+0x{:X} 越过分区终点 0x{:X}",
            self.offset,
            self.len,
            self.partition_end
        );
        Ok(())
    }
}

// ─── 对外入口 ───────────────────────────────────────────────────────────────

/// 烧录 F101 Bootloader。
///
/// `image` 必须是 `.soc` 里 `bootloader` 分区的镜像字节（[`F101Package::image_bytes`]），
/// 地址与容量全部取自包元数据；写完后会重新读回并比对 SHA-256。
/// F101S4 没有 FEL 恢复路径，会在任何镜像校验/USB 等待之前直接拒绝。
pub fn flash_bootloader(package: &F101Package, image: &[u8], selector: Option<&str>, on_progress: &ProgressCallback, cancel: Arc<AtomicBool>) -> Result<FelVersion> {
    ensure!(!package.is_s4(), "F101S4 不支持通过 FEL 刷写 Bootloader：请使用已安装的兼容 Bootloader 通过 UART 下载");
    let plan = BootloaderPlan::build(package, image)?;
    check_cancel(&cancel)?;
    let message = format!("等待 F101 FEL 设备（最多 {} 秒）", DEFAULT_WAIT_TIMEOUT.as_secs());
    report(on_progress, 0.0, &message);
    let device = FelDevice::wait(selector, DEFAULT_WAIT_TIMEOUT, &cancel).context("连接 F101 FEL 设备失败")?;
    let version = device.version().clone();
    let message = format!("FEL 握手成功：chip id 0x{:08X}，BROM 0x{:08X}", version.id, version.firmware);
    report(on_progress, 0.0, &message);

    let mut nor = SpiNor::open(device.into_link()).context("初始化 F101 SPI NOR 失败")?;
    program_bootloader(&mut nor, &plan, image, on_progress, &cancel)?;
    // 终态由上层编排（workflow / CLI）拥有：这里只报告「Bootloader 写入完成」。
    report(on_progress, 100.0, "F101 Bootloader 烧录完成");
    Ok(version)
}

/// 擦除 → 写入 → 回读校验（不碰 USB，便于用内存 NOR 测试）。
fn program_bootloader<N: NorAccess>(nor: &mut N, plan: &BootloaderPlan, image: &[u8], on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<()> {
    check_cancel(cancel)?;
    ensure!(image.len() == plan.len as usize, "F101 Bootloader 镜像大小 {} 与烧录计划 {} 不一致", image.len(), plan.len);
    let info: &SpinorInfo = nor.info();
    ensure!(
        info.capacity == u64::from(plan.flash_size),
        "SPI NOR 容量 0x{:X} 与 SOC 声明的 flash_size 0x{:X} 不匹配",
        info.capacity,
        plan.flash_size
    );
    let sector = info.erase_sector_size().context("SPI NOR 未声明可用的擦除指令，无法烧录")?;
    let plan = plan.clone().rebase(sector)?;

    let total = u64::from(plan.erase_len) + u64::from(plan.len) * 2;
    let message = format!(
        "SPI NOR {}（0x{:X} 字节，擦除块 0x{sector:X}），擦除 0x{:X}+0x{:X}",
        info.name, info.capacity, plan.erase_base, plan.erase_len
    );
    report(on_progress, 0.0, &message);

    nor.erase_range(plan.erase_base, plan.erase_len).context("擦除 F101 Bootloader 分区失败")?;
    report(on_progress, percent(u64::from(plan.erase_len), total), "擦除完成");

    let mut written = 0usize;
    while written < image.len() {
        check_cancel(cancel)?;
        let end = (written + IO_CHUNK).min(image.len());
        let address = plan.offset.checked_add(written as u32).context("F101 Bootloader 写入地址溢出")?;
        nor.write_range(address, &image[written..end])
            .with_context(|| format!("写入 F101 Bootloader 0x{address:08X} 失败"))?;
        written = end;
        report(on_progress, percent(u64::from(plan.erase_len) + written as u64, total), "写入 Bootloader");
    }

    let mut readback = vec![0u8; image.len()];
    let mut verified = 0usize;
    while verified < readback.len() {
        check_cancel(cancel)?;
        let end = (verified + IO_CHUNK).min(readback.len());
        let address = plan.offset.checked_add(verified as u32).context("F101 Bootloader 校验地址溢出")?;
        nor.read_range(address, &mut readback[verified..end])
            .with_context(|| format!("回读 F101 Bootloader 0x{address:08X} 失败"))?;
        verified = end;
        report(
            on_progress,
            percent(u64::from(plan.erase_len) + u64::from(plan.len) + verified as u64, total),
            "校验 Bootloader",
        );
    }
    let digest = format!("{:x}", Sha256::digest(&readback));
    ensure!(digest == plan.sha256, "F101 Bootloader 回读校验失败：期望 SHA-256 {}，回读 {digest}", plan.sha256);
    Ok(())
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("用户取消");
    }
    Ok(())
}

fn percent(done: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        (done as f64 * 100.0 / total as f64).min(100.0) as f32
    }
}

fn report(on_progress: &ProgressCallback, percent: f32, message: &str) {
    on_progress(&FlashProgress::info("F101", percent, message).with_region(BOOTLOADER_PARTITION));
}

#[cfg(test)]
mod tests {
    use super::*;
    use luatos_soc::{F101Package, SocArchive};
    use std::io::Write;

    const FLASH_SIZE: u64 = 0x100_0000;
    const BOOTLOADER_OFFSET: u64 = 0x0;
    const BOOTLOADER_SIZE: u64 = 0x1_0000;
    const APP_OFFSET: u64 = 0x1_0000;
    const APP_SIZE: u64 = 0x4_0000;

    /// 编码 `jal x0, offset`（RISC-V 的立即数按 [20|10:1|11|19:12] 分散存储）。
    fn jal_x0(offset: u32) -> u32 {
        assert_eq!(offset & 1, 0, "JAL 偏移必须是偶数");
        let bit20 = (offset >> 20) & 1;
        let bits10_1 = (offset >> 1) & 0x3ff;
        let bit11 = (offset >> 11) & 1;
        let bits19_12 = (offset >> 12) & 0xff;
        EGON_JAL_OPCODE | (bits19_12 << 12) | (bit11 << 20) | (bits10_1 << 21) | (bit20 << 31)
    }

    /// 按 SDK 的规则重算 eGON 校验和（第 3 个字按常数计入）。
    fn reseal_egon(image: &mut [u8]) {
        let mut sum = 0u32;
        for offset in (0..image.len()).step_by(4) {
            sum = sum.wrapping_add(if offset == EGON_CHECKSUM_OFFSET { EGON_CHECKSUM_SEED } else { egon_word(image, offset) });
        }
        image[EGON_CHECKSUM_OFFSET..EGON_CHECKSUM_OFFSET + 4].copy_from_slice(&sum.to_le_bytes());
    }

    /// 构造一个能通过设备侧 `boot_image_valid` 的 eGON Bootloader（`jal x0, 0x40`）。
    fn egon_image(size: usize) -> Vec<u8> {
        assert!(size >= EGON_MIN_BYTES as usize && size.is_multiple_of(EGON_ALIGN as usize));
        let mut image = vec![0u8; size];
        image[..4].copy_from_slice(&jal_x0(EGON_HEADER_BYTES).to_le_bytes());
        image[EGON_MAGIC_OFFSET..EGON_MAGIC_OFFSET + EGON_MAGIC.len()].copy_from_slice(EGON_MAGIC);
        image[EGON_SIZE_OFFSET..EGON_SIZE_OFFSET + 4].copy_from_slice(&(size as u32).to_le_bytes());
        reseal_egon(&mut image);
        image
    }

    fn bootloader_image() -> Vec<u8> {
        egon_image(8192)
    }

    /// 用给定元数据与文件构造最小 ZIP F101 包。
    fn package_from(metadata: &serde_json::Value, files: &[(&str, &[u8])]) -> (tempfile::NamedTempFile, F101Package) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut writer = zip::ZipWriter::new(file.reopen().unwrap());
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("info.json", options).unwrap();
        writer.write_all(&serde_json::to_vec(metadata).unwrap()).unwrap();
        for (name, data) in files {
            writer.start_file(*name, options).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
        let mut archive = SocArchive::open(file.path().to_str().unwrap()).unwrap();
        let package = F101Package::load(&mut archive).unwrap();
        (file, package)
    }

    /// 合法的 bootloader + app 双分区包（元数据与实际镜像哈希一致）。
    fn test_package(bootloader: &[u8]) -> (tempfile::NamedTempFile, F101Package) {
        let app = b"app-image-placeholder".to_vec();
        let metadata = serde_json::json!({
            "format": "f101s3-partitioned-soc-v1",
            "firmware_type": 101,
            "chip": {"type": "f101s3"},
            "flash_size": FLASH_SIZE,
            "erase_size": 4096,
            "partitions": {
                "bootloader": {"offset": BOOTLOADER_OFFSET, "size": BOOTLOADER_SIZE},
                "app": {"offset": APP_OFFSET, "size": APP_SIZE},
            },
            "images": [
                {
                    "partition": "bootloader",
                    "file": "bootloader.bin",
                    "offset": BOOTLOADER_OFFSET,
                    "size": BOOTLOADER_SIZE,
                    "bytes": bootloader.len(),
                    "sha256": format!("{:x}", Sha256::digest(bootloader)),
                },
                {
                    "partition": "app",
                    "file": "app.img",
                    "offset": APP_OFFSET,
                    "size": APP_SIZE,
                    "bytes": app.len(),
                    "sha256": format!("{:x}", Sha256::digest(&app)),
                },
            ],
        });
        package_from(&metadata, &[("bootloader.bin", bootloader), ("app.img", app.as_slice())])
    }

    /// 内存 NOR：记录擦除区间，写入后读回原样返回（可注入损坏）。
    struct MemoryNor {
        info: SpinorInfo,
        memory: Vec<u8>,
        erased: Vec<(u32, u32)>,
        written: Vec<(u32, usize)>,
        /// 写入完成后篡改该偏移的字节，模拟回读不一致。
        corrupt: Option<usize>,
        /// 擦除后触发取消，模拟用户中途取消。
        cancel: Option<Arc<AtomicBool>>,
    }

    impl MemoryNor {
        fn new(capacity: u64) -> Self {
            Self {
                info: SpinorInfo::for_test(capacity),
                memory: vec![0xffu8; capacity as usize],
                erased: Vec::new(),
                written: Vec::new(),
                corrupt: None,
                cancel: None,
            }
        }
    }

    impl NorAccess for MemoryNor {
        fn info(&self) -> &SpinorInfo {
            &self.info
        }

        fn read_range(&mut self, address: u32, buf: &mut [u8]) -> Result<()> {
            let start = address as usize;
            assert!(start + buf.len() <= self.memory.len(), "读越界: 0x{address:X}+{}", buf.len());
            buf.copy_from_slice(&self.memory[start..start + buf.len()]);
            Ok(())
        }

        fn erase_range(&mut self, address: u32, len: u32) -> Result<()> {
            let start = address as usize;
            assert!(start + len as usize <= self.memory.len(), "擦除越界: 0x{address:X}+{len}");
            assert_eq!(start % 4096, 0, "擦除起点未按块对齐");
            assert_eq!(len % 4096, 0, "擦除长度未按块对齐");
            self.memory[start..start + len as usize].fill(0xff);
            self.erased.push((address, len));
            if let Some(cancel) = &self.cancel {
                cancel.store(true, Ordering::Relaxed);
            }
            Ok(())
        }

        fn write_range(&mut self, address: u32, data: &[u8]) -> Result<()> {
            let start = address as usize;
            assert!(start + data.len() <= self.memory.len(), "写越界: 0x{address:X}+{}", data.len());
            self.memory[start..start + data.len()].copy_from_slice(data);
            self.written.push((address, data.len()));
            if let Some(offset) = self.corrupt.take() {
                self.memory[offset] ^= 0xff;
            }
            Ok(())
        }
    }

    fn collect_progress() -> (ProgressCallback, Arc<std::sync::Mutex<Vec<FlashProgress>>>) {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = log.clone();
        let callback: ProgressCallback = Box::new(move |progress| sink.lock().unwrap().push(progress.clone()));
        (callback, log)
    }

    // ─── 计划校验 ───

    #[test]
    fn plan_uses_package_metadata() {
        let image = bootloader_image();
        let (_file, package) = test_package(&image);
        let plan = BootloaderPlan::build(&package, &image).expect("plan");
        assert_eq!(plan.offset, 0);
        assert_eq!(plan.len, image.len() as u32);
        assert_eq!(plan.erase_base, 0);
        assert_eq!(plan.erase_len, 8192, "按 SOC 的 erase_size 对齐");
        assert_eq!(plan.partition_end, (BOOTLOADER_OFFSET + BOOTLOADER_SIZE) as u32);
        assert_eq!(plan.flash_size, FLASH_SIZE as u32);
        assert_eq!(plan.sha256, format!("{:x}", Sha256::digest(&image)));
        assert_eq!(plan.rebase(0x1_0000).unwrap().erase_len, 0x1_0000);
    }

    #[test]
    fn plan_rejects_image_that_does_not_match_metadata() {
        let image = bootloader_image();
        let (_file, package) = test_package(&image);
        let mut corrupted = image.clone();
        corrupted[7] ^= 0xff;
        let err = format!("{:#}", BootloaderPlan::build(&package, &corrupted).unwrap_err());
        assert!(err.contains("SHA-256"), "{err}");

        let err = format!("{:#}", BootloaderPlan::build(&package, &image[..100]).unwrap_err());
        assert!(err.contains("不一致"), "{err}");
        assert!(format!("{:#}", BootloaderPlan::build(&package, &[]).unwrap_err()).contains("为空"));
    }

    /// eGON 结构与校验和都必须核对：坏 magic/长度/校验和/跳转在 USB 之前就被拒绝。
    /// 每个用例都用 `test_package` 重新计算元数据 SHA，确保失败原因不是哈希不匹配。
    #[test]
    fn plan_rejects_invalid_egon_bootloader_before_usb() {
        let image = bootloader_image();

        let mut bad_magic = image.clone();
        bad_magic[EGON_MAGIC_OFFSET..EGON_MAGIC_OFFSET + 8].copy_from_slice(b"eGON.XXX");
        reseal_egon(&mut bad_magic);
        let (_file, package) = test_package(&bad_magic);
        let err = format!("{:#}", BootloaderPlan::build(&package, &bad_magic).unwrap_err());
        assert!(err.contains("eGON 引导镜像"), "{err}");
        assert!(err.contains("eGON.BT0"), "{err}");

        let mut bad_size = image.clone();
        bad_size[EGON_SIZE_OFFSET..EGON_SIZE_OFFSET + 4].copy_from_slice(&(image.len() as u32 + 8192).to_le_bytes());
        reseal_egon(&mut bad_size);
        let (_file, package) = test_package(&bad_size);
        let err = format!("{:#}", BootloaderPlan::build(&package, &bad_size).unwrap_err());
        assert!(err.contains("声明的长度"), "{err}");

        let mut bad_checksum = image.clone();
        bad_checksum[EGON_CHECKSUM_OFFSET] ^= 0xff;
        let (_file, package) = test_package(&bad_checksum);
        let err = format!("{:#}", BootloaderPlan::build(&package, &bad_checksum).unwrap_err());
        assert!(err.contains("校验和"), "{err}");

        let mut not_jal = image.clone();
        not_jal[..4].copy_from_slice(&0x0000_0013u32.to_le_bytes());
        reseal_egon(&mut not_jal);
        let (_file, package) = test_package(&not_jal);
        let err = format!("{:#}", BootloaderPlan::build(&package, &not_jal).unwrap_err());
        assert!(err.contains("不是 JAL"), "{err}");

        // 跳转目标越过镜像末尾。
        let mut bad_jump = image.clone();
        bad_jump[..4].copy_from_slice(&jal_x0(0x8000).to_le_bytes());
        reseal_egon(&mut bad_jump);
        let (_file, package) = test_package(&bad_jump);
        let err = format!("{:#}", BootloaderPlan::build(&package, &bad_jump).unwrap_err());
        assert!(err.contains("JAL 跳转目标"), "{err}");

        // 跳进镜像头（< 0x40）也不行。
        let mut low_jump = image.clone();
        low_jump[..4].copy_from_slice(&jal_x0(0x20).to_le_bytes());
        reseal_egon(&mut low_jump);
        let (_file, package) = test_package(&low_jump);
        let err = format!("{:#}", BootloaderPlan::build(&package, &low_jump).unwrap_err());
        assert!(err.contains("JAL 跳转目标"), "{err}");

        // 太小 / 未按 8192 对齐：结构检查必须早于 USB。
        for (image, needle) in [(vec![0u8; 4096], "最小长度"), (vec![0u8; 8192 + 4096], "对齐")] {
            let (_file, package) = test_package(&image);
            let err = format!("{:#}", BootloaderPlan::build(&package, &image).unwrap_err());
            assert!(err.contains(needle), "{needle}: {err}");
        }
        // 分区容量是最后一道闸：包加载本身也会拦住 bytes > 分区，这里直接测函数本身。
        let err = format!("{:#}", egon_image_valid(&egon_image(8192 * 2), 8192).unwrap_err());
        assert!(err.contains("超过 bootloader 分区容量"), "{err}");
    }

    /// 真实 SDK 101 包的 Bootloader 必须通过宿主端 eGON 校验：
    /// 校验规则一旦与设备侧不一致，这里就会红。
    #[test]
    fn real_sdk_bootloader_passes_egon_check() {
        const REAL_SOC: &str = r"D:\github\luatos-sdk-f101s3\soc_types\F101S3\101\LuatOS-SoC_V1001_F101S3_101.soc";
        if !std::path::Path::new(REAL_SOC).exists() {
            eprintln!("Skipping: {REAL_SOC} not found");
            return;
        }
        let mut archive = SocArchive::open(REAL_SOC).expect("打开真实 101 包");
        let package = F101Package::load(&mut archive).expect("加载真实 101 包");
        let image = package.image_bytes("bootloader", &mut archive).expect("读 bootloader 镜像");
        let plan = BootloaderPlan::build(&package, &image).expect("真实 Bootloader 通过 eGON 校验");
        assert_eq!(plan.len as usize, image.len());
        assert_eq!(plan.offset, 0);
    }

    #[test]
    fn plan_rejects_missing_bootloader_image() {
        let image = bootloader_image();
        // 元数据只有 app 分区：bootloader 分区与镜像都不存在。
        let metadata = serde_json::json!({
            "format": "f101s3-partitioned-soc-v1",
            "firmware_type": 101,
            "chip": {"type": "f101s3"},
            "flash_size": FLASH_SIZE,
            "partitions": {"app": {"offset": 0, "size": BOOTLOADER_SIZE}},
            "images": [{
                "partition": "app",
                "file": "app.img",
                "offset": 0,
                "size": BOOTLOADER_SIZE,
                "bytes": image.len(),
                "sha256": format!("{:x}", Sha256::digest(&image)),
            }],
        });
        let (_file, package) = package_from(&metadata, &[("app.img", &image)]);
        let err = format!("{:#}", BootloaderPlan::build(&package, &image).unwrap_err());
        assert!(err.contains("bootloader"), "{err}");
    }

    #[test]
    fn plan_rejects_erase_range_outside_partition() {
        let image = bootloader_image();
        let (_file, package) = test_package(&image);
        let plan = BootloaderPlan::build(&package, &image).unwrap();
        // 芯片擦除块 64 KiB 比分区（0x10000）大，对齐后仍在分区内；换成 0x20000 就必然越界。
        let err = format!("{:#}", plan.clone().rebase(0x2_0000).unwrap_err());
        assert!(err.contains("越过 bootloader 分区"), "{err}");
        assert!(format!("{:#}", plan.rebase(0).unwrap_err()).contains("擦除块大小为 0"));
    }

    // ─── 烧录流程 ───

    #[test]
    fn program_erases_writes_and_verifies() {
        let image = bootloader_image();
        let (_file, package) = test_package(&image);
        let plan = BootloaderPlan::build(&package, &image).unwrap();
        let mut nor = MemoryNor::new(FLASH_SIZE);
        let (on_progress, log) = collect_progress();
        program_bootloader(&mut nor, &plan, &image, &on_progress, &AtomicBool::new(false)).expect("program");

        assert_eq!(nor.erased, vec![(0, 8192)]);
        assert_eq!(&nor.memory[..image.len()], image.as_slice());
        assert_eq!(nor.memory[image.len()], 0xff, "分区其余部分保持擦除态");
        assert_eq!(nor.written.iter().map(|(_, len)| *len).sum::<usize>(), image.len());
        let progress = log.lock().unwrap();
        assert!(progress.iter().any(|entry| entry.message.contains("擦除完成")));
        assert!(progress.iter().any(|entry| entry.message.contains("写入 Bootloader")));
        assert!(progress.iter().any(|entry| entry.message.contains("校验 Bootloader")));
        assert!(progress.iter().all(|entry| entry.region.as_deref() == Some("bootloader")));
        assert!(progress.windows(2).all(|pair| pair[0].percent <= pair[1].percent), "进度必须单调");
        assert!(progress.last().unwrap().percent <= 100.0);
    }

    #[test]
    fn program_rejects_capacity_mismatch() {
        let image = bootloader_image();
        let (_file, package) = test_package(&image);
        let plan = BootloaderPlan::build(&package, &image).unwrap();
        // 芯片只有 8 MiB，与 SOC 声明的 16 MiB 不符。
        let mut nor = MemoryNor::new(8 * 1024 * 1024);
        let (on_progress, _log) = collect_progress();
        let err = format!("{:#}", program_bootloader(&mut nor, &plan, &image, &on_progress, &AtomicBool::new(false)).unwrap_err());
        assert!(err.contains("容量"), "{err}");
        assert!(err.contains("不匹配"), "{err}");
        assert!(nor.erased.is_empty(), "容量不匹配时不得擦除");
    }

    #[test]
    fn program_detects_readback_mismatch() {
        let image = bootloader_image();
        let (_file, package) = test_package(&image);
        let plan = BootloaderPlan::build(&package, &image).unwrap();
        let mut nor = MemoryNor::new(FLASH_SIZE);
        nor.corrupt = Some(3);
        let (on_progress, _log) = collect_progress();
        let err = format!("{:#}", program_bootloader(&mut nor, &plan, &image, &on_progress, &AtomicBool::new(false)).unwrap_err());
        assert!(err.contains("回读校验失败"), "{err}");
        assert!(err.contains("SHA-256"), "{err}");
    }

    #[test]
    fn program_honours_cancel_flag() {
        let image = bootloader_image();
        let (_file, package) = test_package(&image);
        let plan = BootloaderPlan::build(&package, &image).unwrap();
        let (on_progress, _log) = collect_progress();

        let cancel = AtomicBool::new(true);
        let mut nor = MemoryNor::new(FLASH_SIZE);
        let err = format!("{:#}", program_bootloader(&mut nor, &plan, &image, &on_progress, &cancel).unwrap_err());
        assert!(err.contains("用户取消"), "{err}");
        assert!(nor.erased.is_empty());

        // 擦除后取消：写入阶段必须停下来。
        let cancel = Arc::new(AtomicBool::new(false));
        let mut nor = MemoryNor::new(FLASH_SIZE);
        nor.cancel = Some(cancel.clone());
        let err = format!("{:#}", program_bootloader(&mut nor, &plan, &image, &on_progress, &cancel).unwrap_err());
        assert!(err.contains("用户取消"), "{err}");
        assert_eq!(nor.erased.len(), 1);
        assert!(nor.written.is_empty(), "取消后不得继续写入");
    }

    #[test]
    fn program_rejects_empty_bootloader() {
        let image = bootloader_image();
        let (_file, package) = test_package(&image);
        let mut plan = BootloaderPlan::build(&package, &image).unwrap();
        plan.len = 0;
        let mut nor = MemoryNor::new(FLASH_SIZE);
        let (on_progress, _log) = collect_progress();
        let err = format!("{:#}", program_bootloader(&mut nor, &plan, &image, &on_progress, &AtomicBool::new(false)).unwrap_err());
        assert!(err.contains("不一致"), "{err}");
    }

    #[test]
    fn flash_bootloader_rejects_bad_image_before_touching_usb() {
        let image = bootloader_image();
        let (_file, package) = test_package(&image);
        let (on_progress, _log) = collect_progress();
        let mut corrupted = image.clone();
        corrupted[0] ^= 0xff;
        // 镜像不一致时必须在连接设备之前就失败（此处没有 F101 设备也能报出 SHA-256 错误）。
        let err = format!(
            "{:#}",
            flash_bootloader(&package, &corrupted, None, &on_progress, Arc::new(AtomicBool::new(false))).unwrap_err()
        );
        assert!(err.contains("SHA-256"), "{err}");

        // eGON 结构不对时同样在 USB 之前失败：本机没有 FEL 设备，
        // 一旦进入 USB 路径就会变成「未找到 F101 FEL 设备」。
        let small = vec![0u8; 4096];
        let (_file, package) = test_package(&small);
        let err = format!(
            "{:#}",
            flash_bootloader(&package, &small, None, &on_progress, Arc::new(AtomicBool::new(false))).unwrap_err()
        );
        assert!(err.contains("eGON"), "{err}");
        assert!(!err.contains("FEL"), "eGON 校验必须在打开 USB 之前完成：{err}");
    }

    /// Bootloader 完成时只报普通进度：终态（`done`）由上层 workflow/CLI 拥有，
    /// 提前发 `done:true` 会让中途失败的整包刷机提前显示「完成」。
    #[test]
    fn bootloader_completion_is_plain_progress() {
        let (on_progress, log) = collect_progress();
        report(&on_progress, 100.0, "F101 Bootloader 烧录完成");
        let progress = log.lock().unwrap();
        assert_eq!(progress.len(), 1);
        assert!(!progress[0].done, "终态由 workflow 拥有，这里不能提前 done");
        assert!(progress[0].percent >= 100.0);
        assert_eq!(progress[0].region.as_deref(), Some("bootloader"));
    }

    // ─── 串口加载器能力门槛 ───

    /// 完整 run（S3/S4 一致）只要分区读写；res 维护写不再参与，deflate/NORREAD/RESET 仍可选。
    #[test]
    fn run_capabilities_require_partition_only() {
        let base = HelloInfo {
            protocol_version: 2,
            app_limit: 0x38_0000,
            installed_size: 0,
            capabilities: 0,
        };
        let full = HelloInfo {
            capabilities: 0x1000_00FF,
            ..base
        };
        ensure_run_capabilities(&full).expect("能力齐全");
        assert_eq!(RUN_REQUIRED_CAPABILITIES, uart::CAP_PARTITION);

        let minimal = HelloInfo {
            capabilities: RUN_REQUIRED_CAPABILITIES,
            ..base
        };
        ensure_run_capabilities(&minimal).expect("deflate/NORREAD/RESET 都是可选增强");

        // 只有分区读写、没有 res 维护写：完整 run 依然齐全（S3/S4 统一）。
        let partition_only = HelloInfo {
            capabilities: uart::CAP_PARTITION,
            ..base
        };
        ensure_run_capabilities(&partition_only).expect("run 不再写 res，不要求维护写");

        let without_partition = HelloInfo {
            capabilities: uart::CAP_MAINTENANCE,
            ..base
        };
        let err = format!("{:#}", ensure_run_capabilities(&without_partition).unwrap_err());
        assert!(err.contains("分区读写"), "{err}");
    }
}
