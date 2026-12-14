use anyhow::Context;
use luatos_flash::f101::{BootloaderChannel, F101Options, F101Report, ResetSource};
use luatos_soc::{ChipFamily, F101Package, SocArchive};

use crate::{
    cmd_log,
    event::{self, MessageLevel},
    keyword,
    reset_args::ResetArgs,
    OutputFormat,
};

#[cfg(test)]
fn script_folders_present(folders: Option<&[String]>) -> bool {
    folders.is_some_and(|dirs| !dirs.is_empty())
}

fn build_script_overlay(script_folders: Option<&[String]>, info: &luatos_soc::SocInfo, family: ChipFamily, luac_debug: u8) -> anyhow::Result<Option<Vec<u8>>> {
    let Some(folders) = script_folders.filter(|dirs| !dirs.is_empty()) else {
        return Ok(None);
    };
    let folder_paths: Vec<std::path::PathBuf> = folders.iter().map(std::path::PathBuf::from).collect();
    let path_refs: Vec<&std::path::Path> = folder_paths.iter().map(|p| p.as_path()).collect();
    let script_data = luatos_flash::script::build_script_image(family, &path_refs, info, luac_debug, &[], false)?;
    if !family.is_esp32() {
        luatos_flash::script::validate_script_image_for_family(family, info, script_data.len())?;
    }
    Ok(Some(script_data))
}

pub(crate) fn tail_log_after_flash(soc: &str, port: &str, timeout_secs: u64, format: &OutputFormat) -> anyhow::Result<()> {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::time::Duration;

    let info = luatos_soc::read_soc_info(soc)?;
    let chip = info.chip.chip_type.as_str();
    let family = info.family();
    let (use_binary_log, is_ec718, resolved_log_baud) = cmd_log::resolve_log_mode(chip, info.log_baud_rate());
    // F101 应用日志按固件包 `user.log_br`（新 SDK 是 6000000）输出：Bootloader 握手是
    // 115200，但启动后要切到应用控制台速率，并且日志是 0xA5 二进制帧与纯文本混合。
    let log_baud = resolved_log_baud;
    let is_rda8910 = family == ChipFamily::Rda8910;

    let log_port: String = if is_ec718 {
        match luatos_flash::ec718::wait_for_log_port(15) {
            Some(p) => p,
            None => port.to_string(),
        }
    } else if is_rda8910 {
        // RDA8910 刷完后重启枚举为运行口，需等待其 log 口重新出现（下载口随后消失）
        match luatos_flash::rda8910::wait_for_rda8910_log_port(15) {
            Some(p) => p,
            None => port.to_string(),
        }
    } else {
        port.to_string()
    };

    event::emit_message(
        format,
        "flash.run",
        MessageLevel::Info,
        format!("刷机完成，继续监听日志 {timeout_secs}s: {log_port} @ {log_baud}"),
    )?;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_timer = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(timeout_secs));
        stop_timer.store(true, Ordering::Relaxed);
    });

    if use_binary_log {
        let decoder = std::sync::Mutex::new(if is_ec718 { None } else { Some(luatos_log::SocLogDecoder::new()) });
        let ec718_decoder = std::sync::Mutex::new(if is_ec718 { Some(luatos_log::Ec718LogDecoder::new()) } else { None });
        let fmt = *format;
        let init_data = Some(luatos_flash::ec718::build_log_probe());
        luatos_serial::stream_binary(
            &log_port,
            log_baud,
            stop,
            Box::new(move |data| {
                if let Ok(mut dec) = decoder.lock() {
                    if let Some(ref mut soc_dec) = *dec {
                        for frame in soc_dec.feed_frames(data) {
                            if let luatos_log::SocFrame::Log(entry, _) = frame {
                                let _ = event::emit_log_entry(&fmt, "flash.run.tail", &entry);
                            }
                        }
                    }
                }
                if let Ok(mut dec) = ec718_decoder.lock() {
                    if let Some(ref mut ec_dec) = *dec {
                        for entry in ec_dec.feed(data) {
                            let _ = event::emit_log_entry(&fmt, "flash.run.tail", &entry);
                        }
                    }
                }
            }),
            init_data.as_deref(),
            is_ec718,
        )?;
    } else if is_rda8910 {
        // RDA8910：x.6 soc_log 口为二进制 host trace，需 DTR/RTS 拉高才有数据流 + 行提取
        let rda_decoder = std::sync::Mutex::new(luatos_log::Rda8910LogDecoder::new());
        let fmt = *format;
        luatos_serial::stream_binary(
            &log_port,
            log_baud,
            stop,
            Box::new(move |data| {
                if let Ok(mut dec) = rda_decoder.lock() {
                    for entry in dec.feed(data) {
                        let _ = event::emit_log_entry(&fmt, "flash.run.tail", &entry);
                    }
                }
            }),
            None,
            true, // RDA8910 log 口需要 DTR/RTS 拉高
        )?;
    } else {
        let fmt = *format;
        cmd_log::stream_mixed_logs(&log_port, log_baud, stop, None, move |entry| {
            let _ = event::emit_log_entry(&fmt, "flash.run.tail", &entry);
        })?;
    }

    Ok(())
}

fn esp32_port(port: &str) -> anyhow::Result<&str> {
    luatos_flash::device::normalize_serial_port(Some(port)).context("ESP32 烧录需要通过 --port 指定串口（如 COM6 或 /dev/ttyACM0）")
}

/// cmd_flash_run / cmd_flash_partition 支持刷机的芯片族（作为分发 match 的前置校验）。
/// 每个已知芯片族都必须在此有明确归属，避免新增族时静默落入 Unsupported 分支。
fn family_flash_supported(family: ChipFamily) -> bool {
    matches!(
        family,
        ChipFamily::Bk72xx | ChipFamily::Xt804 | ChipFamily::Ccm4211 | ChipFamily::Ec718 | ChipFamily::Rda8910 | ChipFamily::Esp32c3 | ChipFamily::Esp32s3 | ChipFamily::F101
    )
}

// ─── F101（先 UART、必要时 FEL 修 Bootloader，全部编排在 luatos_flash::f101::workflow） ───

/// F101 硬件前校验：选项（端口/速率/通道/FEL 选择器/RTS 脉宽）先校验，再打开 .soc 并加载固件包。
///
/// 顺序固定为「参数 → 包 → 硬件」，任何配置或包错误都在打开串口之前报出。
fn f101_prepare(soc: &str, port: &str, reset: &ResetArgs, baud: Option<u32>) -> anyhow::Result<(F101Package, SocArchive, F101Options)> {
    // 参数校验仍早于读包：RTS/控制器互斥、非法速率、同口等配置错误不该先解析归档。
    let options = match baud {
        Some(baud) => reset.f101_options(port).with_baud(baud),
        None => reset.f101_options(port),
    };
    options.validate().context("F101 参数校验失败")?;
    let mut archive = SocArchive::open(soc).context("打开 F101 .soc 失败")?;
    let package = F101Package::load(&mut archive).context("加载 F101 固件包失败")?;
    // 传输速率默认取固件包的 download.force_br（新 SDK 是 6000000）；握手速率仍由
    // --loader-baud 决定（旧 Bootloader 115200，新 Bootloader 6000000）。
    let options = match baud {
        Some(_) => options,
        None => options.with_baud(package.transfer_baud()),
    };
    options.validate().context("F101 参数校验失败")?;
    Ok((package, archive, options))
}

/// F101 脚本镜像：`--script` 是完整替换，只从用户目录构建 LuaDB（按 `info.json` 的 `script` 段
/// 编译，当前是 64 位 luac），不读取包内 `script.bin`（新 SDK 的 101 包不带这个文件）；
/// 没有 `--script` 时返回 `None`，由 workflow 决定写包内镜像还是跳过脚本分区。
fn f101_script_overlay(package: &F101Package, script_folders: Option<&[String]>, luac_debug: u8) -> anyhow::Result<Option<Vec<u8>>> {
    let Some(folders) = script_folders.filter(|dirs| !dirs.is_empty()) else {
        return Ok(None);
    };
    let partition = package.partition("script").context("F101 SOC 缺少 script 分区")?;
    let dirs: Vec<std::path::PathBuf> = folders.iter().map(std::path::PathBuf::from).collect();
    let refs: Vec<&std::path::Path> = dirs.iter().map(|path| path.as_path()).collect();
    // 编译参数取 `info.json` 的 `script` 段（VM 位数、是否 luac）：SDK 就是按这段声明让刷机工具
    // 现场合成 script.bin。101 不做 BK CRC；--luac-debug 按构建器语义控制调试信息。
    let vm = package.script_vm();
    let image = luatos_luadb::build::build_script_image(&refs, vm.use_luac, vm.bitw, false, luac_debug)?;
    // 容量按包内 script 分区判定；F101 写入粒度是 1 字节。
    luatos_flash::ensure_image_fits(image.len(), u64::from(partition.size), 1)?;
    Ok(Some(image))
}

/// F101 littlefs 镜像：块大小 4096，容量取包内 littlefs 分区。
fn f101_littlefs_image(package: &F101Package, folders: &[String]) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(!folders.is_empty(), "F101 flash-fs 至少需要一个 --script 文件系统目录");
    let partition = package.partition("littlefs").context("F101 SOC 缺少 littlefs 分区")?;
    let size = usize::try_from(partition.size).context("F101 littlefs 分区容量超出 32 位")?;
    let dirs: Vec<std::path::PathBuf> = folders.iter().map(std::path::PathBuf::from).collect();
    let refs: Vec<&std::path::Path> = dirs.iter().map(|path| path.as_path()).collect();
    let image = luatos_luadb::build::build_littlefs_image_from_dirs(&refs, size, 4096)?;
    anyhow::ensure!(image.len() == size, "LittleFS 镜像 {} 字节与 F101 littlefs 分区 {} 字节不一致", image.len(), size);
    Ok(image)
}

/// F101 报告输出：文本摘要与 JSON/JSONL 共用同一份实测证据。
pub(crate) fn f101_emit_report(format: &OutputFormat, command: &str, result: &str, report: &F101Report) -> anyhow::Result<()> {
    match format {
        OutputFormat::Text => {
            println!("F101 {} 完成", report.operation);
            println!("  目标串口: {}", if report.port.is_empty() { "<未使用>" } else { report.port.as_str() });
            if report.port.is_empty() {
                println!("  传输速率: <不适用>（只走 USB FEL）");
            } else {
                println!("  传输速率: {}", report.baud);
            }
            match &report.control_port {
                Some(control) => println!("  控制器:   {control}（CH{} EN / CH{} FEL）", report.en_channel, report.fel_channel),
                // RTS 复位没有控制器：复位由目标串口自己完成，必须单独说明，不能提示人工复位/进 FEL。
                None => match report.rts_reset_ms {
                    Some(ms) => {
                        println!("  控制器:   <无>");
                        println!("  复位:     目标串口 RTS（脉宽 {ms} ms）");
                    }
                    None => println!(
                        "  控制器:   <无，按提示人工复位/进入 FEL>（默认 CH{} EN / CH{} FEL）",
                        report.en_channel, report.fel_channel
                    ),
                },
            }
            if let Some(source) = &report.source_id {
                println!("  source_id: {source}");
            }
            if let Some(fel) = &report.fel {
                println!(
                    "  FEL:      chip 0x{:08X} / BROM 0x{:08X} / 协议 {} / 入口 {} / 读回校验 {}",
                    fel.chip_id,
                    fel.firmware,
                    fel.protocol,
                    fel.entered_by,
                    if fel.readback_verified { "通过" } else { "未确认" }
                );
            }
            // Bootloader 有两个通道：以 update 记录为准，旧的 bootloader_updated 只覆盖 FEL，
            // 单看它会把 UART 维护写的成功误报成「未改动」。
            match &report.bootloader_update {
                Some(update) => {
                    println!(
                        "  Bootloader: 经 {}（{}，读回校验{}）",
                        match update.channel {
                            BootloaderChannel::Uart => "UART 维护写更新",
                            BootloaderChannel::Fel => "USB FEL 更新",
                        },
                        update.reason,
                        if update.readback_verified { "通过" } else { "未确认" }
                    );
                }
                // 未改动只有一种来源：握手成功且加载器能力、分区布局都与固件包一致。
                None => println!("  Bootloader: 未改动（加载器能力与分区布局均与固件包一致，无需更新）"),
            }
            for write in &report.writes {
                println!(
                    "  写入:     {} {} 字节 crc32=0x{:08X}（{}, {}, 读回{}）",
                    write.partition,
                    write.image_bytes,
                    write.image_crc32,
                    write.codec,
                    if write.custom { "自定义镜像" } else { "包内镜像" },
                    if write.readback_verified { "通过" } else { "未确认" }
                );
            }
            for erase in &report.erases {
                println!(
                    "  擦除:     {} {} 字节（首扇区读回{}）",
                    erase.partition,
                    erase.erased_bytes,
                    if erase.readback_verified { "通过" } else { "未确认" }
                );
            }
            if let Some(boot) = &report.boot {
                let reset = match boot.reset {
                    ResetSource::Device => "设备 RESET",
                    ResetSource::Rts => "目标串口 RTS",
                    ResetSource::Controller => "控制器 EN",
                    ResetSource::Manual => "人工复位",
                    ResetSource::Automatic => "COMMIT 后自动启动（RESET 未成功）",
                };
                println!(
                    "  启动:     source={} + 就绪={}（F101_CSDK_READY/F101_UART_READY 或 LuatOS@ 版本行；复位来源 {reset}）",
                    boot.boot_source, boot.ready
                );
            }
            if !report.cleanup.errors.is_empty() {
                println!("  清理:     {} 项未确认：{}", report.cleanup.errors.len(), report.cleanup.errors.join("; "));
            }
        }
        OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(format, command, result, report)?,
    }
    Ok(())
}

