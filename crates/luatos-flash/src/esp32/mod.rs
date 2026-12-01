//! ESP32-C3 和 ESP32-S3 的原生 ROM 下载，支持 UART 与 USB Serial/JTAG 串口。

mod layout;
mod rom;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use luatos_soc::{ChipFamily, SocArchive};

use crate::{FlashProgress, ProgressCallback};
use layout::{Layout, Region};
use rom::Rom;

const SECTOR_SIZE: u32 = 4096;
const WRITE_BLOCK_SIZE: usize = 1024;

/// 读取 SOC 的 ESP-IDF 分区表，返回实际脚本起始地址与容量（字节）。
pub fn script_partition(soc: &str) -> Result<(u32, usize)> {
    let mut archive = SocArchive::open(soc)?;
    Layout::read(&mut archive)?.script_partition()
}

/// 烧录 SOC 内的所有固件镜像，按需以项目脚本镜像替换包内脚本。
pub fn flash_soc_with_overlay(soc: &str, overlay: Option<&[u8]>, port: &str, baud: u32, cancel: Arc<AtomicBool>, progress: &ProgressCallback) -> Result<()> {
    check_cancel(&cancel)?;
    flash_archive(SocArchive::open(soc)?, overlay, port, baud, &cancel, progress)
}

/// 保留 ESP32-C3 专用入口的芯片限制。
pub fn flash_esp32c3_with_overlay(soc: &str, overlay: Option<&[u8]>, port: &str, baud: u32, cancel: Arc<AtomicBool>, progress: &ProgressCallback) -> Result<()> {
    check_cancel(&cancel)?;
    let archive = SocArchive::open(soc)?;
    ensure!(archive.info().family() == ChipFamily::Esp32c3, "SOC 不是 ESP32-C3 固件");
    flash_archive(archive, overlay, port, baud, &cancel, progress)
}

fn flash_archive(mut archive: SocArchive, overlay: Option<&[u8]>, port: &str, baud: u32, cancel: &AtomicBool, progress: &ProgressCallback) -> Result<()> {
    let layout = Layout::read(&mut archive)?;
    let family = layout.family;
    let (flash_size, regions) = layout.full_regions(&mut archive, overlay)?;
    flash_regions(port, baud, family, flash_size, &regions, None, cancel, progress)
}

/// 校验设备分区表与 SOC 匹配后，只写入脚本分区。
pub fn flash_script_data(soc: &str, script: &[u8], port: &str, baud: u32, cancel: Arc<AtomicBool>, progress: &ProgressCallback) -> Result<()> {
    check_cancel(&cancel)?;
    let mut archive = SocArchive::open(soc)?;
    let layout = Layout::read(&mut archive)?;
    let script = layout.script_region(script)?;
    let flash_size = layout.flash_size(&mut archive)?;
    flash_regions(port, baud, layout.family, flash_size, &[script], Some(layout.table()), &cancel, progress)
}

#[allow(clippy::too_many_arguments)]
fn flash_regions(
    port: &str,
    baud: u32,
    family: ChipFamily,
    flash_size: u32,
    regions: &[Region],
    verify_layout: Option<&Region>,
    cancel: &AtomicBool,
    progress: &ProgressCallback,
) -> Result<()> {
    let port = crate::device::normalize_serial_port(Some(port)).context("ESP32 下载需要指定串口")?;
    progress(&FlashProgress::info("Connect", 0.0, "连接 ESP32 ROM 下载器"));
    let mut rom = Rom::connect(port, family, baud, cancel)?;
    if verify_layout.is_none() {
        let (major, minor) = rom.chip_revision().context("读取 ESP32 芯片修订版失败")?;
        layout::verify_chip_revision(family, regions, major, minor)?;
    }
    rom.setup_flash(flash_size)?;
    if let Some(table) = verify_layout {
        progress(&FlashProgress::info("Verify", 0.0, "核对设备上的分区表").with_region(&table.name));
        rom.verify_flash(table.offset, &table.data).context("设备分区表与 SOC 不一致或无法读取，请先整包烧录")?;
    }
    let total: usize = regions.iter().map(|region| region.data.len()).sum();
    let mut sent = 0;
    for region in regions {
        let mut reported = sent;
        progress(&FlashProgress::info("Write", sent as f32 / total as f32 * 100.0, &format!("写入 {} @ 0x{:x}", region.name, region.offset)).with_region(&region.name));
        rom.write_flash(region.offset, &region.data, |bytes| {
            sent += bytes;
            if sent - reported >= 64 * 1024 {
                reported = sent;
                progress(&FlashProgress::info("Write", sent as f32 / total as f32 * 100.0, &format!("写入 {}", region.name)).with_region(&region.name));
            }
        })?;
        progress(&FlashProgress::info("Verify", sent as f32 / total as f32 * 100.0, &format!("校验 {} 的 MD5", region.name)).with_region(&region.name));
        rom.verify_flash(region.offset, &region.data)?;
    }
    check_cancel(cancel)?;
    rom.reset().context("数据已写入并校验，ESP32 自动复位失败，请按 EN 键重启")?;
    progress(&FlashProgress::done_ok("ESP32 下载完成"));
    Ok(())
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "ESP32 下载已取消");
    Ok(())
}