/// F101 全量刷机：bootloader/app 整包镜像 + 可选自定义 script 完整镜像。
///
/// `script_overlay` 是调用方（`trun`）已经构建好的完整镜像；为 `None` 时若给了
/// `script_folders` 就从用户目录构建完整脚本镜像（完整替换）。两者都没有时，旧包写包内
/// `script.bin`，新 SDK 的包（不含脚本）跳过脚本分区，保持设备上已有的脚本。
#[allow(clippy::too_many_arguments)]
fn f101_flash_run(
    soc: &str,
    port: &str,
    baud: Option<u32>,
    script_folders: Option<&[String]>,
    script_overlay: Option<&[u8]>,
    luac_debug: u8,
    step: u8,
    format: &OutputFormat,
    reset: &ResetArgs,
    tail_log_secs: u64,
) -> anyhow::Result<()> {
    let command = "flash.run";
    let (package, mut archive, options) = f101_prepare(soc, port, reset, baud)?;
    let overlay = match script_overlay {
        Some(bytes) => Some(bytes.to_vec()),
        None => f101_script_overlay(&package, script_folders, luac_debug)?,
    };
    if overlay.is_some() {
        event::emit_message(format, command, MessageLevel::Info, "Applying script overlay...")?;
    } else if package.image("script").is_none() {
        // 新 SDK 的 101 包不含脚本：run 只写 bootloader/app，别把设备上的脚本擦掉。
        event::emit_message(
            format,
            command,
            MessageLevel::Info,
            "F101 固件包不含脚本镜像：本次只写 bootloader/app，script 分区保持设备现状；需要脚本请用 --script <Lua 目录>",
        )?;
    }

    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    event::install_cancel_handler(format, command, &cancel);
    let on_progress = make_progress_callback(format, command, step);
    let report = match overlay.as_deref() {
        Some(bytes) => luatos_flash::f101::run_with_script(&package, &mut archive, bytes, &options, &on_progress, cancel)?,
        None => luatos_flash::f101::run(&package, &mut archive, &options, &on_progress, cancel)?,
    };
    f101_emit_report(format, command, "ok", &report)?;

    if tail_log_secs > 0 {
        tail_log_after_flash(soc, port, tail_log_secs, format)?;
    }
    Ok(())
}

/// F101 分区操作：script / flash-fs / clear-fs / clear-kv 全部走 workflow。
#[allow(clippy::too_many_arguments)]
fn f101_flash_partition(
    op: &str,
    soc: &str,
    port: &str,
    script_folders: Option<&[String]>,
    luac_debug: u8,
    step: u8,
    format: &OutputFormat,
    reset: &ResetArgs,
) -> anyhow::Result<()> {
    let command = format!("flash.{op}");
    // 参数 → 包 → 硬件：任何配置/包错误都先于打开串口报出。
    anyhow::ensure!(
        matches!(op, "script" | "flash-fs" | "clear-fs" | "clear-kv"),
        "F101 不支持 '{op}'：可用 flash script / flash-fs / clear-fs / clear-kv；flash-res、flash test、raw、dump 不支持，FOTA 请用 fota build 生成升级包"
    );
    let options = reset.f101_options(port);
    options.validate().context("F101 参数校验失败")?;
    let mut archive = SocArchive::open(soc).context("打开 F101 .soc 失败")?;
    let package = F101Package::load(&mut archive).context("加载 F101 固件包失败")?;
    // 分区命令没有 --baud：传输速率取固件包的 download.force_br，握手速率取 --loader-baud。
    let options = options.with_baud(package.transfer_baud());
    options.validate().context("F101 参数校验失败")?;

    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    event::install_cancel_handler(format, &command, &cancel);
    let on_progress = make_progress_callback(format, command.clone(), step);

    let report = match op {
        "script" => {
            let overlay = f101_script_overlay(&package, script_folders, luac_debug)?;
            luatos_flash::f101::script(&package, &mut archive, overlay.as_deref(), &options, &on_progress, cancel)?
        }
        "clear-fs" => luatos_flash::f101::erase_partition(&package, &mut archive, &["littlefs"], &options, &on_progress, cancel)?,
        "clear-kv" => luatos_flash::f101::erase_partition(&package, &mut archive, &["kv"], &options, &on_progress, cancel)?,
        "flash-fs" => {
            let folders = script_folders.context("F101 flash-fs 需要 --script <文件系统目录>")?;
            let image = f101_littlefs_image(&package, folders)?;
            luatos_flash::f101::write_partition(&package, &mut archive, "littlefs", Some(&image), &options, &on_progress, cancel)?
        }
        other => unreachable!("F101 只支持 script/flash-fs/clear-fs/clear-kv，收到 {other}"),
    };
    f101_emit_report(format, &command, "ok", &report)?;
    Ok(())
}

/// F101 预编译脚本镜像（`--bin`）：完整自定义镜像，不与包内条目合并。
fn f101_flash_script_data(
    soc: &str,
    port: &str,
    script_data: &[u8],
    on_progress: &luatos_flash::ProgressCallback,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    reset: &ResetArgs,
) -> anyhow::Result<()> {
    let (package, mut archive, options) = f101_prepare(soc, port, reset, None)?;
    luatos_flash::f101::script(&package, &mut archive, Some(script_data), &options, on_progress, cancel)?;
    Ok(())
}

/// F101 只更新 Bootloader：给了 `--port` 就先走 UART 维护写，失败降级 FEL；
/// 省略 `--port` 时只能走 USB FEL。
pub fn cmd_flash_bootloader(soc: &str, port: Option<&str>, step: u8, format: &OutputFormat, reset: &ResetArgs) -> anyhow::Result<()> {
    let command = "flash.bootloader";
    // 参数校验先于读包：RTS 与控制器互斥、通道/速率/FEL 选择器的错误都在碰硬件之前报出。
    //
    // 有 `--port` 时用 `validate()`（要求目标串口非空），省略时才用 `validate_bootloader_only()`
    // （允许空端口）。这个不一致是有意的：给了空的 `--port ""` 就是写错了参数，报「未指定
    // F101 目标串口」比静默丢掉这条口、悄悄改走 FEL 更安全；库那边仍保留允许空端口的语义，
    // 给 `validate_bootloader_only` 加豁免时不要以为 CLI 也会接受空端口。
    let options = match port {
        Some(port) => {
            log::info!("F101 bootloader：先在 {port} 上尝试 UART 维护写，失败降级 FEL");
            let options = reset.f101_options(port);
            options.validate().context("F101 参数校验失败")?;
            options
        }
        None => {
            log::info!("F101 bootloader：未给 --port，只走 USB FEL");
            let options = reset.f101_bootloader_options();
            options.validate_bootloader_only().context("F101 Bootloader 参数校验失败")?;
            options
        }
    };
    let info = luatos_soc::read_soc_info(soc)?;
    anyhow::ensure!(
        info.family() == ChipFamily::F101,
        "flash bootloader 目前只支持 F101（当前芯片: {}）；其他芯片请使用 flash run",
        info.chip.chip_type
    );
    let mut archive = SocArchive::open(soc).context("打开 F101 .soc 失败")?;
    let package = F101Package::load(&mut archive).context("加载 F101 固件包失败")?;
    package.require_image("bootloader").context("F101 固件包缺少 bootloader 镜像")?;
    // 握手后按包内 force_br 传输；Bootloader 更新完成后的回连速率由包内 bootloader_br 决定。
    // 选项已经在读包之前校验过一次，这里只把传输速率换成固件包声明的值。
    let options = options.with_baud(package.transfer_baud());
    match port {
        Some(_) => {
            options.validate().context("F101 参数校验失败")?;
        }
        None => {
            options.validate_bootloader_only().context("F101 Bootloader 参数校验失败")?;
        }
    }

    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    event::install_cancel_handler(format, command, &cancel);
    let on_progress = make_progress_callback(format, command, step);
    let report = luatos_flash::f101::bootloader_only(&package, &mut archive, &options, &on_progress, cancel)?;
    f101_emit_report(format, command, "ok", &report)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_flash_run(
    soc: &str,
    port: &str,
    baud: Option<u32>,
    script_folders: Option<&[String]>,
    luac_debug: u8,
    step: u8,
    format: &OutputFormat,
    reset: &ResetArgs,
    tail_log_secs: u64,
) -> anyhow::Result<()> {
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let on_progress = make_progress_callback(format, "flash.run", step);

    if std::path::Path::new(soc).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("binpkg")) {
        anyhow::ensure!(
            script_folders.is_none_or(|folders| folders.is_empty()),
            "裸 binpkg 不支持 --script；请使用 SOC 固件烧录 Lua 脚本"
        );
        anyhow::ensure!(tail_log_secs == 0, "AT binpkg 不支持 --tail-log-secs，请通过 AT 口检查运行状态");
        anyhow::ensure!(baud.is_none() && !reset.rts_reset, "裸 binpkg 使用自动 USB 下载配置，不支持 --baud 或 --rts-reset");
        luatos_flash::ec718::flash_binpkg(soc, port, &on_progress, cancel)?;
        if matches!(format, OutputFormat::Text) {
            println!("EC716S binpkg 烧录完成。");
        }
        return event::emit_result(format, "flash.run", "ok", serde_json::json!({"chip":"ec716s", "firmware_format":"binpkg"}));
    }

    let info = luatos_soc::read_soc_info(soc)?;
    let family = info.family();
    if family == ChipFamily::F101 {
        return f101_flash_run(soc, port, baud, script_folders, None, luac_debug, step, format, reset, tail_log_secs);
    }
    if family == ChipFamily::D126 {
        let overlay = match script_folders.filter(|folders| !folders.is_empty()) {
            Some(folders) => Some(build_d126_script_overlay(soc, &info, folders, luac_debug)?),
            None => None,
        };
        return cmd_flash_run_with_script(soc, port, baud, overlay.as_deref(), step, format, reset, tail_log_secs);
    }
    if !family_flash_supported(family) {
        anyhow::bail!(
            "Unsupported chip type: {}. Supported: bk72xx, air6208, air101, air1601, air1602, air1603, air1604, ec7xx, uis8910, d126, esp32c3, esp32s3, f101s3/f101s4",
            info.chip.chip_type
        );
    }
    let port = if family.is_esp32() {
        esp32_port(port)?
    } else {
        anyhow::ensure!(!port.is_empty(), "请通过 --port 指定串口（如 COM6）");
        port
    };

    let overlay = build_script_overlay(script_folders, &info, family, luac_debug)?;
    cmd_flash_run_with_script(soc, port, baud, overlay.as_deref(), step, format, reset, tail_log_secs)
}

/// D126 脚本分区烧录：从 .soc 取出 `script.bin`，可选合并新的应用脚本。
fn flash_d126_scripts_from_soc(
    soc: &str,
    info: &luatos_soc::SocInfo,
    selector: &str,
    script_folders: Option<&[String]>,
    luac_debug: u8,
    on_progress: &luatos_flash::ProgressCallback,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<()> {
    let data = match script_folders.filter(|folders| !folders.is_empty()) {
        Some(folders) => build_d126_script_overlay(soc, info, folders, luac_debug)?,
        None => {
            let mut archive = luatos_soc::SocArchive::open(soc)?;
            let script_file = archive.info().script.file.clone();
            archive.read(&script_file).with_context(|| format!(".soc 中找不到脚本镜像 {script_file}"))?
        }
    };
    cmd_flash_script_data(soc, selector, &data, on_progress, cancel, &ResetArgs::default())
}

/// 以 .soc 内的 `script.bin` 为基准，合并用户脚本目录（保留 corelib）。
fn build_d126_script_overlay(soc: &str, info: &luatos_soc::SocInfo, script_folders: &[String], luac_debug: u8) -> anyhow::Result<Vec<u8>> {
    let mut archive = luatos_soc::SocArchive::open(soc)?;
    let script_file = archive.info().script.file.clone();
    let base = archive.read(&script_file).with_context(|| format!(".soc 中找不到脚本镜像 {script_file}"))?;
    let partition_kb = info
        .rom
        .fs
        .as_ref()
        .and_then(|fs| fs.script.as_ref())
        .and_then(|script| script.size)
        .context("SOC 缺少脚本分区容量 rom.fs.script.size")?;
    let partition_size = usize::try_from(partition_kb).ok().and_then(|kb| kb.checked_mul(1024)).context("脚本分区容量溢出")?;
    let dirs: Vec<std::path::PathBuf> = script_folders.iter().map(std::path::PathBuf::from).collect();
    let refs: Vec<&std::path::Path> = dirs.iter().map(|path| path.as_path()).collect();
    luatos_flash::script::merge_d126_scripts(&base, &refs, partition_size, luac_debug)
}

/// D126 分区容量（字节）。
fn d126_partition_size(info: &luatos_soc::SocInfo, partition: &str) -> anyhow::Result<usize> {
    let fs = info.rom.fs.as_ref().context("SOC 缺少 rom.fs")?;
    let part = match partition {
        "data" => fs.filesystem.as_ref(),
        "fskv" => fs.kv.as_ref(),
        _ => None,
    }
    .with_context(|| format!("SOC 缺少 {partition} 分区信息"))?;
    let kb = part.size.with_context(|| format!("SOC 缺少 {partition} 分区容量"))?;
    usize::try_from(kb).ok().and_then(|kb| kb.checked_mul(1024)).context("分区容量溢出")
}

/// 从 .soc 读取 AIC 镜像，用作 Boot ROM 阶段的 updater 引导。
fn read_d126_bootstrap(soc: &str) -> anyhow::Result<Vec<u8>> {
    let mut archive = luatos_soc::SocArchive::open(soc)?;
    let rom_file = archive.info().rom.file.clone();
    archive.read(&rom_file).with_context(|| format!(".soc 中找不到固件镜像 {rom_file}"))
}

/// D126 写命名分区：`.soc` 只用于 Boot ROM 阶段自举。
fn flash_d126_partition_bytes(
    soc: &str,
    partition: &str,
    data: &[u8],
    selector: &str,
    on_progress: &luatos_flash::ProgressCallback,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<()> {
    let bootstrap = read_d126_bootstrap(soc)?;
    let selector = (!selector.trim().is_empty()).then_some(selector);
    luatos_flash::d126::flash_partition_data(partition, data, Some(&bootstrap), selector, on_progress, cancel)
}

/// D126 清除运行期分区：整体写入 0xFF，下次挂载时自动格式化。
fn flash_d126_clear_partition(
    soc: &str,
    info: &luatos_soc::SocInfo,
    partition: &str,
    selector: &str,
    on_progress: &luatos_flash::ProgressCallback,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<()> {
    let size = d126_partition_size(info, partition)?;
    let erased = vec![0xFFu8; size];
    flash_d126_partition_bytes(soc, partition, &erased, selector, on_progress, cancel)
}

/// D126 构建并烧录 LittleFS（`data` 分区，块大小 4 KiB）。
fn flash_d126_filesystem(
    soc: &str,
    info: &luatos_soc::SocInfo,
    source: &str,
    selector: &str,
    on_progress: &luatos_flash::ProgressCallback,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<()> {
    let size = d126_partition_size(info, "data")?;
    let image = luatos_luadb::build::build_littlefs_image(std::path::Path::new(source), size, 4096)?;
    anyhow::ensure!(image.len() == size, "LittleFS 镜像 {} 字节与 data 分区 {} 字节不一致", image.len(), size);
    flash_d126_partition_bytes(soc, "data", &image, selector, on_progress, cancel)
}

/// D126 全量烧录：从 .soc 取出 AIC 镜像，走 USB 升级协议。
fn flash_d126_soc(
    soc: &str,
    selector: &str,
    script_overlay: Option<&[u8]>,
    on_progress: &luatos_flash::ProgressCallback,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<()> {
    let image = read_d126_bootstrap(soc)?;
    let selector = (!selector.trim().is_empty()).then_some(selector);
    luatos_flash::d126::flash_image(&image, selector, script_overlay, on_progress, cancel)
}

/// 全量刷机核心：脚本镜像已由调用方在内存中构建好。
///
/// `script_overlay` 为 `None` 时只刷固件；`Some` 时按芯片族覆盖/追加脚本分区。
/// 该入口不创建/读取任何脚本目录，供 `trun` 等调用方直接传入内存字节。
#[allow(clippy::too_many_arguments)]
pub fn cmd_flash_run_with_script(
    soc: &str,
    port: &str,
    baud: Option<u32>,
    script_overlay: Option<&[u8]>,
    step: u8,
    format: &OutputFormat,
    reset: &ResetArgs,
    tail_log_secs: u64,
) -> anyhow::Result<()> {
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    // Set up Ctrl+C handler (容错: trun 流程下, trun 已经注册过, 第二次注册返回
    // Error::MultipleHandlers, 这里静默忽略。单独调用 cmd_flash run 时,
    // 这是首次注册, 正常生效。)
    event::install_cancel_handler(format, "flash.run", &cancel);
    let on_progress = make_progress_callback(format, "flash.run", step);

    let info = luatos_soc::read_soc_info(soc)?;
    let family = info.family();
    if family == ChipFamily::F101 {
        // F101 的 overlay 是完整脚本镜像（不读取、不合并包内脚本），直接交给 workflow。
        return f101_flash_run(soc, port, baud, None, script_overlay, luatos_luadb::LUAC_DEBUG_ALL, step, format, reset, tail_log_secs);
    }
    if family == ChipFamily::D126 {
        anyhow::ensure!(baud.is_none(), "Air8609W USB 烧录不支持 --baud");
        anyhow::ensure!(!reset.rts_reset, "Air8609W USB 烧录不支持 --rts-reset");
        anyhow::ensure!(tail_log_secs == 0, "Air8609W 的日志走独立 UART，暂不支持 --tail-log-secs");
        flash_d126_soc(soc, port, script_overlay, &on_progress, cancel)?;
        return match format {
            OutputFormat::Text => {
                println!("Air8609W 烧录完成。");
                Ok(())
            }
            OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(format, "flash.run", "ok", serde_json::json!({ "chip": "d126" })),
        };
    }
    if !family_flash_supported(family) {
        anyhow::bail!(
            "Unsupported chip type: {}. Supported: bk72xx, air6208, air101, air1601, air1602, air1603, air1604, ec7xx, uis8910, d126, esp32c3, esp32s3, f101s3/f101s4",
            info.chip.chip_type
        );
    }

    let port = if family.is_esp32() {
        anyhow::ensure!(!reset.rts_reset, "ESP32 由烧录协议控制复位，无需 --rts-reset");
        esp32_port(port)?
    } else {
        port
    };

    if script_overlay.is_some() {
        event::emit_message(format, "flash.run", MessageLevel::Info, "Applying script overlay...")?;
    }
    if let Some(overlay) = script_overlay.filter(|_| !family.is_esp32()) {
        // 全量刷机前校验；XT804 必须在擦除固件前发现脚本超限。
        luatos_flash::script::validate_script_image_for_family(family, &info, overlay.len())?;
    }

    match family {
        ChipFamily::Bk72xx => {
            let lines = luatos_flash::bk7258::flash_bk7258_with_overlay(soc, script_overlay, port, baud, cancel, on_progress, true, None)?;
            match format {
                OutputFormat::Text => {
                    if !lines.is_empty() {
                        println!("\n--- Boot Log ({} lines) ---", lines.len());
                        for line in &lines {
                            println!("{line}");
                        }
                    }
                }
                OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(format, "flash.run", "ok", serde_json::json!({ "boot_log": lines }))?,
            }
        }
        ChipFamily::Xt804 => {
            reset.execute(port)?;
            let on_progress_flash = make_progress_callback(format, "flash.run", step);
            let cancel_for_script = cancel.clone();
            luatos_flash::xt804::flash_xt804(soc, port, on_progress_flash, cancel)?;
            if let Some(overlay) = script_overlay {
                let on_progress_script = make_progress_callback(format, "flash.run", step);
                luatos_flash::xt804::flash_script_data(soc, port, overlay, &on_progress_script, cancel_for_script)?;
            }
            match format {
                OutputFormat::Text => {
                    println!("XT804 flash completed successfully.");
                }
                OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(format, "flash.run", "ok", serde_json::json!({ "chip": family.name() }))?,
            }
        }
        ChipFamily::Ccm4211 => {
            luatos_flash::ccm4211::flash_ccm4211(soc, port, &on_progress, cancel, script_overlay)?;
            match format {
                OutputFormat::Text => {
                    println!("CCM4211 flash completed successfully.");
                }
                OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(format, "flash.run", "ok", serde_json::json!({ "chip": family.name() }))?,
            }
        }
        ChipFamily::Ec718 => {
            // EC718 series: auto-detect boot mode, reboot if needed
            let boot_port = luatos_flash::ec718::auto_enter_boot_mode(Some(port), &on_progress)?;
            luatos_flash::ec718::flash_ec718(soc, &boot_port, &on_progress, cancel, script_overlay)?;
            let chip_name = if matches!(info.chip.chip_type.to_ascii_lowercase().as_str(), "ec618" | "air780e" | "air780eg") {
                "ec618"
            } else if matches!(info.chip.chip_type.to_ascii_lowercase().as_str(), "ec716s" | "air780el" | "air780et") {
                "ec716s"
            } else {
                family.name()
            };
            match format {
                OutputFormat::Text => {
                    let display_name = match chip_name {
                        "ec618" => "EC618",
                        "ec716s" => "EC716S",
                        _ => "EC718",
                    };
                    println!("{display_name} flash completed successfully.");
                }
                OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(format, "flash.run", "ok", serde_json::json!({ "chip": chip_name }))?,
            }
        }
        ChipFamily::Rda8910 => {
            // --port auto 支持：自动探测下载口（SPRD U2S Diag, VID 0525:PID a4a7）
            // --script 覆盖：全量刷机时把用户脚本写入 LUA 分区（与 EC718/CCM4211 行为一致）
            let boot_port = luatos_flash::rda8910::auto_enter_boot_mode(Some(port), &on_progress)?;
            luatos_flash::rda8910::flash_rda8910(soc, &boot_port, &on_progress, cancel, script_overlay)?;
            match format {
                OutputFormat::Text => {
                    println!("RDA8910 flash completed successfully.");
                }
                OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(format, "flash.run", "ok", serde_json::json!({ "chip": family.name() }))?,
            }
        }
        ChipFamily::Esp32c3 | ChipFamily::Esp32s3 => {
            luatos_flash::esp32::flash_soc_with_overlay(soc, script_overlay, port, baud.unwrap_or_else(|| info.flash_baud_rate()), cancel, &on_progress)?;
            match format {
                OutputFormat::Text => println!("{family} 烧录完成。"),
                OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(format, "flash.run", "ok", serde_json::json!({ "chip": family.name() }))?,
            }
        }
        // family_flash_supported 已在上方校验，其余族不可能到达这里
        ChipFamily::Unknown | ChipFamily::Air6201 | ChipFamily::D126 | ChipFamily::F101 => unreachable!("family_flash_supported 已校验芯片族"),
    }

    if tail_log_secs > 0 {
        tail_log_after_flash(soc, port, tail_log_secs, format)?;
    }

    Ok(())
}

/// 进度去重闸门：同一 `(percent, stage, message)` 的重复事件不再输出。
///
/// 只比 `(percent, stage)` 会把同一百分比下的**不同提示**吞掉（`stage` 恒为 `F101`）：
/// 例如「更新 Bootloader」之后的「请按住 FEL 触点」从来没被显示出来。
struct ProgressGate {
    step: f32,
    last: (f32, String, String),
}

impl ProgressGate {
    fn new(step: u8) -> Self {
        Self {
            step: step as f32,
            last: (f32::NEG_INFINITY, String::new(), String::new()),
        }
    }

    /// 完成/错误始终输出；否则阶段、**消息文本**或步进之一有变化才输出。
    ///
    /// 传输阶段每 tick 百分比都在变，只看步进不会因为带上消息而多打印。
    fn accept(&mut self, progress: &luatos_flash::FlashProgress) -> bool {
        if progress.done || progress.error {
            return true;
        }
        let (last_pct, last_stage, last_message) = &mut self.last;
        let changed = progress.stage != *last_stage || progress.message != *last_message || (progress.percent - *last_pct).abs() >= self.step;
        if changed {
            *last_pct = progress.percent;
            *last_stage = progress.stage.clone();
            *last_message = progress.message.clone();
        }
        changed
    }
}

pub fn make_progress_callback(format: &OutputFormat, command: impl Into<String>, step: u8) -> luatos_flash::ProgressCallback {
    let format_clone = *format;
    let command = command.into();
    let gate = std::sync::Mutex::new(ProgressGate::new(step));
    Box::new(move |p| {
        if !gate.lock().unwrap().accept(p) {
            return;
        }
        if let Err(e) = event::emit_flash_progress(&format_clone, &command, p) {
            log::warn!("输出进度事件失败: {e}");
        }
    })
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_flash_partition(
    op: &str,
    soc: &str,
    port: &str,
    script_folders: Option<&[String]>,
    luac_debug: u8,
    step: u8,
    format: &OutputFormat,
    reset: &ResetArgs,
) -> anyhow::Result<()> {
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let command = format!("flash.{op}");
    event::install_cancel_handler(format, &command, &cancel);

    let on_progress = make_progress_callback(format, command.clone(), step);

    // Detect chip type
    let info = luatos_soc::read_soc_info(soc)?;
    let family = info.family();

    if family == ChipFamily::F101 {
        // F101 的分区/文件系统操作全部走 workflow（包内镜像或内存构建的自定义镜像）。
        return f101_flash_partition(op, soc, port, script_folders, luac_debug, step, format, reset);
    }
    if op == "flash-res" && family != ChipFamily::Bk72xx {
        anyhow::bail!("Resource download currently supports BK72xx only (chip: {})", info.chip.chip_type);
    }
    if op == "script" && family == ChipFamily::D126 {
        // 未指定 --script 时直接烧 .soc 内的 script.bin；
        // 指定目录时以它为基准合并 corelib 和应用脚本。
        return flash_d126_scripts_from_soc(soc, &info, port, script_folders, luac_debug, &on_progress, cancel);
    }
    if op == "script" {
        let script = if family.is_esp32() && script_folders.is_none_or(|folders| folders.is_empty()) {
            let mut archive = luatos_soc::SocArchive::open(soc)?;
            archive.read(&info.script.file).with_context(|| format!(".soc 中找不到脚本镜像 {}", info.script.file))?
        } else {
            build_script_overlay(script_folders, &info, family, luac_debug)?.context("script folder required")?
        };
        if family == ChipFamily::Xt804 {
            reset.execute(port)?;
        }
        if family.is_esp32() {
            anyhow::ensure!(!reset.rts_reset, "ESP32 由烧录协议控制复位，无需 --rts-reset");
        }
        cmd_flash_script_data(soc, port, &script, &on_progress, cancel, reset)?;
    } else {
        match family {
            ChipFamily::Bk72xx => match op {
                "clear-fs" => {
                    luatos_flash::bk7258::clear_filesystem(soc, port, cancel, on_progress)?;
                }
                "flash-fs" => {
                    let folders = script_folders.expect("script folder required");
                    let refs: Vec<&str> = folders.iter().map(|s| s.as_str()).collect();
                    luatos_flash::bk7258::flash_filesystem(soc, &refs, port, cancel, on_progress)?;
                }
                "flash-res" => {
                    let folders = script_folders.context("resource directory required")?;
                    let refs: Vec<&str> = folders.iter().map(String::as_str).collect();
                    let skipped = luatos_flash::bk7258::flash_resources(soc, &refs, port, cancel, on_progress)?;
                    for path in &skipped {
                        event::emit_message(format, &command, MessageLevel::Warn, format!("跳过目录深度超过 4 层的资源: {path}"))?;
                    }
                }
                "clear-kv" => {
                    luatos_flash::bk7258::clear_fskv(soc, port, cancel, on_progress)?;
                }
                _ => unreachable!(),
            },
            ChipFamily::Xt804 => {
                reset.execute(port)?;
                match op {
                    "clear-fs" => {
                        luatos_flash::xt804::clear_filesystem(soc, port, on_progress, cancel)?;
                    }
                    "flash-fs" => {
                        let folders = script_folders.expect("fs folder required");
                        let dir_strings: Vec<String> = folders.to_vec();
                        luatos_flash::xt804::flash_filesystem(soc, port, &dir_strings, on_progress, cancel)?;
                    }
                    "clear-kv" => {
                        luatos_flash::xt804::clear_kv(soc, port, on_progress, cancel)?;
                    }
                    _ => unreachable!(),
                }
            }
            ChipFamily::Ccm4211 => match op {
                "clear-fs" => {
                    luatos_flash::ccm4211::clear_filesystem(soc, port, &on_progress, cancel)?;
                }
                "clear-kv" => {
                    luatos_flash::ccm4211::clear_fskv(soc, port, &on_progress, cancel)?;
                }
                "flash-fs" => {
                    let dirs = script_folders.context("Filesystem directory required")?;
                    anyhow::ensure!(dirs.len() == 1, "160X flash-fs accepts one directory");
                    let args = crate::storage_args::StorageArgs {
                        fs_mode: Some("replace".into()),
                        fs_dir: Some(dirs[0].clone().into()),
                        ..Default::default()
                    };
                    let plan = args.prepare(&info)?;
                    luatos_flash::ccm4211::flash_ccm4211_storage(soc, port, &on_progress, cancel, None, false, &plan)?;
                }
                _ => anyhow::bail!("Unsupported 160X operation: {op}"),
            },
            ChipFamily::Ec718 => {
                anyhow::bail!(
                    "EC718 only supports 'script' partition operation currently. \
                     Use 'flash run' for full firmware flash."
                );
            }
            ChipFamily::Rda8910 => {
                anyhow::bail!(
                    "RDA8910 only supports 'script' partition operation currently. \
                     Use 'flash run' for full firmware flash."
                );
            }
            ChipFamily::D126 => match op {
                _ if reset.rts_reset => anyhow::bail!("Air8609W USB 烧录不支持 --rts-reset"),
                "clear-fs" => flash_d126_clear_partition(soc, &info, "data", port, &on_progress, cancel)?,
                "clear-kv" => flash_d126_clear_partition(soc, &info, "fskv", port, &on_progress, cancel)?,
                "flash-fs" => {
                    let folders = script_folders.context("文件系统目录必填")?;
                    anyhow::ensure!(folders.len() == 1, "Air8609W flash-fs 只接受一个目录");
                    flash_d126_filesystem(soc, &info, &folders[0], port, &on_progress, cancel)?;
                }
                _ => anyhow::bail!("Air8609W 不支持 '{op}'"),
            },
            ChipFamily::Esp32c3 | ChipFamily::Esp32s3 => anyhow::bail!("{family} 不支持 '{op}'"),
            ChipFamily::Unknown | ChipFamily::Air6201 => {
                anyhow::bail!("Unsupported chip type: {}", info.chip.chip_type);
            }
            ChipFamily::F101 => unreachable!("F101 已在上方分发到 workflow"),
        }
    }

    match format {
        OutputFormat::Text => {
            println!("Operation '{op}' completed successfully.");
        }
        OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(format, &command, "ok", serde_json::json!({}))?,
    }
    Ok(())
}

/// Air6201 外置 SPI Flash 烧录
pub fn cmd_flash_ext_flash(port: &str, baud: u32, partition: &str, file: &str, ext_prog: bool, step: u8, format: &OutputFormat) -> anyhow::Result<()> {
    let data = std::fs::read(file).with_context(|| format!("无法读取文件: {file}"))?;
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    event::install_cancel_handler(format, "flash.ext-flash", &cancel);

    let on_progress = make_progress_callback(format, "flash.ext-flash", step);
    luatos_flash::air6201::flash_partition(port, baud, partition, &data, ext_prog, &on_progress, cancel)?;

    match format {
        OutputFormat::Text => println!("External flash write completed."),
        OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(format, "flash.ext-flash", "ok", serde_json::json!({ "partition": partition, "size": data.len() }))?,
    }
    Ok(())
}

/// 选出 `flash dump` 可用的 raw 协议：无 raw 实现、或协议不支持读回，都在连硬件之前拒绝。
///
/// 只有 BK7258 提供 flash 读命令（`FLASH_CMD_READ`/`FLASH_CMD_SECTOR_READ`）；
/// CCM4211（实测 `GET_FLASH_DATA` 无应答）与 XT804（bootloader 命令集无读回）
/// 由 `supports_read()` 提前拦下，不去占用串口。抽成纯函数便于在不碰硬件的前提下回归。
fn resolve_dump_chip(family: ChipFamily, chip_type: &str) -> anyhow::Result<luatos_flash::raw::RawChip> {
    use luatos_flash::raw::RawChip;

    let chip = RawChip::from_family(family).with_context(|| format!("flash dump 目前仅支持 Air8101(BK7258)：当前芯片 {chip_type} ({family:?}) 没有对应的 raw 协议"))?;
    anyhow::ensure!(
        chip.supports_read(),
        "flash dump 目前仅支持 Air8101(BK7258)：协议 {} 不提供 flash 读回通道（当前芯片 {chip_type} / {family:?}）",
        chip.name()
    );
    Ok(chip)
}

/// 读回任意 Flash 地址区间（`flash dump`）。
/// `flash dump` 统一入口：D126 按分区读，其余芯片按地址读。
#[allow(clippy::too_many_arguments)]
pub fn cmd_flash_dump(
    soc: &str,
    port: &str,
    baud: Option<u32>,
    addr: Option<&str>,
    len: Option<&str>,
    partition: Option<&str>,
    output: &str,
    step: u8,
    format: &OutputFormat,
) -> anyhow::Result<()> {
    let info = luatos_soc::read_soc_info(soc)?;
    if info.family() == ChipFamily::D126 {
        anyhow::ensure!(baud.is_none(), "Air8609W 使用 USB 分区读回，不支持 --baud");
        let partition = partition.context("Air8609W 需要 --partition <name>")?;
        anyhow::ensure!(addr.is_none() && len.is_none(), "Air8609W 不支持 --addr/--len，请使用 --partition");
        return dump_d126_partition(soc, port, partition, output, step, format);
    }
    anyhow::ensure!(info.family() != ChipFamily::F101, "F101 暂不支持 flash dump：本次不提供按地址读回通道");
    anyhow::ensure!(partition.is_none(), "--partition 仅用于 Air8609W");
    let addr = addr.context("缺少 --addr")?;
    let len = len.context("缺少 --len")?;
    cmd_flash_raw_dump(&info, port, baud, addr, len, output, step, format)
}

/// D126 分区读回（MTD 分区表 + READ_FWC_DATA）。
fn dump_d126_partition(soc: &str, port: &str, partition: &str, output: &str, step: u8, format: &OutputFormat) -> anyhow::Result<()> {
    let command = "flash.dump".to_string();
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    event::install_cancel_handler(format, &command, &cancel);
    let on_progress = make_progress_callback(format, command.clone(), step);

    let bootstrap = read_d126_bootstrap(soc)?;
    let selector = (!port.trim().is_empty()).then_some(port);
    let data = luatos_flash::d126::dump_partition(partition, Some(&bootstrap), selector, &on_progress, cancel)?;

    std::fs::write(output, &data).with_context(|| format!("无法写入输出文件: {output}"))?;
    let digest = luatos_flash::md5_hex(&data);

    match format {
        OutputFormat::Text => {
            println!("已导出分区 {partition}（{} 字节）", data.len());
            println!("输出: {output}");
            println!("md5  : {digest}");
        }
        OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(
            format,
            &command,
            "ok",
            serde_json::json!({
                "chip": "d126",
                "partition": partition,
                "length": data.len(),
                "output": output,
                "md5": digest,
            }),
        )?,
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_flash_raw_dump(info: &luatos_soc::SocInfo, port: &str, baud: Option<u32>, addr: &str, len: &str, output: &str, step: u8, format: &OutputFormat) -> anyhow::Result<()> {
    use luatos_flash::raw;

    let command = "flash.raw-dump".to_string();
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    event::install_cancel_handler(format, &command, &cancel);

    let addr = raw::parse_addr(addr)?;
    let len = raw::parse_len(len)?;
    anyhow::ensure!(len > 0, "--len 必须大于 0");
    anyhow::ensure!(len <= 64 * 1024 * 1024, "--len 超过 64MiB 上限，请分多次导出");

    let chip = resolve_dump_chip(info.family(), &info.chip.chip_type)?;

    let on_progress = make_progress_callback(format, command.clone(), step);
    on_progress(&luatos_flash::FlashProgress::info("RawDump", 10.0, &format!("读回 0x{addr:08x} 共 {len} 字节")).with_region("raw"));

    // 只读会话保留设备的写保护，读回受保护区间无需 --force。
    let baud = baud.map_or_else(|| raw::DumpBaud::FromSoc(info.flash_baud_rate()), raw::DumpBaud::Explicit);
    let data = raw::dump(chip, port, baud, addr, len, &cancel, &on_progress)?;

    std::fs::write(output, &data).with_context(|| format!("无法写入输出文件: {output}"))?;
    let digest = luatos_flash::md5_hex(&data);

    match format {
        OutputFormat::Text => {
            println!("已导出 0x{addr:08x} .. 0x{:08x}（{} 字节）", addr as u64 + len, data.len());
            println!("输出: {output}");
            println!("md5  : {digest}");
        }
        OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(
            format,
            &command,
            "ok",
            serde_json::json!({
                "chip": chip.name(),
                "addr": format!("0x{addr:08x}"),
                "length": data.len(),
                "output": output,
                "md5": digest,
            }),
        )?,
    }
    Ok(())
}
/// Air6201 外置 SPI Flash 分区擦除
pub fn cmd_flash_ext_erase(port: &str, baud: u32, partition: &str, ext_prog: bool, step: u8, format: &OutputFormat) -> anyhow::Result<()> {
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    event::install_cancel_handler(format, "flash.ext-erase", &cancel);

    let on_progress = make_progress_callback(format, "flash.ext-erase", step);
    luatos_flash::air6201::erase_ext_partition(port, baud, partition, ext_prog, &on_progress, cancel)?;

    match format {
        OutputFormat::Text => println!("External flash erase completed."),
        OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(format, "flash.ext-erase", "ok", serde_json::json!({ "partition": partition }))?,
    }
    Ok(())
}

/// 任意 Flash 地址刷机（`flash raw`）。
///
/// 低阶操作：绕过 info.json 的分区定义，直接按用户给的地址擦写。
/// bootloader / core 区间默认受保护，需 `--force` 才能覆盖。
#[allow(clippy::too_many_arguments)]
pub fn cmd_flash_raw(
    soc: &str,
    port: &str,
    addr: &str,
    file: &str,
    erase: bool,
    verify: bool,
    force: bool,
    flash_size: Option<&str>,
    no_reboot: bool,
    step: u8,
    format: &OutputFormat,
) -> anyhow::Result<()> {
    use luatos_flash::raw::{self, RawChip, RawRequest};

    let command = "flash.raw".to_string();
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    event::install_cancel_handler(format, &command, &cancel);

    let addr = raw::parse_addr(addr)?;
    let data = std::fs::read(file).with_context(|| format!("无法读取文件: {file}"))?;

    let info = luatos_soc::read_soc_info(soc)?;
    let family = info.family();
    anyhow::ensure!(
        family != ChipFamily::F101,
        "F101 暂不支持 flash raw：Bootloader 请用 'flash bootloader'（先 UART 维护写，失败降级 USB FEL），其余分区请用 flash run/script/flash-fs"
    );
    // 芯片族 → raw 协议只走 from_family 一处；受保护区间按协议区分，避免两个 match 各自维护一份分发表。
    let chip = RawChip::from_family(family).with_context(|| {
        format!(
            "flash raw 目前仅支持 Air8101(BK7258)、Air6208/Air101(XT804) 与 Air1601/Air1602/Air1603/Air1604(CCM4211)，当前芯片: {} ({family:?})",
            info.chip.chip_type
        )
    })?;

    // 受保护区间：bootloader + core。两者在 info.json 里的边界就是 bl_addr..script_addr
    // （BK72xx / XT804 的 bl_addr 为 0x0，core 紧随其后直到脚本分区；CCM4211 从 bl_addr 起算）。
    let script_addr = info.script_addr();
    let protected = match chip {
        RawChip::Bk7258 | RawChip::Xt804 => vec![raw::ProtectedRange {
            start: 0,
            len: script_addr as u64,
            name: "bootloader+core",
        }],
        RawChip::Ccm4211 => {
            let bl_addr = info.bl_addr().unwrap_or(0);
            vec![raw::ProtectedRange {
                start: bl_addr,
                len: script_addr.saturating_sub(bl_addr) as u64,
                name: "bootloader+core",
            }]
        }
    };

    let capacity = match flash_size {
        Some(s) => u32::try_from(raw::parse_len(s)?).context("--flash-size 超出 32 位地址空间")?,
        None => 0,
    };

    let mut req = RawRequest::new(addr, data);
    req.erase = erase;
    req.verify = verify;
    req.reboot = !no_reboot;
    req.force = force;
    req.protected = protected;
    req.flash_size = capacity;

    // 静态校验先于连硬件，报错更快、也避免白占串口
    raw::check_request(&req)?;
    raw::check_capabilities(chip, &req)?;
    raw::precheck_alignment(chip, addr, erase)?;

    if !erase {
        event::emit_message(
            format,
            &command,
            MessageLevel::Warn,
            "未指定 --erase：NOR Flash 不能把 0 写回 1，若目标区间已有数据且为 0 位，写入结果可能不正确",
        )?;
    }
    if erase {
        // 擦除范围与请求范围的关系逐芯片不同，必须讲清楚，否则用户会误判影响面。
        // - 向下对齐整块擦（BK7258 / CCM4211）：请求几 KB 都会连带清掉整个块
        //   （CCM4211 的 256KB 是真机实测结论）。
        // - 按扇区精确擦（XT804）：ROM 的 QFlash 擦除命令以 index/count 表达，
        //   擦除范围就是请求的扇区数，不多不少。
        if let Some(gran) = chip.erase_granularity() {
            let msg = if chip.erase_aligns_down() {
                format!(
                    "擦除按 0x{gran:x}（{gran} 字节）整块进行并向下对齐：本次写入 {} 字节，但实际会被擦掉约 {gran} 字节（到 0x{:08x}）",
                    req.len(),
                    (addr / (gran as u32)) * (gran as u32)
                )
            } else {
                format!(
                    "擦除按 0x{gran:x}（{gran} 字节）扇区精确进行：共擦除 {} 个扇区，范围与本次写入的 {} 字节一致，不会波及其他扇区",
                    req.len() / gran,
                    req.len()
                )
            };
            event::emit_message(format, &command, MessageLevel::Warn, msg)?;
        }
    }
    if no_reboot {
        event::emit_message(
            format,
            &command,
            MessageLevel::Warn,
            "已指定 --no-reboot：设备将停留在 ROM 下载模式（Air8101 表现为黑屏），需手动复位",
        )?;
    }

    let on_progress = make_progress_callback(format, command.clone(), step);
    let dev = raw::open(chip, port, soc, cancel, on_progress)?;
    let report = raw::run(dev, &req)?;

    let verify_json = match &report.verify {
        Some(raw::VerifyResult::DigestMatched { digest }) => serde_json::json!({ "verified": true, "digest": digest }),
        Some(raw::VerifyResult::DeviceCrcOnly { crc32 }) => serde_json::json!({ "verified": false, "device_crc32": format!("0x{crc32:08x}") }),
        None => serde_json::Value::Null,
    };

    match format {
        OutputFormat::Text => println!("{}", report.summary()),
        OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(
            format,
            &command,
            "ok",
            serde_json::json!({
                "chip": report.chip,
                "addr": format!("0x{:08x}", report.addr),
                "length": report.len,
                "erased": report.erased,
                "verify": verify_json,
            }),
        )?,
    }
    Ok(())
}

/// Closed-loop flash test: flash firmware → capture boot log → check keywords → PASS/FAIL.
#[allow(clippy::too_many_arguments)]
pub fn cmd_flash_test(
    soc: &str,
    port: &str,
    baud: Option<u32>,
    script_folders: Option<&[String]>,
    luac_debug: u8,
    timeout_secs: u64,
    keywords: &[String],
    fail_keywords: &[String],
    step: u8,
    format: &OutputFormat,
) -> anyhow::Result<bool> {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::time::{Duration, Instant};

    let cancel = Arc::new(AtomicBool::new(false));
    event::install_cancel_handler(format, "flash.test", &cancel);

    let on_progress = make_progress_callback(format, "flash.test", step);

    // Step 1: Flash the firmware
    let info = luatos_soc::read_soc_info(soc)?;
    let chip = info.chip.chip_type.clone();
    let family = info.family();
    if family == ChipFamily::F101 {
        // 先拒绝，避免落到按固件包 script 分区构建的 F101 脚本入口。
        anyhow::bail!("F101 的 'flash test' 本次不支持：请先用 'flash run' 烧录，再单独用 'log view' 抓日志（F101 目标 UART 默认 115200）");
    }
    let port = if family.is_esp32() { esp32_port(port)? } else { port };
    let (_, _, log_br) = cmd_log::resolve_log_mode(chip.as_str(), info.log_baud_rate());
    let overlay = build_script_overlay(script_folders, &info, family, luac_debug)?;
    if overlay.is_some() {
        event::emit_message(format, "flash.test", MessageLevel::Info, "Applying script overlay...")?;
    }

    let boot_lines_from_flash: Vec<String> = match family {
        ChipFamily::Bk72xx => luatos_flash::bk7258::flash_bk7258_with_overlay(soc, overlay.as_deref(), port, baud, cancel.clone(), on_progress, true, None)?,
        ChipFamily::Xt804 => {
            let on_progress2 = make_progress_callback(format, "flash.test", step);
            luatos_flash::xt804::flash_xt804(soc, port, on_progress2, cancel.clone())?;
            if let Some(data) = overlay.as_deref() {
                let on_progress3 = make_progress_callback(format, "flash.test", step);
                luatos_flash::xt804::flash_script_data(soc, port, data, &on_progress3, cancel.clone())?;
            }
            Vec::new() // XT804 does not return boot lines from flash
        }
        ChipFamily::Ccm4211 => {
            let on_progress2 = make_progress_callback(format, "flash.test", step);
            luatos_flash::ccm4211::flash_ccm4211(soc, port, &on_progress2, cancel.clone(), overlay.as_deref())?;
            Vec::new()
        }
        ChipFamily::Ec718 => {
            let on_progress2 = make_progress_callback(format, "flash.test", step);
            let boot_port = luatos_flash::ec718::auto_enter_boot_mode(Some(port), &on_progress2)?;
            luatos_flash::ec718::flash_ec718(soc, &boot_port, &on_progress2, cancel.clone(), overlay.as_deref())?;
            Vec::new()
        }
        ChipFamily::Esp32c3 | ChipFamily::Esp32s3 => {
            luatos_flash::esp32::flash_soc_with_overlay(soc, overlay.as_deref(), port, baud.unwrap_or_else(|| info.flash_baud_rate()), cancel.clone(), &on_progress)?;
            Vec::new()
        }
        ChipFamily::D126 => {
            anyhow::bail!("Air8609W 的 'flash test' 尚未实现：USB 升级口与 UART0 日志口是分开的；请先用 'flash run' 烧录，再单独用 'log view' 抓 UART0");
        }
        ChipFamily::F101 => {
            anyhow::bail!("F101 的 'flash test' 本次不支持：请先用 'flash run' 烧录，再单独用 'log view' 抓日志（F101 目标 UART 默认 115200）");
        }
        ChipFamily::Unknown | ChipFamily::Air6201 | ChipFamily::Rda8910 => {
            anyhow::bail!("Unsupported chip type for flash test: {}", info.chip.chip_type);
        }
    };

    if cancel.load(Ordering::Relaxed) {
        anyhow::bail!("Flash test cancelled by user");
    }

    // Step 2: Capture boot log (append to any lines from flash)
    let mut all_lines = boot_lines_from_flash;

    // Determine if this chip uses binary SOC log protocol
    let (use_binary_log, is_ec718, _) = cmd_log::resolve_log_mode(chip.as_str(), log_br);

    // For EC718: after flash+reset, the boot port disappears and the module
    // re-enumerates as running mode (VID=0x19D1). We need to wait for the
    // new log port to appear and use that instead of the original port.
    let log_port: String = if is_ec718 {
        event::emit_message(format, "flash.test", MessageLevel::Info, "Waiting for EC718 module to reboot and re-enumerate USB...")?;
        // Wait up to 15s for the log port to appear
        match luatos_flash::ec718::wait_for_log_port(15) {
            Some(p) => {
                event::emit_message(format, "flash.test", MessageLevel::Info, format!("Found EC718 log port: {p}"))?;
                // Give USB a moment to stabilize
                std::thread::sleep(Duration::from_millis(500));
                p
            }
            None => {
                event::emit_message(format, "flash.test", MessageLevel::Warn, format!("EC718 log port not found, trying original port {port}"))?;
                port.to_string()
            }
        }
    } else {
        port.to_string()
    };

    event::emit_message(
        format,
        "flash.test",
        MessageLevel::Info,
        format!("Capturing boot log for {timeout_secs}s on {log_port} @ {log_br}..."),
    )?;

    // Open serial port and capture lines for the timeout period
    let serial = serialport::new(&log_port, log_br).timeout(Duration::from_millis(500)).open();

    if let Ok(mut serial) = serial {
        use std::io::{Read, Write};

        // CCM4211/CH343 的 DTR/RTS 连接到复位和下载控制线；重新打开日志口时
        // 必须释放它们，避免控制线状态阻止设备启动或输出日志。EC718 则需要高电平，
        // 保持其下方既有配置。
        if !is_ec718 {
            let _ = serial.write_data_terminal_ready(false);
            let _ = serial.write_request_to_send(false);
        }

        // Send probe to trigger log output on binary-log chips
        if use_binary_log {
            let probe = if is_ec718 {
                luatos_flash::ec718::build_log_probe()
            } else {
                luatos_flash::ccm4211::build_log_probe()
            };
            let _ = serial.write_all(&probe);
            let _ = serial.flush();
        }

        let start = Instant::now();
        let timeout = Duration::from_secs(timeout_secs);
        let mut buf = vec![0u8; 4096];
        let mut early_outcome: Option<crate::keyword::KeywordOutcome> = None;

        if use_binary_log {
            if is_ec718 {
                // EC718: 0x7E framed binary log via Ec718LogDecoder
                let _ = serial.write_data_terminal_ready(true);
                let _ = serial.write_request_to_send(true);
                let mut decoder = luatos_log::Ec718LogDecoder::new();
                while start.elapsed() < timeout && !cancel.load(Ordering::Relaxed) {
                    match serial.read(&mut buf) {
                        Ok(n) if n > 0 => {
                            let entries = decoder.feed(&buf[..n]);
                            for entry in &entries {
                                let msg = event::format_log_entry(entry);
                                let _ = event::emit_jsonl_event(
                                    format,
                                    serde_json::json!({
                                        "type": "boot_log_line",
                                        "command": "flash.test",
                                        "line": msg,
                                    }),
                                );
                                all_lines.push(msg);
                            }
                            let outcome = keyword::evaluate_outcome(keywords, fail_keywords, |kw| all_lines.iter().any(|line| line.contains(kw)));
                            if outcome.fast_failed || outcome.all_passed {
                                early_outcome = Some(outcome);
                                break;
                            }
                        }
                        Ok(_) => {}
                        Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(e) => {
                            log::warn!("Serial read error: {e}");
                            break;
                        }
                    }
                }
            } else {
                // Standard SOC: 0xA5 framed binary log via SocLogDecoder
                let mut decoder = luatos_log::SocLogDecoder::new();
                while start.elapsed() < timeout && !cancel.load(Ordering::Relaxed) {
                    match serial.read(&mut buf) {
                        Ok(n) if n > 0 => {
                            let entries = decoder.feed(&buf[..n]);
                            for entry in &entries {
                                let msg = event::format_log_entry(entry);
                                let _ = event::emit_jsonl_event(
                                    format,
                                    serde_json::json!({
                                        "type": "boot_log_line",
                                        "command": "flash.test",
                                        "line": msg,
                                    }),
                                );
                                all_lines.push(msg);
                            }
                            let outcome = keyword::evaluate_outcome(keywords, fail_keywords, |kw| all_lines.iter().any(|line| line.contains(kw)));
                            if outcome.fast_failed || outcome.all_passed {
                                early_outcome = Some(outcome);
                                break;
                            }
                        }
                        Ok(_) => {}
                        Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(e) => {
                            log::warn!("Serial read error: {e}");
                            break;
                        }
                    }
                }
            }
        } else {
            // Text log: parse as newline-delimited text
            let mut line_buf = String::new();
            while start.elapsed() < timeout && !cancel.load(Ordering::Relaxed) {
                match serial.read(&mut buf) {
                    Ok(n) if n > 0 => {
                        let text = String::from_utf8_lossy(&buf[..n]);
                        for ch in text.chars() {
                            if ch == '\n' {
                                let line = line_buf.trim_end_matches('\r').to_string();
                                if !line.is_empty() {
                                    let _ = event::emit_jsonl_event(
                                        format,
                                        serde_json::json!({
                                            "type": "boot_log_line",
                                            "command": "flash.test",
                                            "line": line,
                                        }),
                                    );
                                    all_lines.push(line);
                                }
                                line_buf.clear();
                            } else {
                                line_buf.push(ch);
                            }
                        }

                        let outcome = keyword::evaluate_outcome(keywords, fail_keywords, |kw| all_lines.iter().any(|line| line.contains(kw)));
                        if outcome.fast_failed || outcome.all_passed {
                            early_outcome = Some(outcome);
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                    Err(e) => {
                        log::warn!("Serial read error: {e}");
                        break;
                    }
                }
            }
            // Flush remaining line buffer
            if !line_buf.is_empty() {
                let line = line_buf.trim_end_matches('\r').to_string();
                let _ = event::emit_jsonl_event(
                    format,
                    serde_json::json!({
                        "type": "boot_log_line",
                        "command": "flash.test",
                        "line": line,
                    }),
                );
                all_lines.push(line);
            }
        }

        if early_outcome.is_some() {
            log::debug!("flash.test exited log capture early due to keyword decision");
        }
    } else if all_lines.is_empty() {
        // Could not open serial and no lines from flash
        log::warn!("Could not open serial port for boot log capture");
    }

    // Step 3: Evaluate keywords
    let outcome = keyword::evaluate_outcome(keywords, fail_keywords, |kw| all_lines.iter().any(|line| line.contains(kw)));
    let keyword_results = outcome.pass_results;
    let missing_keywords = outcome.missing_keywords;
    let fail_keyword_results = outcome.fail_results;
    let matched_fail_keywords = outcome.matched_fail_keywords;
    let fast_failed = outcome.fast_failed;
    let all_passed = outcome.all_passed;
    let result_str = if all_passed { "PASS" } else { "FAIL" };

    // Step 4: Output
    match format {
        OutputFormat::Text => {
            println!("\n===== Flash Test Result: {} =====", result_str);
            println!("  Chip:     {}", chip);
            println!("  SOC:      {}", soc);
            println!("  Port:     {}", port);
            println!("  Log lines: {}", all_lines.len());
            for (kw, found) in &keyword_results {
                let icon = if *found { "✓" } else { "✗" };
                println!("  [{icon}] Keyword \"{kw}\": {}", if *found { "FOUND" } else { "NOT FOUND" });
            }
            if !fail_keyword_results.is_empty() {
                for (kw, found) in &fail_keyword_results {
                    let icon = if *found { "✗" } else { "✓" };
                    println!("  [{icon}] Fail keyword \"{kw}\": {}", if *found { "HIT" } else { "NOT HIT" });
                }
            }
            if fast_failed {
                println!("  Fast-fail keywords hit: {}", matched_fail_keywords.join(", "));
            }
            if !all_passed {
                println!("  Missing keywords: {}", missing_keywords.join(", "));
            }
            if !all_lines.is_empty() {
                println!("\n--- Boot Log ({} lines) ---", all_lines.len());
                for line in &all_lines {
                    println!("{line}");
                }
            }
        }
        OutputFormat::Json | OutputFormat::Jsonl => event::emit_result(
            format,
            "flash.test",
            if all_passed { "ok" } else { "fail" },
            serde_json::json!({
                "result": result_str,
                "chip": chip,
                "soc": soc,
                "port": port,
                "keywords": keyword_results.iter().map(|(kw, found)| {
                    serde_json::json!({ "keyword": kw, "found": found })
                }).collect::<Vec<_>>(),
                "fail_keywords": fail_keyword_results.iter().map(|(kw, found)| {
                    serde_json::json!({ "keyword": kw, "found": found })
                }).collect::<Vec<_>>(),
                "matched_fail_keywords": matched_fail_keywords,
                "fast_failed": fast_failed,
                "missing_keywords": missing_keywords,
                "boot_log": all_lines,
                "log_line_count": all_lines.len(),
            }),
        )?,
    }

    // 退出码由调用方决定：false 时以 FAIL（退出码 1）结束进程
    Ok(all_passed)
}

/// 刷写已经构建好的脚本镜像（不接收目录，不创建临时文件）。
///
/// BK7258/XT804 使用各自的字节入口；CCM4211/EC718/RDA8910 复用现有
/// `flash_script_*`。容量校验在打开串口前完成。
pub(crate) fn cmd_flash_script_data(
    soc: &str,
    port: &str,
    script_data: &[u8],
    on_progress: &luatos_flash::ProgressCallback,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    args: &ResetArgs,
) -> anyhow::Result<()> {
    let info = luatos_soc::read_soc_info(soc)?;
    let family = info.family();
    if family == ChipFamily::F101 {
        // `--bin` 就是完整自定义镜像：不再与包内条目合并。
        return f101_flash_script_data(soc, port, script_data, on_progress, cancel, args);
    }
    if family == ChipFamily::D126 {
        luatos_flash::script::validate_script_image_for_family(family, &info, script_data.len())?;
        return flash_d126_partition_bytes(soc, "scripts", script_data, port, on_progress, cancel);
    }
    if family.is_esp32() {
        return luatos_flash::esp32::flash_script_data(soc, script_data, esp32_port(port)?, info.flash_baud_rate(), cancel, on_progress);
    }
    if !family_flash_supported(family) {
        anyhow::bail!(
            "--bin script flash not supported for chip '{}'. Use 'flash script' with --script folders instead.",
            info.chip.chip_type
        );
    }
    luatos_flash::script::validate_script_image_for_family(family, &info, script_data.len())?;

    match family {
        ChipFamily::Bk72xx => {
            luatos_flash::bk7258::flash_script_data(soc, script_data, port, cancel, on_progress)?;
        }
        ChipFamily::Xt804 => {
            luatos_flash::xt804::flash_script_data(soc, port, script_data, on_progress, cancel)?;
        }
        ChipFamily::Ccm4211 => {
            luatos_flash::ccm4211::flash_script_ccm4211(soc, port, script_data, on_progress, cancel)?;
        }
        ChipFamily::Ec718 => {
            let boot_port = luatos_flash::ec718::auto_enter_boot_mode(Some(port), on_progress)?;
            luatos_flash::ec718::flash_script_ec718(soc, &boot_port, script_data, on_progress, cancel)?;
        }
        ChipFamily::Rda8910 => {
            // --port auto 支持：自动探测下载口（SPRD U2S Diag, VID 0525:PID a4a7）
            let boot_port = luatos_flash::rda8910::auto_enter_boot_mode(Some(port), on_progress)?;
            luatos_flash::rda8910::flash_script_rda8910(soc, &boot_port, script_data, on_progress, cancel)?;
        }
        ChipFamily::D126 | ChipFamily::Esp32c3 | ChipFamily::Esp32s3 | ChipFamily::Unknown | ChipFamily::Air6201 | ChipFamily::F101 => {
            anyhow::bail!(
                "--bin script flash not supported for chip '{}'. Use 'flash run' or the SDK's upgcmd instead.",
                info.chip.chip_type
            );
        }
    }

    Ok(())
}

/// 刷写预编译的 script.bin（跳过 Lua 编译）
/// 适用于用 Luatools 等外部工具编译的脚本镜像
pub fn cmd_flash_script_bin(
    soc: &str,
    port: &str,
    bin_path: &str,
    on_progress: &luatos_flash::ProgressCallback,
    reset: &ResetArgs,
    format: &OutputFormat,
) -> anyhow::Result<Option<F101Report>> {
    use std::sync::{atomic::AtomicBool, Arc};

    let script_data = std::fs::read(bin_path).with_context(|| format!("无法读取脚本镜像: {bin_path}"))?;
    if luatos_soc::read_soc_info(soc)?.family() == ChipFamily::F101 {
        let (package, mut archive, options) = f101_prepare(soc, port, reset, None)?;
        let cancel = Arc::new(AtomicBool::new(false));
        // Ctrl-C 必须能中断 F101 流程，并让 workflow 的收尾（释放控制器通道）照常执行。
        event::install_cancel_handler(format, "flash.script", &cancel);
        let report = luatos_flash::f101::script(&package, &mut archive, Some(&script_data), &options, on_progress, cancel)?;
        return Ok(Some(report));
    }
    let cancel = Arc::new(AtomicBool::new(false));
    cmd_flash_script_data(soc, port, &script_data, on_progress, cancel, reset)?;
    Ok(None)
}

pub fn print_script_result(format: &OutputFormat) -> anyhow::Result<()> {
    match format {
        OutputFormat::Text => {
            println!("Script flash completed successfully.");
        }
        OutputFormat::Json | OutputFormat::Jsonl => {
            event::emit_result(format, "flash.script", "ok", serde_json::json!({}))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use luatos_flash::raw::RawChip;

    /// 同一百分比下的不同提示必须都输出；重复的同一条只输出一次；步进过滤不受影响。
    #[test]
    fn progress_gate_emits_new_messages_at_the_same_percent() {
        let mut gate = ProgressGate::new(10);
        let info = |message: &str| luatos_flash::FlashProgress::info("F101", 0.0, message);
        let prompt = "无控制器：请按住 FEL 触点，再手动 EN 复位或断电重新上电；检测到 1F3A:EFE8 后本工具会提示松开 FEL";
        assert!(gate.accept(&info("更新 Bootloader（flash bootloader 显式更新）")), "第一条必须输出");
        assert!(gate.accept(&info(prompt)), "同一百分比的新提示也必须输出（否则 FEL 人工提示被吞）");
        assert!(!gate.accept(&info(prompt)), "重复的同一条不再输出");

        // 原有的步进过滤不能因此放宽：文本相同、步进不足时仍然压掉。
        let writing = |pct: f32| luatos_flash::FlashProgress::info("F101", pct, "写入 Bootloader");
        assert!(gate.accept(&writing(10.0)), "步进达到 10% 必须输出");
        assert!(!gate.accept(&writing(15.0)), "文本与阶段都没变、步进不足：不输出");
        assert!(gate.accept(&writing(20.0)), "步进再次达标：输出");
    }

    #[test]
    fn dump_只允许_bk7258_且在开串口前拒绝其余芯片族() {
        assert_eq!(resolve_dump_chip(ChipFamily::Bk72xx, "air8101").unwrap(), RawChip::Bk7258);
        for family in [
            ChipFamily::Xt804,
            ChipFamily::Ccm4211,
            ChipFamily::Ec718,
            ChipFamily::Rda8910,
            ChipFamily::Air6201,
            ChipFamily::Unknown,
        ] {
            let err = resolve_dump_chip(family, "test-soc").unwrap_err().to_string();
            assert!(err.contains("flash dump 目前仅支持 Air8101(BK7258)"), "{family:?}: {err}");
        }
    }

    #[test]
    fn script_bin_rejects_500kb_image_for_400kb_partition_before_boot_mode() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let bin = dir.path().join("script.bin");
        std::fs::write(&bin, vec![0u8; 500 * 1024]).unwrap();
        for chip in ["ec7xx", "ccm4211"] {
            let info = serde_json::json!({
                "chip": {"type": chip},
                "rom": {"file": "rom.bin", "fs": {"script": {"size": 400}}},
                "script": {"file": "script.bin"},
                "download": {"script_addr": "2B1000"}
            });
            std::fs::write(source.join("info.json"), info.to_string()).unwrap();
            let soc = dir.path().join(format!("{chip}.soc"));
            luatos_soc::pack_soc_zip(&source, soc.to_str().unwrap()).unwrap();
            let progress: luatos_flash::ProgressCallback = Box::new(|_| {});
            let error = cmd_flash_script_bin(
                soc.to_str().unwrap(),
                "INVALID_PORT",
                bin.to_str().unwrap(),
                &progress,
                &ResetArgs::default(),
                &OutputFormat::Text,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("512000 字节"), "{error}");
            assert!(error.contains("超过分区容量（409600 字节"), "{error}");
        }
    }

    #[test]
    fn binpkg_rejects_soc_only_options_before_reading_file_or_opening_port() {
        let folders = vec!["lua".to_string()];
        for (scripts, tail_secs, baud, expected) in [
            (Some(folders.as_slice()), 0, None, "--script"),
            (None, 1, None, "--tail-log-secs"),
            (None, 0, Some(115200), "--baud"),
        ] {
            let error = cmd_flash_run(
                "missing.binpkg",
                "NO_SERIAL_PORT",
                baud,
                scripts,
                99,
                10,
                &OutputFormat::Text,
                &ResetArgs::default(),
                tail_secs,
            )
            .unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
    }

    /// 构造 F101 标准 .soc（info.json + partitions.json + 角色镜像）：
    /// `with_images` 为假时只写 info.json（用于纯参数校验测试）。
    fn write_f101_soc(dir: &std::path::Path, with_images: bool) -> std::path::PathBuf {
        let source = dir.join("f101-source");
        std::fs::create_dir_all(&source).unwrap();
        let base_script = luatos_luadb::pack_luadb(&[
            luatos_luadb::LuadbEntry {
                filename: "sys.lua".into(),
                data: b"-- sdk sys".to_vec(),
            },
            luatos_luadb::LuadbEntry {
                filename: "sysplus.lua".into(),
                data: b"-- sdk sysplus".to_vec(),
            },
            luatos_luadb::LuadbEntry {
                filename: "board_io.lua".into(),
                data: b"-- sdk board_io".to_vec(),
            },
            luatos_luadb::LuadbEntry {
                filename: "main.lua".into(),
                data: b"print('sdk demo')".to_vec(),
            },
        ])
        .unwrap();
        // app 镜像里带启动行：source 从镜像里提取，不再写在 info.json 里。
        let mut app = b"FARD\x02\x00\x00\x00app-image-for-f101-cli-test".to_vec();
        app.extend_from_slice(b"\0F101_CSDK_BOOT board=air8607 model=F101S3 source=f101-cli-test\n\0");
        let files: [(&str, &str, Vec<u8>); 3] = [
            ("bootloader", "bootloader.bin", vec![0x11u8; 4096]),
            ("app", "app.img", app),
            ("script", "script.bin", base_script),
        ];
        let parts: [(&str, (u32, u32)); 5] = [
            ("bootloader", (0x000000, 0x010000)),
            ("app", (0x010000, 0x20000)),
            ("script", (0x030000, 0x10000)),
            ("kv", (0x050000, 0x10000)),
            ("littlefs", (0x060000, 0x10000)),
        ];
        let partitions: serde_json::Map<String, serde_json::Value> = parts
            .iter()
            .map(|(name, (offset, size))| (name.to_string(), serde_json::json!({"offset": format!("0x{offset:X}"), "size": format!("0x{size:X}")})))
            .collect();
        let info = serde_json::json!({
            "version": 1,
            "chip": {"type": "f101s3"},
            "rom": {
                "file": "app.img",
                "fs": {
                    "filesystem": {"offset": "60000", "size": 64, "type": "lfs"},
                    "script": {"offset": "30000", "size": 64, "type": "luadb"},
                    "kv": {"offset": "50000", "size": 64, "type": "fskv"}
                }
            },
            "script": {"file": "script.bin", "lua": "5.3", "bitw": 64, "use-luac": true, "use-debug": true},
            "download": {"bl_addr": "0", "app_addr": "10000", "script_addr": "30000", "fs_addr": "60000", "fskv_addr": "50000", "force_br": "115200"},
            "user": {"log_br": "115200", "type": "soc"}
        });
        let layout = serde_json::json!({
            "firmware_type": 101,
            "flash_size": "0x100000",
            "erase_size": "0x1000",
            "partitions": partitions,
        });
        std::fs::write(source.join("info.json"), info.to_string()).unwrap();
        std::fs::write(source.join("partitions.json"), layout.to_string()).unwrap();
        if with_images {
            for (_, file, data) in &files {
                std::fs::write(source.join(file), data).unwrap();
            }
        }
        let path = dir.join("f101.soc");
        luatos_soc::pack_soc_zip(&source, path.to_str().unwrap()).unwrap();
        path
    }

    /// F101 参数校验必须早于硬件访问：RTS 与控制器互斥、非法速率、控制器与目标同口。
    #[test]
    fn f101_rejects_bad_options_before_opening_any_port() {
        let dir = tempfile::tempdir().unwrap();
        // 只有 info.json 的包：任何走到「加载固件包」的路径都会报缺镜像，可用来证明校验顺序。
        let soc = write_f101_soc(dir.path(), false);
        let soc = soc.to_str().unwrap();

        let both = ResetArgs {
            rts_reset: true,
            control_port: Some("COM15".to_string()),
            ..ResetArgs::default()
        };
        let error = cmd_flash_run(soc, "PR_TEST_NO_SERIAL_PORT", None, None, 99, 10, &OutputFormat::Text, &both, 0).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("不能同时"), "{error}");

        let error = cmd_flash_run(soc, "PR_TEST_NO_SERIAL_PORT", Some(9600), None, 99, 10, &OutputFormat::Text, &ResetArgs::default(), 0).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("速率"), "{error}");

        let same_port = ResetArgs {
            control_port: Some("pr_test_no_serial_port".to_string()),
            ..ResetArgs::default()
        };
        let error = cmd_flash_run(soc, "PR_TEST_NO_SERIAL_PORT", None, None, 99, 10, &OutputFormat::Text, &same_port, 0).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("不能是同一个端口"), "{error}");

        let error = cmd_flash_run(soc, "", None, None, 99, 10, &OutputFormat::Text, &ResetArgs::default(), 0).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("未指定 F101 目标串口"), "{error}");
    }

    /// F101 的 run/script/--bin/flash-fs 都必须在构建脚本镜像之后才尝试打开串口；
    /// script/--bin/分区操作带 `--rts-reset` 也必须进入同一个工作流，而不是参数拒绝。
    #[test]
    fn f101_generic_flows_reach_port_open_only_after_package_and_script_preparation() {
        let dir = tempfile::tempdir().unwrap();
        let soc = write_f101_soc(dir.path(), true);
        let soc = soc.to_str().unwrap();
        let scripts = dir.path().join("lua");
        std::fs::create_dir(&scripts).unwrap();
        std::fs::write(scripts.join("main.lua"), b"print('user main')").unwrap();
        let folders = vec![scripts.to_str().unwrap().to_string()];
        let fs_dir = dir.path().join("fs");
        std::fs::create_dir(&fs_dir).unwrap();
        std::fs::write(fs_dir.join("readme.txt"), b"hello").unwrap();
        let rts = ResetArgs {
            rts_reset: true,
            ..ResetArgs::default()
        };

        let error = cmd_flash_run(soc, "PR_TEST_NO_SERIAL_PORT", None, Some(&folders), 99, 10, &OutputFormat::Text, &ResetArgs::default(), 0).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("打开 F101 目标串口"), "run 应走到打开目标串口：{error}");

        let error = cmd_flash_partition("script", soc, "PR_TEST_NO_SERIAL_PORT", Some(&folders), 99, 10, &OutputFormat::Text, &rts).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("打开 F101 目标串口"), "script 应走到打开目标串口：{error}");

        let bin = dir.path().join("custom-script.bin");
        std::fs::write(&bin, vec![0x5Au8; 1024]).unwrap();
        let progress: luatos_flash::ProgressCallback = Box::new(|_| {});
        let error = cmd_flash_script_bin(soc, "PR_TEST_NO_SERIAL_PORT", bin.to_str().unwrap(), &progress, &rts, &OutputFormat::Text).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("打开 F101 目标串口"), "--bin 应走到打开目标串口：{error}");

        let fs_folders = vec![fs_dir.to_str().unwrap().to_string()];
        let error = cmd_flash_partition("flash-fs", soc, "PR_TEST_NO_SERIAL_PORT", Some(&fs_folders), 99, 10, &OutputFormat::Text, &rts).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("打开 F101 目标串口"), "flash-fs 应走到打开目标串口：{error}");

        for op in ["clear-fs", "clear-kv"] {
            let error = cmd_flash_partition(op, soc, "PR_TEST_NO_SERIAL_PORT", None, 99, 10, &OutputFormat::Text, &rts).unwrap_err();
            let error = format!("{error:#}");
            assert!(error.contains("打开 F101 目标串口"), "{op} 应走到打开目标串口：{error}");
        }
    }

    /// F101 的 `--script` 条目：用户 `.lua` 编译成 64 位 luac，不保留源码，`--luac-debug` 生效。
    #[test]
    fn f101_script_overlay_compiles_to_64_bit_luac_and_honors_luac_debug() {
        let dir = tempfile::tempdir().unwrap();
        let soc_path = write_f101_soc(dir.path(), true);
        let mut archive = SocArchive::open(soc_path.to_str().unwrap()).unwrap();
        let package = F101Package::load(&mut archive).unwrap();

        let scripts = dir.path().join("lua");
        std::fs::create_dir(&scripts).unwrap();
        let main_source = b"local value = 42\nprint(value)\n";
        std::fs::write(scripts.join("main.lua"), main_source).unwrap();
        let folders = vec![scripts.to_str().unwrap().to_string()];

        let all = f101_script_overlay(&package, Some(&folders), luatos_luadb::LUAC_DEBUG_ALL)
            .unwrap()
            .expect("给了脚本目录就必须返回完整脚本镜像");
        let all_entries = luatos_luadb::parse_luadb(&all).unwrap();
        assert_eq!(all_entries.len(), 1, "只含用户目录条目，不含包内 main/sys/sysplus/board_io");
        assert_eq!(all_entries[0].basename(), "main.luac", "用户 .lua 必须编译成 .luac");
        assert_ne!(all_entries[0].data, main_source, "不能原样保留 Lua 源码");
        assert_eq!(&all_entries[0].data[0..4], b"\x1bLua", "输出必须是合法 Lua 字节码");
        assert_eq!(all_entries[0].data[15], 8, "F101 是 64 位固件，必须是 64 位 luac（lua_Integer=8）");
        assert_eq!(
            all_entries[0].data,
            luatos_luadb::build::compile_lua_bytes(main_source, "@main.lua", luatos_luadb::LUAC_DEBUG_ALL, 64).unwrap(),
            "必须与项目现有 64 位编译器输出一致"
        );

        let none = f101_script_overlay(&package, Some(&folders), luatos_luadb::LUAC_DEBUG_NONE)
            .unwrap()
            .expect("给了脚本目录就必须返回完整脚本镜像");
        let none_entries = luatos_luadb::parse_luadb(&none).unwrap();
        assert_eq!(none_entries[0].basename(), "main.luac");
        assert_eq!(&none_entries[0].data[0..4], b"\x1bLua");
        assert_eq!(none_entries[0].data[15], 8, "调试档位不影响 64 位目标");
        assert_ne!(none_entries[0].data, all_entries[0].data, "--luac-debug 必须对 F101 生效");
        assert!(none_entries[0].data.len() < all_entries[0].data.len(), "去掉调试信息后镜像应更小");
        assert_eq!(
            none_entries[0].data,
            luatos_luadb::build::compile_lua_bytes(main_source, "@main.lua", luatos_luadb::LUAC_DEBUG_NONE, 64).unwrap()
        );
    }

    /// 真实 F101 包 + 用户目录：`--script` 是完整替换，目录里的 `.lua` 编译成 64 位 luac。
    ///
    /// 新 SDK 的 101 包本身不含脚本（`sys`/`sysplus` 由固件只读 `/lua` 提供），因此结果里
    /// 只应出现用户目录编译后的条目。
    fn assert_real_f101_user_script_replaces_package_script(soc: &str) {
        let mut archive = SocArchive::open(soc).expect("打开真实 F101 包");
        let package = F101Package::load(&mut archive).expect("加载真实 F101 包");
        assert!(package.image("script").is_none(), "SDK 不再把 Lua 脚本打进 101 固件包");

        let dir = tempfile::tempdir().unwrap();
        let main_source = b"local value = 42\nprint(value)\n";
        std::fs::write(dir.path().join("main.lua"), main_source).unwrap();
        std::fs::write(dir.path().join("extra.lua"), b"return 'user extra'\n").unwrap();
        let folders = vec![dir.path().to_str().unwrap().to_string()];

        let image = f101_script_overlay(&package, Some(&folders), luatos_luadb::LUAC_DEBUG_ALL)
            .expect("真实包 + 用户目录必须能构建脚本镜像")
            .expect("给了脚本目录就必须返回完整脚本镜像");
        let entries = luatos_luadb::parse_luadb(&image).expect("构建结果是合法 LuaDB");
        let mut names: Vec<&str> = entries.iter().map(luatos_luadb::LuadbEntry::basename).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["extra.luac", "main.luac"], "--script 只含用户目录编译后的 luac");

        let main = entries.iter().find(|entry| entry.basename() == "main.luac").expect("必须编译出 main.luac");
        assert_ne!(main.data, main_source, "F101 目录脚本必须编译，不能原样保留 Lua 源码");
        assert_eq!(&main.data[0..4], b"\x1bLua", "输出必须是合法 Lua 字节码");
        assert_eq!(main.data[15], 8, "F101 是 64 位固件，必须是 64 位 luac（lua_Integer=8）");
        assert_eq!(
            main.data,
            luatos_luadb::build::compile_lua_bytes(main_source, "@main.lua", luatos_luadb::LUAC_DEBUG_ALL, 64).unwrap(),
            "必须与项目现有 64 位编译器输出一致"
        );
    }

    /// 真实 F101S4 包 + RTS：flash run/script 都必须走到打开目标串口，而不是参数拒绝。
    /// 包不存在时跳过（与其它真实包回归测试同模式），全程不访问硬件。
    #[test]
    fn f101_rts_reset_reaches_target_port_open_with_real_s4_soc() {
        const REAL_S4_SOC: &str = r"D:\github\luatos-sdk-f101s3\soc_types\F101S4\101\LuatOS-SoC_V1001_F101S4_101.soc";
        if !std::path::Path::new(REAL_S4_SOC).exists() {
            eprintln!("Skipping: {REAL_S4_SOC} not found");
            return;
        }
        // S3/S4 共用同一套脚本构建逻辑：真实 S4 包也必须只写用户目录内容。
        assert_real_f101_user_script_replaces_package_script(REAL_S4_SOC);

        let rts = ResetArgs {
            rts_reset: true,
            ..ResetArgs::default()
        };

        let error = cmd_flash_run(REAL_S4_SOC, "PR_TEST_NO_SERIAL_PORT", None, None, 99, 10, &OutputFormat::Text, &rts, 0).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("打开 F101 目标串口"), "run + RTS 应走到打开目标串口：{error}");
        assert!(!error.contains("--rts-reset"), "RTS 不应再被参数校验拒绝：{error}");

        // 新 SDK 的包不含 script.bin：flash script 没有 --script 时必须先要求脚本，不能开串口。
        let error = cmd_flash_partition("script", REAL_S4_SOC, "PR_TEST_NO_SERIAL_PORT", None, 99, 10, &OutputFormat::Text, &rts).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("--script"), "缺脚本来源时要指出怎么补脚本：{error}");
        assert!(!error.contains("打开 F101 目标串口"), "缺脚本时不得打开目标串口：{error}");

        // 给了 --script 目录后，script + RTS 同样走到打开目标串口。
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.lua"), b"print('user main')").unwrap();
        let folders = vec![dir.path().to_str().unwrap().to_string()];
        let error = cmd_flash_partition("script", REAL_S4_SOC, "PR_TEST_NO_SERIAL_PORT", Some(&folders), 99, 10, &OutputFormat::Text, &rts).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("打开 F101 目标串口"), "script + --script + RTS 应走到打开目标串口：{error}");
        assert!(!error.contains("--rts-reset"), "RTS 不应再被参数校验拒绝：{error}");
    }

    /// `flash bootloader` 现在先走 UART：RTS 复位不再被拒绝，参数错误仍在读包之前报出。
    #[test]
    fn f101_bootloader_accepts_rts_reset_and_validates_options_first() {
        let both = ResetArgs {
            rts_reset: true,
            control_port: Some("COM15".to_string()),
            ..ResetArgs::default()
        };
        let error = cmd_flash_bootloader("PR_TEST_NO_SOC_FILE.soc", Some("COM36"), 10, &OutputFormat::Text, &both).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("不能同时"), "RTS 与控制器互斥由选项校验拦截：{error}");
        assert!(!error.contains("不支持 --rts-reset"), "不得再拒绝 RTS：{error}");
    }

    /// 省略 `--port`（只走 USB FEL）同样先校验参数：互斥组合在读 .soc 之前报出。
    #[test]
    fn f101_bootloader_without_port_validates_options_first() {
        let both = ResetArgs {
            rts_reset: true,
            control_port: Some("COM15".to_string()),
            ..ResetArgs::default()
        };
        let error = cmd_flash_bootloader("PR_TEST_NO_SOC_FILE.soc", None, 10, &OutputFormat::Text, &both).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("不能同时"), "无 --port 时 RTS 与控制器互斥仍需拦截：{error}");
        assert!(error.contains("F101 Bootloader 参数校验失败"), "省略 --port 时也必须在读 .soc 之前校验参数：{error}");
        assert!(!error.contains("Cannot open .soc"), "不得先读 .soc 文件：{error}");
    }

    /// F101 明确不支持的入口必须直接 bail，且不能落入 legacy 脚本/分区路径。
    #[test]
    fn f101_unsupported_operations_bail_with_f101_message() {
        let dir = tempfile::tempdir().unwrap();
        let soc = write_f101_soc(dir.path(), true);
        let soc = soc.to_str().unwrap();

        let error = cmd_flash_partition("flash-res", soc, "PR_TEST_NO_SERIAL_PORT", None, 99, 10, &OutputFormat::Text, &ResetArgs::default()).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("F101 不支持 'flash-res'"), "{error}");

        let error = cmd_flash_test(soc, "PR_TEST_NO_SERIAL_PORT", None, None, 99, 1, &[], &[], 10, &OutputFormat::Text).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("'flash test' 本次不支持"), "{error}");

        // 带脚本目录也必须先拒绝，不能落到 F101 脚本构建入口。
        let scripts = dir.path().join("lua");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::write(scripts.join("main.lua"), b"print('x')").unwrap();
        let folders = vec![scripts.to_str().unwrap().to_string()];
        let error = cmd_flash_test(soc, "PR_TEST_NO_SERIAL_PORT", None, Some(&folders), 99, 1, &[], &[], 10, &OutputFormat::Text).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("'flash test' 本次不支持"), "{error}");
        assert!(!error.contains("script 分区容量"), "不能走到 F101 脚本构建：{error}");

        let error = cmd_flash_dump(soc, "PR_TEST_NO_SERIAL_PORT", None, Some("0x0"), Some("16"), None, "out.bin", 10, &OutputFormat::Text).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("F101 暂不支持 flash dump"), "{error}");

        let file = dir.path().join("payload.bin");
        std::fs::write(&file, vec![0u8; 16]).unwrap();
        let error = cmd_flash_raw(
            soc,
            "PR_TEST_NO_SERIAL_PORT",
            "0x1000",
            file.to_str().unwrap(),
            false,
            false,
            false,
            None,
            true,
            10,
            &OutputFormat::Text,
        )
        .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("F101 暂不支持 flash raw"), "{error}");

        let storage = crate::storage_args::StorageArgs {
            clear_kv: true,
            ..Default::default()
        };
        let error = cmd_flash_storage(soc, "PR_TEST_NO_SERIAL_PORT", None, None, true, 99, 10, &OutputFormat::Text, &storage).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("F101 暂不支持"), "{error}");
    }

    /// `soc info` 对 F101 走固件包展示（文本）并输出同一份包视图的 JSON。
    #[test]
    fn soc_info_handles_f101_without_legacy_fields() {
        let dir = tempfile::tempdir().unwrap();
        let soc = write_f101_soc(dir.path(), true);
        let soc = soc.to_str().unwrap();
        crate::cmd_soc::cmd_soc_info(soc, &OutputFormat::Text).expect("F101 soc info 文本输出");
        crate::cmd_soc::cmd_soc_info(soc, &OutputFormat::Json).expect("F101 soc info JSON 输出");
        let package = F101Package::load_from_soc(soc).unwrap();
        assert_eq!(package.chip_type(), "f101s3");
        assert_eq!(package.firmware_type(), 101);
        assert_eq!(package.source_id(), Some("f101-cli-test"), "source 必须从 app.img 的启动行提取");
        assert_eq!(package.partitions().len(), 5);
        assert_eq!(package.images().len(), 3);
    }

    /// 真实 SDK F101 包的只读回归（不存在则跳过）：bootloader/app 双镜像包可直接 Run，全程内存，不访问硬件。
    #[test]
    fn real_f101_sdk_soc_is_readable_without_hardware() {
        const REAL_SOC: &str = r"D:\github\luatos-sdk-f101s3\soc_types\F101S3\101\LuatOS-SoC_V1001_F101S3_101.soc";
        if !std::path::Path::new(REAL_SOC).exists() {
            eprintln!("Skipping: {REAL_SOC} not found");
            return;
        }
        crate::cmd_soc::cmd_soc_info(REAL_SOC, &OutputFormat::Text).expect("真实包 soc info");
        let mut archive = SocArchive::open(REAL_SOC).expect("打开真实 F101 包");
        let package = F101Package::load(&mut archive).expect("加载真实 F101 包");
        assert_eq!(package.images().len(), 2, "当前 SDK 的 S3 包只有 bootloader/app 两个镜像");
        assert!(package.image("script").is_none(), "脚本分区由刷机时合成的 LuaDB 写入，包内没有镜像");
        assert!(package.image("res").is_none(), "reserved 不是 res，不应有 res 镜像");
        package.require_run_images().expect("当前双镜像 S3 包可直接 Run");

        assert_eq!(
            f101_script_overlay(&package, None, 99).expect("无脚本目录时不需要构建"),
            None,
            "没有 --script 时返回 None，由 workflow 决定是否写脚本分区"
        );

        // --script 只含用户目录条目：固件的 sys/sysplus 不再打包进脚本分区。
        assert_real_f101_user_script_replaces_package_script(REAL_SOC);
    }

    fn write_zero_capacity_soc(dir: &std::path::Path, chip: &str) -> std::path::PathBuf {
        let path = dir.join(format!("{chip}.soc"));
        let info = serde_json::json!({
            "version": 1,
            "chip": {"type": chip},
            "rom": {"file": "rom.bin", "fs": {"script": {"size": 0, "bkcrc": false}}},
            "script": {"file": "script.bin", "bitw": 32, "use-luac": true, "use-debug": true},
            "download": {"script_addr": "2B1000"}
        });
        let source = dir.join("soc-source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("info.json"), info.to_string()).unwrap();
        luatos_soc::pack_soc_zip(&source, path.to_str().unwrap()).unwrap();
        path
    }

    #[test]
    fn bk7258_script_debug_override_reaches_compiler_before_serial_connection() {
        let dir = tempfile::tempdir().unwrap();
        let soc = write_zero_capacity_soc(dir.path(), "bk72xx");
        let source = "local named_debug_variable = 42\nlocal function named_debug_function(value)\n return value + named_debug_variable\nend\nreturn named_debug_function(1)\n";
        let scripts = dir.path().join("lua");
        std::fs::create_dir(&scripts).unwrap();
        std::fs::write(scripts.join("main.lua"), source).unwrap();
        let folders = vec![scripts.to_str().unwrap().to_string()];
        let mut sizes = Vec::new();
        for mode in [0, 99] {
            let error = cmd_flash_partition(
                "script",
                soc.to_str().unwrap(),
                "PR_TEST_NO_SERIAL_PORT",
                Some(&folders),
                mode,
                10,
                &OutputFormat::Text,
                &ResetArgs::default(),
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("超过分区容量（0 字节"), "{error}");
            let size = error.strip_prefix("脚本镜像大小（").unwrap().split(' ').next().unwrap().parse::<usize>().unwrap();
            sizes.push(size);
        }
        assert!(sizes[0] < sizes[1], "CLI 的 0/99 级别必须到达 BK7258 编译后端: {sizes:?}");
    }

    #[test]
    fn xt804_full_flash_builds_script_and_checks_capacity_before_serial_connection() {
        let dir = tempfile::tempdir().unwrap();
        let soc = write_zero_capacity_soc(dir.path(), "air6208");
        let scripts = dir.path().join("lua");
        std::fs::create_dir(&scripts).unwrap();
        std::fs::write(scripts.join("main.lua"), b"print('hi')").unwrap();
        let folders = vec![scripts.to_str().unwrap().to_string()];
        let reset = ResetArgs::default();
        let error = cmd_flash_run(soc.to_str().unwrap(), "PR_TEST_NO_SERIAL_PORT", None, Some(&folders), 0, 10, &OutputFormat::Text, &reset, 0).unwrap_err();
        assert!(error.to_string().contains("超过分区容量（0 字节"), "{error}");
        let error = cmd_flash_test(
            soc.to_str().unwrap(),
            "PR_TEST_NO_SERIAL_PORT",
            None,
            Some(&folders),
            0,
            1,
            &[],
            &[],
            10,
            &OutputFormat::Text,
        )
        .unwrap_err();
        assert!(error.to_string().contains("超过分区容量（0 字节"), "{error}");
    }

    #[test]
    fn script_folders_present_requires_non_empty_list() {
        let script = vec!["tmp-script".to_string()];
        assert!(script_folders_present(Some(&script)));
        assert!(!script_folders_present(None));
        assert!(!script_folders_present(Some(&[])));
    }

    /// 每个已知芯片族都必须在 family_flash_supported 中有明确归属（真=可刷机，假=明确不支持）。
    #[test]
    fn family_flash_supported_covers_all_known_families() {
        assert!(family_flash_supported(ChipFamily::Bk72xx));
        assert!(family_flash_supported(ChipFamily::Xt804));
        assert!(family_flash_supported(ChipFamily::Ccm4211));
        assert!(family_flash_supported(ChipFamily::Ec718));
        assert!(family_flash_supported(ChipFamily::Rda8910));
        assert!(family_flash_supported(ChipFamily::Esp32c3));
        assert!(family_flash_supported(ChipFamily::Esp32s3));
        assert!(family_flash_supported(ChipFamily::F101), "F101 走 workflow 分发");
        assert!(!family_flash_supported(ChipFamily::Air6201));
        assert!(!family_flash_supported(ChipFamily::Unknown));
    }

    /// family_flash_supported 与 cmd_flash_run 的 Unsupported 文案一致（Unknown 族必须被拒绝）。
    #[test]
    fn unknown_family_is_rejected_by_flash_run_support_check() {
        assert!(!family_flash_supported(ChipFamily::Unknown));
    }

    #[test]
    fn evaluate_outcome_marks_missing_keyword() {
        let all_lines = vec!["Boot OK".to_string(), "READY token".to_string()];
        let keywords = vec!["READY".to_string(), "LuatOS@".to_string()];

        let outcome = keyword::evaluate_outcome(&keywords, &[], |kw| all_lines.iter().any(|line| line.contains(kw)));
        assert!(!outcome.all_passed);
        assert_eq!(outcome.pass_results, vec![("READY".to_string(), true), ("LuatOS@".to_string(), false),]);
        assert_eq!(outcome.missing_keywords, vec!["LuatOS@".to_string()]);
    }

    #[test]
    fn evaluate_outcome_passes_when_all_found() {
        let all_lines = vec!["Boot LuatOS@ READY".to_string()];
        let keywords = vec!["READY".to_string(), "LuatOS@".to_string()];

        let outcome = keyword::evaluate_outcome(&keywords, &[], |kw| all_lines.iter().any(|line| line.contains(kw)));
        assert!(outcome.all_passed);
        assert_eq!(outcome.missing_keywords, Vec::<String>::new());
    }

    #[test]
    fn evaluate_outcome_fast_fails_when_fail_keyword_matched() {
        let all_lines = vec!["panic: assert failed".to_string(), "LuatOS@ ready".to_string()];
        let pass_keywords = vec!["LuatOS@".to_string()];
        let fail_keywords = vec!["panic".to_string(), "hardfault".to_string()];

        let outcome = keyword::evaluate_outcome(&pass_keywords, &fail_keywords, |kw| all_lines.iter().any(|line| line.contains(kw)));
        assert!(!outcome.all_passed);
        assert!(outcome.fast_failed);
        assert_eq!(outcome.matched_fail_keywords, vec!["panic".to_string()]);
    }

    #[test]
    fn evaluate_outcome_does_not_fast_fail_when_fail_keywords_unset() {
        let all_lines = vec!["LuatOS@ ready".to_string()];
        let pass_keywords = vec!["LuatOS@".to_string()];
        let fail_keywords = Vec::<String>::new();

        let outcome = keyword::evaluate_outcome(&pass_keywords, &fail_keywords, |kw| all_lines.iter().any(|line| line.contains(kw)));
        assert!(outcome.all_passed);
        assert!(!outcome.fast_failed);
        assert_eq!(outcome.matched_fail_keywords, Vec::<String>::new());
    }
}

/// Filesystem policy and script are prepared before opening a download session.
#[allow(clippy::too_many_arguments)]
pub fn cmd_flash_storage(
    soc: &str,
    port: &str,
    folders: Option<&[String]>,
    bin: Option<&str>,
    full: bool,
    luac_debug: u8,
    step: u8,
    format: &OutputFormat,
    args: &crate::storage_args::StorageArgs,
) -> anyhow::Result<()> {
    let before = std::fs::metadata(soc)?;
    let info = luatos_soc::read_soc_info(soc)?;
    let family = info.family();
    anyhow::ensure!(family != ChipFamily::D126, "Air8609W 暂不支持文件系统/FSKV 操作（--fs-mode / --fs-dir / --clear-kv）");
    anyhow::ensure!(!family.is_esp32(), "ESP32 暂不支持文件系统/FSKV 组合烧录选项（--fs-mode / --fs-dir / --clear-kv）");
    anyhow::ensure!(
        family != ChipFamily::F101,
        "F101 暂不支持 --fs-mode / --fs-dir / --clear-kv / --dry-run：请改用 flash flash-fs、flash clear-fs、flash clear-kv"
    );
    let command = if full { "flash.run" } else { "flash.script" };
    event::emit_message(format, command, MessageLevel::Info, "Preparing filesystem and validating partitions...")?;
    anyhow::ensure!(bin.is_none() || folders.is_none(), "--bin cannot be combined with --script");
    let script = if let Some(path) = bin {
        Some(std::fs::read(path)?)
    } else {
        build_script_overlay(folders, &info, family, luac_debug)?
    };
    if let Some(data) = &script {
        luatos_flash::script::validate_script_image_for_family(family, &info, data.len())?;
    }
    anyhow::ensure!(full || script.is_some(), "Script flashing requires --script or --bin");
    let storage = args.prepare(&info)?;
    let after = std::fs::metadata(soc)?;
    anyhow::ensure!(before.len() == after.len() && before.modified()? == after.modified()?, "SOC changed during preparation");
    if !args.dry_run {
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        event::install_cancel_handler(format, command, &cancel);
        let callback = make_progress_callback(format, command, step);
        luatos_flash::ccm4211::flash_ccm4211_storage(soc, port, &callback, cancel, script.as_deref(), full, &storage)?;
    }
    event::emit_result(
        format,
        command,
        "ok",
        serde_json::json!({"chip":info.chip.chip_type,"dry_run":args.dry_run,"fs_mode":args.fs_mode.as_deref().unwrap_or("preserve"),"clear_kv":args.clear_kv,"fs_bytes":storage.filesystem.as_ref().map(|(p,_)|p.size)}),
    )?;
    Ok(())
}
