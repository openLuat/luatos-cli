//! F101 顶层刷机编排：先 UART、必要时才 FEL 修 Bootloader，然后全部走 UART。
//!
//! 用户硬性流程（顺序不可调换）：
//! 1. 先释放 FEL 并让目标回到 Bootloader UART，发 `HELLO` 并按操作检查能力位；
//! 2. 只有「握手失败（无 Bootloader/超时）」或「缺少当前操作所需能力」才通过 FEL
//!    **只**更新 Bootloader 并读回校验，其他分区此时零写入；
//! 3. 随后复位回 UART，重新握手并再次确认能力，app/script/res/littlefs/kv 全部走 UART；
//! 4. 能力足够时不得访问 FEL；协议版本高于 2、端口打开失败等配置/兼容错误直接返回，不降级。
//!
//! 设备每成功 `COMMIT` 一个分区就进入 `COMMITTED`：除 `RESET` 外所有命令都返回
//! `BAD_SEQUENCE`（同一会话的 `HELLO` 仍会应答，`PARTINFO` 不行；换新会话号再 `HELLO`
//! 会被设备忽略，`phase` 不会因此改变），约 2 秒后还会自动启动。因此只要后面还有分区
//! 要写，就必须丢弃旧会话、重新打开串口、**真正复位**（EN 脉冲/断电/人工复位）再重新
//! 握手（[`Session::reenter_loader`]）；只换会话号清不掉 `COMMITTED`。
//! 启动验证则留在最后一次 `COMMIT` 的会话上。
//! 所有「复位 + 握手」都遵循「先打开串口、再 EN 脉冲」，避免漏掉复位后的第一轮 `HELLO`。
//!
//! `run`/`script`/`write_partition`/`erase_partition` 共用同一套入口策略；`bootloader_only`
//! 只走 FEL，不打开目标 UART。
//! 有控制器时全自动（CH3 EN / CH4 FEL）；没有控制器时在同一条命令里通过
//! [`ProgressCallback`] 给出人工操作提示并继续等待，而不是要求用户换一条命令。
//!
//! 启动证据只认 `F101_BOOT source=<source_id>` 与 `F101_UART_READY`；`F101CTL HASHFW`
//! 已停用，因此不作为任何判定条件。控制器/设备的 ACK 也不等于硬件状态，最终都以
//! UART HELLO 与 FEL 枚举复查为准。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use luatos_soc::{F101Package, SocArchive};
use serde::Serialize;

use crate::f101::controller::{ChannelPair, Controller, ResetControl, EN_FEL_HOLD, EN_PULSE};
use crate::f101::fel::{is_retryable, FelSelector};
use crate::f101::uart::{
    BootMarkers, EraseReport, HelloInfo, ProtocolVersionError, SerialLink, UartLoader, UartTiming, WriteReport, CAP_DEVICE_CONTROL, CAP_MAINTENANCE, CAP_PARTITION, DEFAULT_BAUD,
    SUPPORTED_BAUDS,
};
use crate::f101::RUN_REQUIRED_CAPABILITIES;
use crate::{FlashProgress, ProgressCallback};

// ─── 默认值与提示 ────────────────────────────────────────────────────────────

/// 握手总窗口：每一轮 `HELLO` 内部还有一个 15 秒的重发窗口。
///
/// 无控制器时这段时间完全靠人工 EN 复位/重新上电，30 秒太容易因为人慢而超时——
/// 一旦超时就会走 FEL 擦写 Bootloader，因此默认给足 120 秒。
pub const DEFAULT_UART_TIMEOUT: Duration = Duration::from_secs(120);
/// 等待 FEL 设备出现（自动或人工）的总窗口；同样覆盖人工按住 FEL 再复位的动作时间。
pub const DEFAULT_FEL_TIMEOUT: Duration = Duration::from_secs(120);
/// 复位后等待启动标记的窗口。
pub const DEFAULT_BOOT_TIMEOUT: Duration = Duration::from_secs(35);
/// 默认 EN 通道。
pub const DEFAULT_EN_CHANNEL: u8 = 3;
/// 默认 FEL 通道。
pub const DEFAULT_FEL_CHANNEL: u8 = 4;

/// 无控制器时，握手前的人工提示。
pub const PROMPT_UART_NO_CONTROLLER: &str = "无控制器：请保持 FEL 松开，手动 EN 复位或断电重新上电；本程序会持续握手，直到收到 Bootloader 的 HELLO";
/// 无控制器时，进入 FEL 的人工提示。
pub const PROMPT_FEL_MANUAL_ENTER: &str = "无控制器：请按住 FEL 触点，再手动 EN 复位或断电重新上电；检测到 1F3A:EFE8 后本工具会提示松开 FEL";
/// 检测到 FEL 设备后要求松手的提示（松手后还要复查设备仍在）。
pub const PROMPT_FEL_MANUAL_RELEASE: &str = "已检测到 F101 FEL 设备（1F3A:EFE8）：请松开 FEL 触点，本工具复查设备仍在后继续";
/// FEL 更新完成后要求人工复位回 UART 的提示。
pub const PROMPT_FEL_MANUAL_RESET: &str = "Bootloader 已通过 FEL 更新：请再次手动 EN 复位或断电重新上电，回到 Bootloader UART；本程序会继续握手";
/// 无 RESET 能力且没有控制器时，等待启动标记前的提示。
pub const PROMPT_BOOT_MANUAL_RESET: &str = "加载器不支持软件复位且没有控制器：请手动 EN 复位或断电重新上电，本工具等待 F101_BOOT 与 F101_UART_READY 标记";

/// 握手失败后的重试间隔（每轮 `HELLO` 自身还有重发窗口）。
const HANDSHAKE_RETRY: Duration = Duration::from_millis(50);
/// 人工进入 FEL 时的枚举轮询间隔。
const MANUAL_FEL_POLL: Duration = Duration::from_millis(250);
/// 人工松开 FEL 后的复查等待：给手指离开触点的时间。
const MANUAL_FEL_RELEASE_SETTLE: Duration = Duration::from_millis(800);

// ─── 选项与校验 ──────────────────────────────────────────────────────────────

/// 顶层刷机选项（CLI 直接填充）。
#[derive(Debug, Clone)]
pub struct F101Options {
    /// 目标 UART（烧录/日志口，8N1，DTR/RTS 低）。
    pub port: String,
    /// 握手后的传输速率；默认 115200，允许 1/2/6 Mbps。
    pub baud: u32,
    /// 外部光耦控制器串口（9600 8N1）；`None` 表示人工复位/进 FEL。
    pub control_port: Option<String>,
    /// 控制器 EN 通道（核心电源）。
    pub en_channel: u8,
    /// 控制器 FEL 通道。
    pub fel_channel: u8,
    /// FEL 的 USB 选择器（`bus:port`，如 `1:2-4-2`）；`None`/`auto` 表示自动。
    pub fel_device: Option<String>,
    /// 握手总窗口。
    pub uart_timeout: Duration,
    /// 等待 FEL 出现的窗口。
    pub fel_timeout: Duration,
    /// 复位后等待启动标记的窗口。
    pub boot_timeout: Duration,
    /// 串口加载器的主机时序（默认取参考主机；测试会缩短）。
    pub timing: UartTiming,
}

impl Default for F101Options {
    fn default() -> Self {
        Self {
            port: String::new(),
            baud: DEFAULT_BAUD,
            control_port: None,
            en_channel: DEFAULT_EN_CHANNEL,
            fel_channel: DEFAULT_FEL_CHANNEL,
            fel_device: None,
            uart_timeout: DEFAULT_UART_TIMEOUT,
            fel_timeout: DEFAULT_FEL_TIMEOUT,
            boot_timeout: DEFAULT_BOOT_TIMEOUT,
            timing: UartTiming::default(),
        }
    }
}

impl F101Options {
    /// 以目标串口建立默认选项。
    pub fn new(port: impl Into<String>) -> Self {
        Self {
            port: port.into(),
            ..Self::default()
        }
    }

    /// 带上控制器串口（自动复位/进 FEL）。
    pub fn with_control_port(mut self, port: impl Into<String>) -> Self {
        self.control_port = Some(port.into());
        self
    }

    /// 设置传输速率。
    pub fn with_baud(mut self, baud: u32) -> Self {
        self.baud = baud;
        self
    }

    /// 校验并生成不可变配置；所有格式错误都在访问硬件之前报出。
    pub fn validate(&self) -> Result<F101Config> {
        self.validate_with_port(true)
    }

    /// `bootloader_only` 只走 USB FEL，不打开目标 UART，因此允许省略目标串口。
    pub fn validate_bootloader_only(&self) -> Result<F101Config> {
        self.validate_with_port(false)
    }

    fn validate_with_port(&self, require_port: bool) -> Result<F101Config> {
        let port = self.port.trim();
        if require_port {
            ensure!(!port.is_empty(), "未指定 F101 目标串口（烧录/日志口，如 COM36）");
        }
        let control_port = self.control_port.as_deref().map(str::trim).filter(|value| !value.is_empty()).map(str::to_string);
        if let Some(control) = &control_port {
            ensure!(
                !control.eq_ignore_ascii_case(port),
                "控制器串口与目标串口不能是同一个端口（{port}）：控制器是 9600 8N1 的光耦板，目标口是 115200 8N1 烧录口"
            );
        }
        ensure!(
            SUPPORTED_BAUDS.contains(&self.baud),
            "不支持的 F101 串口速率 {}（仅支持 115200、1000000、2000000、6000000）",
            self.baud
        );
        let channels = ChannelPair::new(self.en_channel, self.fel_channel)?;
        let fel_device = self
            .fel_device
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"))
            .map(str::to_string);
        if let Some(selector) = fel_device.as_deref() {
            FelSelector::parse(Some(selector))?;
        }
        for (name, value) in [("uart_timeout", self.uart_timeout), ("fel_timeout", self.fel_timeout), ("boot_timeout", self.boot_timeout)] {
            ensure!(!value.is_zero(), "F101 {name} 必须大于 0");
        }
        Ok(F101Config {
            port: port.to_string(),
            baud: self.baud,
            control_port,
            channels,
            fel_device,
            uart_timeout: self.uart_timeout,
            fel_timeout: self.fel_timeout,
            boot_timeout: self.boot_timeout,
            timing: self.timing.clone(),
        })
    }
}

/// 校验后的选项：端口不同、通道合法且不同、速率受支持、FEL 选择器已解析。
#[derive(Debug, Clone)]
pub struct F101Config {
    /// 目标串口。
    pub port: String,
    /// 传输速率。
    pub baud: u32,
    /// 控制器串口。
    pub control_port: Option<String>,
    /// EN/FEL 通道。
    pub channels: ChannelPair,
    /// FEL USB 选择器。
    pub fel_device: Option<String>,
    /// 握手总窗口。
    pub uart_timeout: Duration,
    /// 等待 FEL 的窗口。
    pub fel_timeout: Duration,
    /// 启动标记窗口。
    pub boot_timeout: Duration,
    /// 串口时序。
    pub timing: UartTiming,
}

// ─── 请求 ────────────────────────────────────────────────────────────────────

/// 一次刷机请求。所有 `Some` 镜像都是调用方已经准备好的完整镜像字节。
#[derive(Debug, Clone)]
pub enum F101Request<'a> {
    /// 整包刷机：必要时 FEL 修 Bootloader，然后 UART 写 app/script/res 并验证启动。
    Run {
        /// 可选的 script 自定义完整镜像；`None` 时用固件包内镜像。
        script_overlay: Option<&'a [u8]>,
    },
    /// 只写 script 分区；`overlay` 为 `None` 时用固件包内镜像。
    Script {
        /// 自定义完整镜像（通常来自 `--script`）。
        overlay: Option<&'a [u8]>,
    },
    /// 写单个分区；`image` 为 `None` 时用固件包内镜像，自定义镜像只允许 script/kv/littlefs。
    WritePartition {
        /// 分区名。
        partition: &'a str,
        /// 自定义镜像。
        image: Option<&'a [u8]>,
    },
    /// 独立擦除 kv/littlefs。
    ErasePartitions {
        /// 分区名列表。
        partitions: &'a [&'a str],
    },
    /// 只通过 USB FEL 更新 Bootloader，不打开目标 UART。
    BootloaderOnly,
}

impl F101Request<'_> {
    /// 报告里的操作名。
    pub fn name(&self) -> &'static str {
        match self {
            Self::Run { .. } => "run",
            Self::Script { .. } => "script",
            Self::WritePartition { .. } => "write_partition",
            Self::ErasePartitions { .. } => "erase_partition",
            Self::BootloaderOnly => "bootloader_only",
        }
    }

    /// 本次操作需要的加载器能力。
    fn required_capabilities(&self) -> u32 {
        match self {
            Self::Run { .. } => RUN_REQUIRED_CAPABILITIES,
            Self::Script { .. } => CAP_PARTITION,
            Self::WritePartition { partition, .. } if *partition == "res" => CAP_PARTITION | CAP_MAINTENANCE,
            Self::WritePartition { .. } => CAP_PARTITION,
            Self::ErasePartitions { .. } => CAP_PARTITION,
            Self::BootloaderOnly => 0,
        }
    }
}

// ─── 报告 ────────────────────────────────────────────────────────────────────

/// 顶层刷机报告。所有字段都是实测证据，不做「应该成功」的推断。
#[derive(Debug, Clone, Serialize)]
pub struct F101Report {
    /// 操作名，见 [`F101Request::name`]。
    pub operation: String,
    /// 目标串口；`bootloader_only` 未指定目标 UART 时为空字符串。
    pub port: String,
    /// 实际握手/传输速率。
    pub baud: u32,
    /// 控制器串口（无控制器时为 `null`）。
    pub control_port: Option<String>,
    /// 控制器 EN 通道（核心电源）。
    pub en_channel: u8,
    /// 控制器 FEL 通道。
    pub fel_channel: u8,
    /// 固件包 source_id（启动标记比对用）。
    pub source_id: Option<String>,
    /// 是否通过 FEL 更新过 Bootloader。
    pub bootloader_updated: bool,
    /// Bootloader 回读校验是否通过（读回证据，不等于启动证据）。
    pub bootloader_readback_verified: bool,
    /// FEL 详情。
    pub fel: Option<FelRecord>,
    /// FEL 更新前的握手（没有握手时缺省）。
    pub hello_before_fel: Option<HelloRecord>,
    /// 实际用于写入的握手。
    pub hello: Option<HelloRecord>,
    /// 通过 UART 完成的分区写入（含设备读回证据）。
    pub writes: Vec<WriteRecord>,
    /// 独立擦除记录。
    pub erases: Vec<EraseRecord>,
    /// 启动证据（只有 `run` 会填）。
    pub boot: Option<BootRecord>,
    /// 控制器清理结果。
    pub cleanup: CleanupRecord,
}

impl F101Report {
    fn new(operation: &str, config: &F101Config, source_id: Option<String>) -> Self {
        Self {
            operation: operation.to_string(),
            port: config.port.clone(),
            baud: config.baud,
            control_port: config.control_port.clone(),
            en_channel: config.channels.en,
            fel_channel: config.channels.fel,
            source_id,
            bootloader_updated: false,
            bootloader_readback_verified: false,
            fel: None,
            hello_before_fel: None,
            hello: None,
            writes: Vec::new(),
            erases: Vec::new(),
            boot: None,
            cleanup: CleanupRecord::default(),
        }
    }
}

/// 一次握手的证据。
#[derive(Debug, Clone, Serialize)]
pub struct HelloRecord {
    /// 协议版本。
    pub protocol_version: u32,
    /// 应用上限。
    pub app_limit: u32,
    /// 已安装镜像大小。
    pub installed_size: u32,
    /// 能力字。
    pub capabilities: u32,
}

impl HelloRecord {
    fn from_hello(info: HelloInfo) -> Self {
        Self {
            protocol_version: info.protocol_version,
            app_limit: info.app_limit,
            installed_size: info.installed_size,
            capabilities: info.capabilities,
        }
    }
}

/// FEL 证据：芯片信息与实际入口。
#[derive(Debug, Clone, Serialize)]
pub struct FelRecord {
    /// BROM chip id（F101 为 0x00193700）。
    pub chip_id: u32,
    /// BROM 固件版本。
    pub firmware: u32,
    /// FEL 协议版本。
    pub protocol: u16,
    /// `controller`（控制器自动进入）或 `manual`（人工进入）。
    pub entered_by: String,
    /// Bootloader 是否已读回校验。
    pub readback_verified: bool,
}

/// 一次分区写入的证据。
#[derive(Debug, Clone, Serialize)]
pub struct WriteRecord {
    /// 分区名。
    pub partition: String,
    /// 镜像字节数。
    pub image_bytes: u32,
    /// 镜像 CRC32。
    pub image_crc32: u32,
    /// 实际传输编码。
    pub codec: String,
    /// 实际传输字节数。
    pub packed_bytes: u32,
    /// 每帧载荷。
    pub frame_bytes: usize,
    /// 设备整区读回是否通过。
    pub readback_verified: bool,
    /// 是否使用调用方提供的自定义镜像。
    pub custom: bool,
}

impl WriteRecord {
    fn from_report(report: WriteReport, custom: bool) -> Self {
        Self {
            partition: report.partition,
            image_bytes: report.image_size,
            image_crc32: report.image_crc32,
            codec: report.codec.name().to_string(),
            packed_bytes: report.packed_size,
            frame_bytes: report.frame_bytes,
            readback_verified: report.nor_readback_verified,
            custom,
        }
    }
}

/// 一次独立擦除的证据。
#[derive(Debug, Clone, Serialize)]
pub struct EraseRecord {
    /// 分区名。
    pub partition: String,
    /// 设备报告的擦除字节数。
    pub erased_bytes: u32,
    /// 设备首扇区读回是否全 `0xFF`。
    pub readback_verified: bool,
}

impl EraseRecord {
    fn from_report(report: EraseReport) -> Self {
        Self {
            partition: report.partition,
            erased_bytes: report.erased_bytes,
            readback_verified: report.first_sector_readback_verified,
        }
    }
}

/// 复位来源，用来区分启动证据的可信度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetSource {
    /// 设备自己的 `RESET` 命令（可选能力）。
    Device,
    /// 控制器 EN 脉冲。
    Controller,
    /// 人工 EN 复位/重新上电。
    Manual,
    /// 没有主动复位成功：设备在 `COMMIT` 后自行启动（约 2 秒），标记来自这次自动启动。
    Automatic,
}

/// 启动证据。
#[derive(Debug, Clone, Serialize)]
pub struct BootRecord {
    /// 期望的构建 source_id。
    pub source_id: String,
    /// `F101_BOOT source=` 实际值（已与期望比对）。
    pub boot_source: String,
    /// 是否捕获 `F101_UART_READY`。
    pub ready: bool,
    /// 复位来源。
    pub reset: ResetSource,
}

/// 控制器清理结果：所有路径都会尝试释放用过的通道。
#[derive(Debug, Clone, Default, Serialize)]
pub struct CleanupRecord {
    /// 尝试释放的通道。
    pub channels: Vec<u8>,
    /// 释放失败原因（空表示全部确认）。
    pub errors: Vec<String>,
}

/// FEL 身份信息（由后端读取）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct FelIdentity {
    /// BROM chip id。
    pub chip_id: u32,
    /// BROM 固件版本。
    pub firmware: u32,
    /// FEL 协议版本。
    pub protocol: u16,
}

// ─── 后端抽象 ────────────────────────────────────────────────────────────────

/// 编排依赖的硬件后端。生产实现是 [`F101Hardware`]，测试注入内存状态机。
pub trait FlashBackend {
    /// 打开目标 UART（固定 115200 8N1 握手）并返回加载器会话。
    fn open_loader(&mut self, port: &str, timing: &UartTiming) -> Result<Box<dyn LoaderSession>>;
    /// 打开控制器串口（9600 8N1）。
    fn open_controller(&mut self, port: &str) -> Result<Box<dyn ResetControl>>;
    /// 当前能否枚举并握手到 F101 FEL 设备（`1f3a:efe8`）。只读，不做任何写操作。
    ///
    /// `Ok(false)` 只表示「没有设备」；多设备歧义、选择器未命中是 fatal，必须立即返回错误；
    /// 枚举、打开（权限/占用）、版本握手失败用 [`crate::f101::FelProbeError`] 标成
    /// 可重试，调用方在窗口内继续轮询，超时返回最后一次错误。
    fn fel_present(&mut self, selector: Option<&str>) -> Result<bool>;
    /// 通过 FEL 烧录 Bootloader（内部完成握手、擦写与读回校验）。
    fn flash_bootloader(&mut self, package: &F101Package, image: &[u8], selector: Option<&str>, on_progress: &ProgressCallback, cancel: Arc<AtomicBool>) -> Result<FelIdentity>;
}

/// 串口加载器会话（生产实现是 [`UartLoader`]）。
pub trait LoaderSession {
    /// 握手。
    fn hello(&mut self) -> Result<HelloInfo>;
    /// 切换传输速率。
    fn select_baud(&mut self, baud: u32) -> Result<()>;
    /// 写固件包内的分区镜像（保留包内 SHA-256 校验）。
    fn write_partition(&mut self, package: &F101Package, partition: &str, image: &[u8], on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<WriteReport>;
    /// 写自定义完整镜像（只允许 script/kv/littlefs）。
    fn write_custom_partition(&mut self, package: &F101Package, partition: &str, image: &[u8], on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<WriteReport>;
    /// 独立擦除 kv/littlefs。
    fn erase_partition(&mut self, package: &F101Package, partition: &str, on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<EraseReport>;
    /// 软件复位（不操作 PD5）。
    fn software_reset(&mut self) -> Result<()>;
    /// 丢弃复位前的控制台内容，确保启动标记只可能来自本次启动。
    fn clear_console(&mut self);
    /// 等待启动标记。
    fn wait_for_boot(&mut self, expected_source: &str, timeout: Duration, cancel: &AtomicBool) -> Result<BootMarkers>;
}

/// 生产后端：真实串口 + 真实 USB FEL。
#[derive(Debug, Default, Clone, Copy)]
pub struct F101Hardware;

impl FlashBackend for F101Hardware {
    fn open_loader(&mut self, port: &str, timing: &UartTiming) -> Result<Box<dyn LoaderSession>> {
        let link = SerialLink::open(port, DEFAULT_BAUD).with_context(|| format!("打开 F101 目标串口 {port} 失败"))?;
        Ok(Box::new(UartLoader::with_timing(link, timing.clone())))
    }

    fn open_controller(&mut self, port: &str) -> Result<Box<dyn ResetControl>> {
        Ok(Box::new(Controller::open(port)?))
    }

    fn fel_present(&mut self, selector: Option<&str>) -> Result<bool> {
        crate::f101::fel::fel_present(selector)
    }

    fn flash_bootloader(&mut self, package: &F101Package, image: &[u8], selector: Option<&str>, on_progress: &ProgressCallback, cancel: Arc<AtomicBool>) -> Result<FelIdentity> {
        let version = crate::f101::flash_bootloader(package, image, selector, on_progress, cancel)?;
        Ok(FelIdentity {
            chip_id: version.id,
            firmware: version.firmware,
            protocol: version.protocol,
        })
    }
}

impl LoaderSession for UartLoader<SerialLink> {
    fn hello(&mut self) -> Result<HelloInfo> {
        UartLoader::hello(self)
    }

    fn select_baud(&mut self, baud: u32) -> Result<()> {
        UartLoader::select_baud(self, baud)
    }

    fn write_partition(&mut self, package: &F101Package, partition: &str, image: &[u8], on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<WriteReport> {
        UartLoader::write_partition(self, package, partition, image, on_progress, cancel)
    }

    fn write_custom_partition(&mut self, package: &F101Package, partition: &str, image: &[u8], on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<WriteReport> {
        UartLoader::write_custom_partition(self, package, partition, image, on_progress, cancel)
    }

    fn erase_partition(&mut self, package: &F101Package, partition: &str, on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<EraseReport> {
        UartLoader::erase_partition(self, package, partition, on_progress, cancel)
    }

    fn software_reset(&mut self) -> Result<()> {
        UartLoader::software_reset(self)
    }

    fn clear_console(&mut self) {
        // 复位前的控制台内容可能是上一轮启动的残留，不能当成本次启动证据。
        self.take_console();
    }

    fn wait_for_boot(&mut self, expected_source: &str, timeout: Duration, cancel: &AtomicBool) -> Result<BootMarkers> {
        UartLoader::wait_for_boot(self, expected_source, timeout, cancel)
    }
}

// ─── 刷机计划（全部在访问硬件前准备） ────────────────────────────────────────

/// 一次待写入的分区镜像。
struct PlannedWrite {
    partition: String,
    image: Vec<u8>,
    custom: bool,
}

/// 硬件前的准备结果：需要的镜像已经读完并通过包内校验。
struct Plan {
    /// `run`/`bootloader_only` 预先读好的 Bootloader 镜像；其他请求在需要 FEL 时才读。
    bootloader: Option<Vec<u8>>,
    writes: Vec<PlannedWrite>,
    erases: Vec<String>,
    /// 是否需要 UART（`bootloader_only` 不需要）。
    needs_uart: bool,
    /// 是否需要等待启动标记（只有 `run`）。
    verify_boot: bool,
}

impl Plan {
    fn prepare(request: &F101Request<'_>, package: &F101Package, archive: &mut SocArchive) -> Result<Self> {
        match request {
            F101Request::Run { script_overlay } => {
                package.require_run_images().context("F101 完整刷机需要固件包内的 bootloader/app/script/res 镜像")?;
                let source = package.info().source_id.as_deref().unwrap_or("").trim();
                ensure!(!source.is_empty(), "F101 固件包 info.json 缺少 source_id，无法核对启动标记 F101_BOOT source=<source_id>");
                // 整包（含 bootloader）在任何硬件动作之前读完并按元数据核对 SHA-256。
                let bootloader = package.image_bytes("bootloader", archive)?;
                let (script, script_custom) = match script_overlay {
                    Some(bytes) => (custom_image(package, "script", bytes)?, true),
                    None => (package.image_bytes("script", archive)?, false),
                };
                // 顺序固定：app → script（可选自定义镜像）→ res（UART 层负责 MAINTAIN）。
                let writes = vec![
                    PlannedWrite {
                        partition: "app".to_string(),
                        image: package.image_bytes("app", archive)?,
                        custom: false,
                    },
                    PlannedWrite {
                        partition: "script".to_string(),
                        image: script,
                        custom: script_custom,
                    },
                    PlannedWrite {
                        partition: "res".to_string(),
                        image: package.image_bytes("res", archive)?,
                        custom: false,
                    },
                ];
                Ok(Self {
                    bootloader: Some(bootloader),
                    writes,
                    erases: Vec::new(),
                    needs_uart: true,
                    verify_boot: true,
                })
            }
            F101Request::Script { overlay } => {
                let (image, custom) = match overlay {
                    Some(bytes) => (custom_image(package, "script", bytes)?, true),
                    None => (package.image_bytes("script", archive).context("F101 固件包缺少 script 镜像")?, false),
                };
                Ok(Self {
                    bootloader: None,
                    writes: vec![PlannedWrite {
                        partition: "script".to_string(),
                        image,
                        custom,
                    }],
                    erases: Vec::new(),
                    needs_uart: true,
                    verify_boot: false,
                })
            }
            F101Request::WritePartition { partition, image } => {
                let partition = *partition;
                ensure!(
                    matches!(partition, "app" | "script" | "kv" | "littlefs" | "res"),
                    "F101 只支持写 app/script/kv/littlefs/res 分区，收到 {partition}"
                );
                let (image, custom) = match image {
                    Some(bytes) => {
                        ensure!(
                            matches!(partition, "script" | "kv" | "littlefs"),
                            "自定义镜像只允许写 script/kv/littlefs；{partition} 必须使用固件包内镜像（保留包内 SHA-256 校验）"
                        );
                        (custom_image(package, partition, bytes)?, true)
                    }
                    None => (package.image_bytes(partition, archive).with_context(|| format!("F101 固件包缺少 {partition} 镜像"))?, false),
                };
                Ok(Self {
                    bootloader: None,
                    writes: vec![PlannedWrite {
                        partition: partition.to_string(),
                        image,
                        custom,
                    }],
                    erases: Vec::new(),
                    needs_uart: true,
                    verify_boot: false,
                })
            }
            F101Request::ErasePartitions { partitions } => {
                ensure!(!partitions.is_empty(), "至少指定一个要擦除的分区");
                for partition in partitions.iter() {
                    ensure!(matches!(*partition, "kv" | "littlefs"), "F101 只允许独立擦除 kv/littlefs，不能擦除 {partition}");
                }
                Ok(Self {
                    bootloader: None,
                    writes: Vec::new(),
                    erases: partitions.iter().map(|partition| (*partition).to_string()).collect(),
                    needs_uart: true,
                    verify_boot: false,
                })
            }
            F101Request::BootloaderOnly => Ok(Self {
                bootloader: Some(package.image_bytes("bootloader", archive).context("F101 固件包缺少 bootloader 镜像")?),
                writes: Vec::new(),
                erases: Vec::new(),
                needs_uart: false,
                verify_boot: false,
            }),
        }
    }
}

/// 自定义镜像的前置检查：非空且不超过分区容量（其余检查在 UART 层）。
fn custom_image(package: &F101Package, partition: &str, image: &[u8]) -> Result<Vec<u8>> {
    ensure!(!image.is_empty(), "自定义 {partition} 镜像为空");
    let meta = package.partition(partition).with_context(|| format!("F101 SOC 缺少分区 {partition}"))?;
    let len = u32::try_from(image.len()).context("自定义镜像长度超出 32 位")?;
    ensure!(len <= meta.size, "自定义 {partition} 镜像 {len} 字节超出分区容量 {} 字节", meta.size);
    Ok(image.to_vec())
}

// ─── 顶层入口 ────────────────────────────────────────────────────────────────

/// 用真实硬件执行一次刷机请求。
pub fn execute(
    backend: &mut dyn FlashBackend,
    request: F101Request<'_>,
    package: &F101Package,
    archive: &mut SocArchive,
    options: &F101Options,
    on_progress: &ProgressCallback,
    cancel: Arc<AtomicBool>,
) -> Result<F101Report> {
    let config = match request {
        // bootloader_only 不打开目标 UART，允许省略 --port；其余请求必须给出目标串口。
        F101Request::BootloaderOnly => options.validate_bootloader_only()?,
        _ => options.validate()?,
    };
    let plan = Plan::prepare(&request, package, archive)?;
    let mut report = F101Report::new(request.name(), &config, package.info().source_id.clone());
    let controller = match config.control_port.as_deref() {
        Some(port) => Some(backend.open_controller(port).with_context(|| format!("打开 F101 控制器串口 {port} 失败"))?),
        None => None,
    };
    let mut session = Session {
        backend,
        package,
        archive,
        config: &config,
        on_progress,
        cancel: Arc::clone(&cancel),
        required: request.required_capabilities(),
        plan,
        controller,
        loader: None,
        hello: None,
        report: &mut report,
    };
    let outcome = session.drive();
    let cleanup = session.release();
    drop(session);
    finish(report, outcome, cleanup, on_progress)
}

/// 成功/失败的收尾：清理错误一定要显式报告。
fn finish(report: F101Report, outcome: Result<()>, cleanup: Result<()>, on_progress: &ProgressCallback) -> Result<F101Report> {
    match outcome {
        Ok(()) => {
            if let Err(error) = cleanup {
                let message = format!("刷机完成，但控制器通道释放未确认：{error:#}");
                on_progress(&FlashProgress::done_err(&message));
                bail!("{message}");
            }
            on_progress(&FlashProgress::done_ok("F101 刷机完成"));
            Ok(report)
        }
        Err(error) => {
            let message = format!("F101 刷机失败：{error:#}");
            on_progress(&FlashProgress::done_err(&message));
            match cleanup {
                Ok(()) => Err(error),
                Err(cleanup) => Err(error.context(format!("控制器通道释放也未确认：{cleanup:#}"))),
            }
        }
    }
}

/// 整包刷机：必要时 FEL 只修 Bootloader，随后 UART 写 app/script/res 并验证启动标记。
pub fn run(package: &F101Package, archive: &mut SocArchive, options: &F101Options, on_progress: &ProgressCallback, cancel: Arc<AtomicBool>) -> Result<F101Report> {
    execute(&mut F101Hardware, F101Request::Run { script_overlay: None }, package, archive, options, on_progress, cancel)
}

/// 带自定义 script 完整镜像的整包刷机（其余分区仍用固件包内镜像）。
pub fn run_with_script(
    package: &F101Package,
    archive: &mut SocArchive,
    script_overlay: &[u8],
    options: &F101Options,
    on_progress: &ProgressCallback,
    cancel: Arc<AtomicBool>,
) -> Result<F101Report> {
    execute(
        &mut F101Hardware,
        F101Request::Run {
            script_overlay: Some(script_overlay),
        },
        package,
        archive,
        options,
        on_progress,
        cancel,
    )
}

/// 只写 script 分区；`overlay` 为 `None` 时用固件包内镜像。
pub fn script(
    package: &F101Package,
    archive: &mut SocArchive,
    overlay: Option<&[u8]>,
    options: &F101Options,
    on_progress: &ProgressCallback,
    cancel: Arc<AtomicBool>,
) -> Result<F101Report> {
    execute(&mut F101Hardware, F101Request::Script { overlay }, package, archive, options, on_progress, cancel)
}

/// 写单个分区；`image` 为 `None` 时用固件包内镜像。
pub fn write_partition(
    package: &F101Package,
    archive: &mut SocArchive,
    partition: &str,
    image: Option<&[u8]>,
    options: &F101Options,
    on_progress: &ProgressCallback,
    cancel: Arc<AtomicBool>,
) -> Result<F101Report> {
    execute(
        &mut F101Hardware,
        F101Request::WritePartition { partition, image },
        package,
        archive,
        options,
        on_progress,
        cancel,
    )
}

/// 独立擦除 kv/littlefs。
pub fn erase_partition(
    package: &F101Package,
    archive: &mut SocArchive,
    partitions: &[&str],
    options: &F101Options,
    on_progress: &ProgressCallback,
    cancel: Arc<AtomicBool>,
) -> Result<F101Report> {
    execute(
        &mut F101Hardware,
        F101Request::ErasePartitions { partitions },
        package,
        archive,
        options,
        on_progress,
        cancel,
    )
}

/// 只通过 USB FEL 更新 Bootloader（不碰 app/script/res，也不要求 UART 握手）。
pub fn bootloader_only(package: &F101Package, archive: &mut SocArchive, options: &F101Options, on_progress: &ProgressCallback, cancel: Arc<AtomicBool>) -> Result<F101Report> {
    execute(&mut F101Hardware, F101Request::BootloaderOnly, package, archive, options, on_progress, cancel)
}

// ─── 会话状态机 ──────────────────────────────────────────────────────────────

/// 握手结果：`Missing` 才允许走 FEL；协议不兼容在 `handshake` 里直接返回错误。
enum Handshake {
    Ready(HelloInfo),
    Missing(anyhow::Error),
}

struct Session<'a> {
    backend: &'a mut dyn FlashBackend,
    package: &'a F101Package,
    archive: &'a mut SocArchive,
    config: &'a F101Config,
    on_progress: &'a ProgressCallback,
    /// 与调用方共享的取消标志（FEL 烧录同样要能取消）。
    cancel: Arc<AtomicBool>,
    /// 当前操作需要的加载器能力。
    required: u32,
    plan: Plan,
    controller: Option<Box<dyn ResetControl>>,
    loader: Option<Box<dyn LoaderSession>>,
    hello: Option<HelloInfo>,
    report: &'a mut F101Report,
}

/// 一次对 FEL 探测的结论。
enum FelProbe {
    /// 枚举并握手到了可用设备。
    Present,
    /// 现在没有设备：正常的等待条件。
    Missing,
    /// 可重试的探测失败（枚举/打开/权限/占用/握手）：按「还没就绪」继续等。
    NotReady(anyhow::Error),
}

impl Session<'_> {
    /// 执行计划：UART 入口（含必要时的 FEL 修 Bootloader）→ 写入/擦除 → 启动验证。
    fn drive(&mut self) -> Result<()> {
        if !self.plan.needs_uart {
            return self.update_bootloader_via_fel();
        }
        self.connect_uart()?;
        let writes = std::mem::take(&mut self.plan.writes);
        let erases = std::mem::take(&mut self.plan.erases);
        // 每成功 COMMIT 一个分区，设备就停在 COMMITTED：除 RESET 外所有命令都返回
        // BAD_SEQUENCE，约 2 秒后还会自动启动。新会话号本身清不掉 COMMITTED，因此只要
        // 后面还有写入，就必须换一个 loader 会话并真正复位（丢弃旧会话 → 重新打开 UART
        // → EN 复位/人工提示 → HELLO → 切速）。
        let mut committed: Option<String> = None;
        for write in writes {
            if let Some(previous) = committed.take() {
                self.reenter_loader().with_context(|| format!("{previous} 分区已 COMMIT，重新握手以写入下一个分区时失败"))?;
            }
            committed = Some(write.partition.clone());
            self.write(write)?;
        }
        for partition in erases {
            if committed.take().is_some() {
                self.reenter_loader().with_context(|| format!("分区已 COMMIT，重新握手以擦除 {partition} 时失败"))?;
            }
            self.erase(&partition)?;
        }
        if self.plan.verify_boot {
            // 启动验证留在最后一次 COMMIT 的会话上：COMMITTED 只接受 RESET，RESET 之后
            // 同一条 UART 就是应用控制台，启动标记只会出现在这里。
            self.verify_boot()?;
        }
        Ok(())
    }

    /// 释放所有用过的控制器通道，并把结果写进报告。
    fn release(&mut self) -> Result<()> {
        let Some(controller) = self.controller.as_deref_mut() else {
            return Ok(());
        };
        let channels = controller.pending_channels();
        let result = controller.release_all();
        for channel in channels {
            if !self.report.cleanup.channels.contains(&channel) {
                self.report.cleanup.channels.push(channel);
            }
        }
        match &result {
            Ok(()) => self.emit(0.0, "控制器通道释放完成"),
            Err(error) => {
                self.report.cleanup.errors.push(format!("{error:#}"));
                self.emit(0.0, &format!("控制器通道释放失败：{error:#}"));
            }
        }
        result
    }

    fn emit(&self, percent: f32, message: &str) {
        (self.on_progress)(&FlashProgress::info("F101", percent, message));
    }

    fn open_loader(&mut self) -> Result<Box<dyn LoaderSession>> {
        self.backend.open_loader(&self.config.port, &self.config.timing).context("打开 F101 目标串口失败")
    }

    /// 让设备回到 Bootloader UART：有控制器就 EN 脉冲，没有就明确提示人工复位。
    fn enter_uart_mode(&mut self) -> Result<()> {
        let channels = self.config.channels;
        if self.controller.is_none() {
            self.emit(0.0, PROMPT_UART_NO_CONTROLLER);
            return Ok(());
        }
        self.emit(
            0.0,
            &format!("控制器复位到 UART：释放 CH{} FEL，CH{} EN 脉冲 {} ms", channels.fel, channels.en, EN_PULSE.as_millis()),
        );
        let controller = self.controller.as_deref_mut().expect("已判断存在控制器");
        controller.enter_uart(channels.en, channels.fel, &self.cancel).context("控制器复位到 UART 模式失败")
    }

    /// 在 `uart_timeout` 内反复握手；只有「没有应答」被认为是可恢复的握手失败。
    fn handshake(&mut self, loader: &mut dyn LoaderSession) -> Result<Handshake> {
        let deadline = Instant::now() + self.config.uart_timeout;
        self.emit(
            0.0,
            &format!("在 {} 秒内持续握手（{} 8N1，DTR/RTS 低）", self.config.uart_timeout.as_secs_f32(), self.config.port),
        );
        loop {
            check_cancel(&self.cancel)?;
            match loader.hello() {
                Ok(info) => return Ok(Handshake::Ready(info)),
                // 协议版本过高/为 0 是兼容性问题：直接返回，绝不降级去动 FEL。
                Err(error) if is_protocol_error(&error) => return Err(error),
                Err(error) => {
                    if Instant::now() >= deadline {
                        return Ok(Handshake::Missing(error));
                    }
                    std::thread::sleep(HANDSHAKE_RETRY);
                }
            }
        }
    }

    /// UART 优先：握手成功且能力足够时完全不碰 FEL；否则只通过 FEL 更新 Bootloader。
    fn connect_uart(&mut self) -> Result<()> {
        let required = self.required;
        // 先打开串口：端口打不开只是配置错误，直接返回，连 EN 复位都不做。
        // 打开必须先于 EN 脉冲，否则复位后到主机开始读之间的 HELLO 会漏掉。
        let mut loader = self.open_loader()?;
        self.enter_uart_mode()?;
        let reason = match self.handshake(&mut *loader)? {
            // 能力足够：直接走 UART，绝不访问 FEL。
            Handshake::Ready(info) if info.supports(required) => return self.adopt_loader(loader, info),
            Handshake::Ready(info) => {
                let reason = format!("缺少{}", missing_text(&info, required));
                self.emit(0.0, &format!("F101 加载器能力不足（{reason}），将通过 FEL 只更新 Bootloader"));
                self.report.hello_before_fel = Some(HelloRecord::from_hello(info));
                reason
            }
            Handshake::Missing(error) => {
                let reason = format!("{error:#}");
                self.emit(0.0, &format!("未收到 F101 串口加载器握手（{reason}），将通过 FEL 只更新 Bootloader"));
                reason
            }
        };
        // 设备马上要复位，先放开串口；重新握手时按「先打开、再 EN」的顺序重来。
        drop(loader);
        self.update_bootloader_via_fel()?;
        self.reenter_loader().with_context(|| format!("FEL 更新 Bootloader 后重新握手失败（原始原因：{reason}）"))
    }

    /// 重新建立 loader 会话：丢弃旧会话 → 打开新 UART → EN 复位/人工提示 → HELLO → 复核能力 → 切速。
    ///
    /// COMMITTED 只能靠真正复位解除（`RESET`、EN 脉冲/断电、或人工复位）：设备会忽略
    /// 不同会话号的 `HELLO`，所以这一步必须带复位；只换会话号是无效的。
    /// FEL 更新 Bootloader 之后的回连也复用它。
    fn reenter_loader(&mut self) -> Result<()> {
        // 旧会话已经不可用；同一个串口也不能同时打开两次，所以先丢掉再打开。
        self.loader = None;
        let mut loader = self.open_loader()?;
        self.enter_uart_mode()?;
        self.emit(0.0, "重新握手：等待 F101 串口加载器 HELLO");
        let info = match self.handshake(&mut *loader)? {
            Handshake::Ready(info) => info,
            Handshake::Missing(error) => bail!(
                "{} 秒内没等到 F101 串口加载器重新握手（{error:#}）：请确认设备已复位回 Bootloader",
                self.config.uart_timeout.as_secs_f32()
            ),
        };
        ensure!(
            info.supports(self.required),
            "重新握手后加载器仍缺少{}（能力字 0x{:08X}），后续分区不再写入",
            missing_text(&info, self.required),
            info.capabilities
        );
        self.adopt_loader(loader, info)
    }

    /// 采用已握手的加载器：切速并记录证据。
    fn adopt_loader(&mut self, mut loader: Box<dyn LoaderSession>, info: HelloInfo) -> Result<()> {
        loader.select_baud(self.config.baud).context("切换 F101 串口速率失败")?;
        self.emit(
            0.0,
            &format!(
                "F101 串口加载器就绪：协议 v{}，能力字 0x{:08X}，速率 {}",
                info.protocol_version, info.capabilities, self.config.baud
            ),
        );
        self.report.hello = Some(HelloRecord::from_hello(info));
        self.loader = Some(loader);
        self.hello = Some(info);
        Ok(())
    }

    /// 需要时才读 Bootloader 镜像（`run`/`bootloader_only` 已在硬件前读好）。
    fn bootloader_image(&mut self) -> Result<Vec<u8>> {
        if let Some(image) = self.plan.bootloader.take() {
            return Ok(image);
        }
        self.package
            .image_bytes("bootloader", self.archive)
            .context("F101 固件包缺少可用的 Bootloader 镜像，无法通过 FEL 更新 Bootloader")
    }

    /// 通过 FEL 更新 Bootloader：只写这一个分区，写前先确认 FEL 真的枚举到。
    fn update_bootloader_via_fel(&mut self) -> Result<()> {
        let image = self.bootloader_image()?;
        let selector = self.config.fel_device.clone();
        let channels = self.config.channels;
        let manual = self.controller.is_none();

        if manual {
            self.emit(0.0, PROMPT_FEL_MANUAL_ENTER);
            self.wait_manual_fel(selector.as_deref())?;
        } else {
            self.emit(
                0.0,
                &format!(
                    "控制器进入 FEL：释放 CH{} FEL → CH{} EN ON {} ms → CH{} FEL ON → CH{} EN OFF → 轮询 1F3A:EFE8",
                    channels.fel,
                    channels.en,
                    EN_FEL_HOLD.as_millis(),
                    channels.fel,
                    channels.en
                ),
            );
            let backend = &mut *self.backend;
            let mut detect = || backend.fel_present(selector.as_deref());
            let controller = self.controller.as_deref_mut().expect("已判断存在控制器");
            controller
                .enter_fel(channels.en, channels.fel, &mut detect, self.config.fel_timeout, &self.cancel)
                .context("控制器进入 FEL 失败（控制器 ACK 不代表硬件状态，必须枚举到 1F3A:EFE8）")?;
            self.emit(0.0, "FEL 设备已枚举并复查释放成功");
        }

        self.emit(0.0, "FEL 在线：只更新 Bootloader（app/script/res 零写入），写完读回整包核对 SHA-256");
        let identity = self
            .backend
            .flash_bootloader(self.package, &image, selector.as_deref(), self.on_progress, Arc::clone(&self.cancel))
            .context("通过 FEL 更新 F101 Bootloader 失败")?;
        self.report.bootloader_updated = true;
        self.report.bootloader_readback_verified = true;
        self.report.fel = Some(FelRecord {
            chip_id: identity.chip_id,
            firmware: identity.firmware,
            protocol: identity.protocol,
            entered_by: if manual { "manual" } else { "controller" }.to_string(),
            readback_verified: true,
        });
        self.emit(0.0, "Bootloader 已写入并读回校验通过");

        // FEL 触点会短路 NOR 片选，必须松开后才能继续用 UART/NOR。
        self.release_controller()?;
        if manual {
            self.emit(0.0, PROMPT_FEL_MANUAL_RESET);
        }
        Ok(())
    }

    /// 无控制器时等待人工进入 FEL：检测到设备后提示松手，复查仍在才继续。
    ///
    /// 探测错误的分类与自动路径一致：可重试（枚举/打开/权限/占用/握手）在窗口内继续轮询，
    /// 超时把最后一次错误带出来；fatal（多设备/选择器未命中）立即冒泡。
    fn wait_manual_fel(&mut self, selector: Option<&str>) -> Result<()> {
        let deadline = Instant::now() + self.config.fel_timeout;
        let mut last_error: Option<anyhow::Error> = None;
        loop {
            check_cancel(&self.cancel)?;
            match self.probe_fel(selector)? {
                FelProbe::Present => {
                    self.emit(0.0, PROMPT_FEL_MANUAL_RELEASE);
                    sleep_with_cancel(MANUAL_FEL_RELEASE_SETTLE, &self.cancel);
                    match self.probe_fel(selector)? {
                        FelProbe::Present => return Ok(()),
                        FelProbe::Missing => self.emit(0.0, "松开 FEL 后 FEL 设备消失：请重新按住 FEL，再手动 EN 复位或重新上电"),
                        FelProbe::NotReady(error) => {
                            self.emit(0.0, &format!("松开 FEL 后复查 FEL 设备失败（{error:#}），继续等待"));
                            last_error = Some(error);
                        }
                    }
                }
                FelProbe::Missing => {}
                FelProbe::NotReady(error) => last_error = Some(error),
            }
            if Instant::now() >= deadline {
                let message = format!(
                    "{} 秒内未检测到 F101 FEL 设备（1F3A:EFE8）：请按住 FEL 后手动 EN 复位或断电重新上电（本工具不会操作 PD5）",
                    self.config.fel_timeout.as_secs_f32()
                );
                // 超时也要带上最后一次探测错误，不能只剩一句「没出现」。
                return Err(match last_error {
                    Some(error) => error.context(message),
                    None => anyhow::anyhow!(message),
                });
            }
            sleep_with_cancel(MANUAL_FEL_POLL, &self.cancel);
        }
    }

    /// 探测一次 FEL：fatal 直接返回 `Err`，可重试失败折成 [`FelProbe::NotReady`]。
    fn probe_fel(&mut self, selector: Option<&str>) -> Result<FelProbe> {
        match self.backend.fel_present(selector) {
            Ok(true) => Ok(FelProbe::Present),
            Ok(false) => Ok(FelProbe::Missing),
            Err(error) if is_retryable(&error) => Ok(FelProbe::NotReady(error)),
            Err(error) => Err(error),
        }
    }

    /// 显式中途清理控制器（FEL 之后、UART 握手之前必须松开 FEL）。
    fn release_controller(&mut self) -> Result<()> {
        let Some(controller) = self.controller.as_deref_mut() else {
            return Ok(());
        };
        let channels = controller.pending_channels();
        let result = controller.release_all();
        for channel in channels {
            if !self.report.cleanup.channels.contains(&channel) {
                self.report.cleanup.channels.push(channel);
            }
        }
        match result {
            Ok(()) => {
                self.emit(0.0, "控制器通道已释放");
                Ok(())
            }
            Err(error) => {
                self.report.cleanup.errors.push(format!("{error:#}"));
                Err(error.context("控制器通道释放失败"))
            }
        }
    }

    fn write(&mut self, write: PlannedWrite) -> Result<()> {
        let record = {
            let loader = self.loader.as_mut().context("尚未建立 F101 串口加载器会话")?;
            let result = if write.custom {
                loader.write_custom_partition(self.package, &write.partition, &write.image, self.on_progress, &self.cancel)
            } else {
                loader.write_partition(self.package, &write.partition, &write.image, self.on_progress, &self.cancel)
            };
            let report = result.with_context(|| format!("写入 F101 {} 分区失败，后续分区不再写入", write.partition))?;
            WriteRecord::from_report(report, write.custom)
        };
        self.emit(100.0, &format!("{} 已写入并读回核对", record.partition));
        self.report.writes.push(record);
        Ok(())
    }

    fn erase(&mut self, partition: &str) -> Result<()> {
        let record = {
            let loader = self.loader.as_mut().context("尚未建立 F101 串口加载器会话")?;
            let report = loader
                .erase_partition(self.package, partition, self.on_progress, &self.cancel)
                .with_context(|| format!("擦除 F101 {partition} 分区失败，后续分区不再操作"))?;
            EraseRecord::from_report(report)
        };
        self.emit(100.0, &format!("{} 已擦除", record.partition));
        self.report.erases.push(record);
        Ok(())
    }

    /// 复位并等待 `F101_BOOT source=<source_id>` 与 `F101_UART_READY`。
    ///
    /// 优先设备 `RESET`（可选能力），否则用控制器 EN 脉冲，最后才是人工复位。
    /// `RESET` 失败不算致命：设备在 `COMMIT` 后本来就会自动启动，标记照样是有效证据，
    /// 但报告必须如实写成「自动启动」，不能冒充 RESET 成功。
    fn verify_boot(&mut self) -> Result<()> {
        let source = self
            .report
            .source_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .context("F101 固件包缺少 source_id，无法核对启动标记")?;
        let mut loader = self.loader.take().context("尚未建立 F101 串口加载器会话")?;
        let hello = self.hello.context("尚未与 F101 串口加载器握手")?;
        // 先清掉复位前的控制台内容，避免把上一轮启动的标记当成本次证据。
        loader.clear_console();
        let reset = if hello.supports(CAP_DEVICE_CONTROL) {
            self.emit(0.0, "请求设备软件复位（RESET），等待 F101_BOOT 与 F101_UART_READY");
            match loader.software_reset() {
                Ok(()) => ResetSource::Device,
                Err(error) => {
                    self.emit(0.0, &format!("设备软件复位（RESET）失败：{error:#}；设备在 COMMIT 后约 2 秒会自动启动，继续等待启动标记"));
                    ResetSource::Automatic
                }
            }
        } else if self.controller.is_some() {
            self.emit(0.0, "加载器不支持 RESET：用控制器 EN 脉冲复位，等待开始标记");
            let channels = self.config.channels;
            let controller = self.controller.as_deref_mut().expect("已判断存在控制器");
            controller.enter_uart(channels.en, channels.fel, &self.cancel).context("控制器复位失败")?;
            ResetSource::Controller
        } else {
            self.emit(0.0, PROMPT_BOOT_MANUAL_RESET);
            ResetSource::Manual
        };
        let markers = loader
            .wait_for_boot(&source, self.config.boot_timeout, &self.cancel)
            .with_context(|| format!("等待 F101 启动标记失败（source={source}）"))?;
        self.emit(
            100.0,
            &format!(
                "启动证据：F101_BOOT source={} 且 F101_UART_READY（复位来源 {}）",
                markers.boot_source,
                match reset {
                    ResetSource::Device => "设备 RESET",
                    ResetSource::Controller => "控制器 EN",
                    ResetSource::Manual => "人工复位",
                    ResetSource::Automatic => "COMMIT 后自动启动（RESET 未成功）",
                }
            ),
        );
        self.report.boot = Some(BootRecord {
            source_id: source,
            boot_source: markers.boot_source,
            ready: markers.ready,
            reset,
        });
        self.loader = Some(loader);
        Ok(())
    }
}

// ─── 辅助 ────────────────────────────────────────────────────────────────────

/// 缺少的能力，用于错误信息（顺序固定）。
fn missing_capabilities(info: &HelloInfo, required: u32) -> Vec<&'static str> {
    let mut missing = Vec::new();
    if required & CAP_PARTITION != 0 && !info.supports(CAP_PARTITION) {
        missing.push("分区读写");
    }
    if required & CAP_MAINTENANCE != 0 && !info.supports(CAP_MAINTENANCE) {
        missing.push("res 维护写");
    }
    missing
}

/// `缺少分区读写/res 维护写（需要能力位 ...，设备 ...）`。
fn missing_text(info: &HelloInfo, required: u32) -> String {
    let missing = missing_capabilities(info, required);
    format!("{}（需要能力位 0x{required:08X}，设备能力字 0x{:08X}）", missing.join("、"), info.capabilities)
}

/// 协议版本错误必须被区分出来：它是兼容性问题，不能触发 FEL。
fn is_protocol_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<ProtocolVersionError>().is_some())
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("用户取消");
    }
    Ok(())
}

/// 可被取消打断的睡眠（取消后立即返回，由调用方检查标志）。
fn sleep_with_cancel(duration: Duration, cancel: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        std::thread::sleep((deadline - Instant::now()).min(Duration::from_millis(20)));
        if cancel.load(Ordering::Relaxed) {
            return;
        }
    }
}
#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::io::Write as _;
    use std::rc::Rc;
    use std::sync::Mutex;

    use sha2::{Digest, Sha256};

    use super::*;
    use crate::f101::controller::{ControllerLink, OP_OFF, OP_ON};
    use crate::f101::fel::FelProbeError;
    use crate::f101::uart::{partition_id, Codec, PARTITION_APP};

    /// 测试分区表：几何与 101 布局一致（16 MiB NOR，7 个分区连成整片）。
    const TEST_PARTITIONS: [(&str, u32, u32); 7] = [
        ("app", 0x020000, 0x380000),
        ("script", 0x3A0000, 0x380000),
        ("kv", 0xFF0000, 0x010000),
        ("littlefs", 0xE70000, 0x180000),
        ("bootloader", 0x000000, 0x020000),
        ("upgrade", 0x720000, 0x500000),
        ("res", 0xC20000, 0x250000),
    ];
    const FLASH_SIZE: u64 = 0x100_0000;
    const APP_LIMIT: u32 = 0x38_0000;
    const SOURCE_ID: &str = "f101-workflow-test";
    /// 完整能力：分区写 + res 维护写 + 设备 RESET。
    const FULL_CAPABILITIES: u32 = CAP_PARTITION | CAP_MAINTENANCE | CAP_DEVICE_CONTROL;
    /// 没有 RESET 能力（验证控制器/人工复位分支）。
    const NO_RESET_CAPABILITIES: u32 = CAP_PARTITION | CAP_MAINTENANCE;

    fn sha256_hex(data: &[u8]) -> String {
        format!("{:x}", Sha256::digest(data))
    }

    /// 最小 ZIP .soc：info.json + 需要的角色镜像。
    struct Fixture {
        _file: tempfile::NamedTempFile,
        package: F101Package,
        app: Vec<u8>,
        script: Vec<u8>,
        res: Vec<u8>,
        bootloader: Vec<u8>,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_images(&["bootloader", "app", "script", "res"])
        }

        fn with_images(names: &[&str]) -> Self {
            Self::build(names, Some(SOURCE_ID))
        }

        fn build(names: &[&str], source_id: Option<&str>) -> Self {
            let bootloader = b"bootloader-image-for-f101-workflow".to_vec();
            let app = vec![0x11u8; 8192];
            let script = b"script-image-for-f101-workflow".to_vec();
            let res = b"res-image-for-f101-workflow".to_vec();
            let files: [(&str, &str, &Vec<u8>); 4] = [
                ("bootloader", "bootloader.bin", &bootloader),
                ("app", "app.img", &app),
                ("script", "script.bin", &script),
                ("res", "default-regular.ttf", &res),
            ];
            let mut partitions = serde_json::Map::new();
            for (name, offset, size) in TEST_PARTITIONS {
                partitions.insert(name.to_string(), serde_json::json!({"offset": offset, "size": size}));
            }
            let images: Vec<serde_json::Value> = files
                .iter()
                .filter(|(partition, ..)| names.contains(partition))
                .map(|(partition, file, data)| {
                    let (_, offset, size) = TEST_PARTITIONS.iter().find(|(name, ..)| name == partition).expect("测试分区存在");
                    serde_json::json!({
                        "partition": partition,
                        "file": file,
                        "offset": offset,
                        "size": size,
                        "bytes": data.len(),
                        "sha256": sha256_hex(data),
                    })
                })
                .collect();
            let metadata = serde_json::json!({
                "format": "f101s3-partitioned-soc-v1",
                "firmware_type": 101,
                "chip": {"type": "f101s3"},
                "source_id": source_id,
                "flash_size": FLASH_SIZE,
                "partitions": partitions,
                "images": images,
            });

            let file = tempfile::NamedTempFile::new().unwrap();
            let mut writer = zip::ZipWriter::new(file.reopen().unwrap());
            let options = zip::write::SimpleFileOptions::default();
            writer.start_file("info.json", options).unwrap();
            writer.write_all(&serde_json::to_vec(&metadata).unwrap()).unwrap();
            for (partition, file_name, data) in files {
                if names.contains(&partition) {
                    writer.start_file(file_name, options).unwrap();
                    writer.write_all(data).unwrap();
                }
            }
            writer.finish().unwrap();
            let mut archive = SocArchive::open(file.path().to_str().unwrap()).unwrap();
            let package = F101Package::load(&mut archive).unwrap();
            Self {
                _file: file,
                package,
                app,
                script,
                res,
                bootloader,
            }
        }

        fn archive(&self) -> SocArchive {
            SocArchive::open(self._file.path().to_str().unwrap()).unwrap()
        }
    }

    // ─── 假后端 ───

    #[derive(Debug, Clone)]
    enum HelloReply {
        Info { capabilities: u32 },
        Missing,
        Protocol(u32),
    }

    #[derive(Debug, Clone)]
    struct LoaderScript {
        hello: HelloReply,
        /// 写这个分区时失败。
        fail_partition: Option<&'static str>,
        /// 失败时同时置位取消标志（模拟用户中途 Ctrl-C）。
        cancel_on_failure: bool,
        /// 设备 `RESET` 命令失败（验证「自动启动」兜底）。
        fail_reset: bool,
    }

    impl LoaderScript {
        fn uart(capabilities: u32) -> Self {
            Self {
                hello: HelloReply::Info { capabilities },
                fail_partition: None,
                cancel_on_failure: false,
                fail_reset: false,
            }
        }

        fn missing() -> Self {
            Self {
                hello: HelloReply::Missing,
                fail_partition: None,
                cancel_on_failure: false,
                fail_reset: false,
            }
        }

        fn protocol(version: u32) -> Self {
            Self {
                hello: HelloReply::Protocol(version),
                fail_partition: None,
                cancel_on_failure: false,
                fail_reset: false,
            }
        }

        fn fail_on(mut self, partition: &'static str) -> Self {
            self.fail_partition = Some(partition);
            self
        }

        fn cancel_on(mut self, partition: &'static str) -> Self {
            self.fail_partition = Some(partition);
            self.cancel_on_failure = true;
            self
        }

        fn reset_fails(mut self) -> Self {
            self.fail_reset = true;
            self
        }
    }

    #[derive(Debug, Clone)]
    struct RecordedWrite {
        partition: String,
        bytes: usize,
        custom: bool,
    }

    /// 一次 `fel_present` 探测的应答。
    #[derive(Debug, Clone, Copy, Default)]
    enum ProbeOutcome {
        /// 枚举并握手到设备。
        Present,
        /// 现在没有设备（正常的等待条件）。
        #[default]
        Missing,
        /// 可重试的探测失败（权限/占用/枚举/握手）：窗口内继续轮询。
        Retryable(&'static str),
        /// 立即上报（多设备歧义/选择器未命中）。
        Fatal(&'static str),
    }

    /// 后端与加载器共享的记录。
    ///
    /// `session`/`committed` 模拟真机 `loader/main.c` 的会话与阶段：
    /// - 不同会话号的帧会被设备忽略，旧会话立刻失效；
    /// - `HELLO` **不会**清 `phase`，`COMMITTED` 只能由 `RESET` 或断电/EN 复位（`ctl:<EN>:on`）解除，
    ///   换成新会话号重新 `HELLO` 也不行；
    /// - `COMMITTED` 状态下除 `RESET` 外的命令一律返回 BAD_SEQUENCE。
    #[derive(Default)]
    struct Log {
        loader_opens: usize,
        hello_calls: usize,
        bauds: Vec<u32>,
        writes: Vec<RecordedWrite>,
        erases: Vec<String>,
        resets: usize,
        boot_waits: Vec<String>,
        fel_probes: usize,
        bootloader_flashes: Vec<Vec<u8>>,
        fail_fel: bool,
        /// 逐次探测的应答；用完按 `probe_default` 应答。
        probes: VecDeque<ProbeOutcome>,
        /// 队列空时的默认探测应答。
        probe_default: ProbeOutcome,
        controller_frames: Vec<[u8; 4]>,
        /// 已完成 `writes.len()` 次分区写入后控制器不再应答（用于清理失败测试）。
        silent_after_writes: Option<usize>,
        /// 当前有效的 loader 会话号。
        session: u64,
        next_session: u64,
        /// 设备是否停在 COMMITTED（只有 RESET 或断电/EN 复位能清除）。
        committed: bool,
        /// 配了控制器：EN 复位可观察，`open_loader` 不再代替人工复位。
        has_controller: bool,
        /// 控制器 EN 通道：`ctl:<EN>:on` 等于断电重启，会清掉 COMMITTED。
        en_channel: u8,
        /// 关键动作顺序：`open@N` / `hello@N` / `ctl:3:on` / `write:app@N` / `reset@N` / `boot@N`。
        events: Vec<String>,
        cancel: Arc<AtomicBool>,
    }

    struct FakeBackend {
        log: Rc<RefCell<Log>>,
        scripts: VecDeque<LoaderScript>,
    }

    impl FakeBackend {
        fn new(scripts: Vec<LoaderScript>) -> Self {
            // 默认 FEL 一直可枚举：控制器进入 FEL 的 detect 与复查都成功。
            let log = Log {
                probe_default: ProbeOutcome::Present,
                en_channel: DEFAULT_EN_CHANNEL,
                ..Log::default()
            };
            Self {
                log: Rc::new(RefCell::new(log)),
                scripts: scripts.into(),
            }
        }

        fn cancel(&self) -> Arc<AtomicBool> {
            Arc::clone(&self.log.borrow().cancel)
        }

        fn frames(&self) -> Vec<(u8, u8)> {
            self.log.borrow().controller_frames.iter().map(|frame| (frame[1], frame[2])).collect()
        }

        fn next_script(&mut self) -> LoaderScript {
            if self.scripts.len() > 1 {
                self.scripts.pop_front().expect("长度已检查")
            } else {
                self.scripts.front().cloned().unwrap_or_else(|| LoaderScript::uart(FULL_CAPABILITIES))
            }
        }
    }

    impl FlashBackend for FakeBackend {
        fn open_loader(&mut self, _port: &str, _timing: &UartTiming) -> Result<Box<dyn LoaderSession>> {
            let script = self.next_script();
            let session_id = {
                let mut log = self.log.borrow_mut();
                log.loader_opens += 1;
                log.next_session += 1;
                let session_id = log.next_session;
                // 真机 `main.c`：换会话号只让旧会话失效（旧会话的帧被忽略），`HELLO` 不清 `phase`。
                log.session = session_id;
                if !log.has_controller {
                    // 手动模式没有控制器，人工复位这个物理动作没人能观察：按提示当作已复位。
                    log.committed = false;
                    log.events.push(format!("manual-reset@{session_id}"));
                }
                log.events.push(format!("open@{session_id}"));
                session_id
            };
            Ok(Box::new(FakeLoader {
                script,
                log: Rc::clone(&self.log),
                session_id,
            }))
        }

        fn open_controller(&mut self, _port: &str) -> Result<Box<dyn ResetControl>> {
            self.log.borrow_mut().has_controller = true;
            Ok(Box::new(Controller::with_timing(
                SharedController {
                    log: Rc::clone(&self.log),
                    inbound: VecDeque::new(),
                },
                controller_timing(),
            )))
        }

        fn fel_present(&mut self, _selector: Option<&str>) -> Result<bool> {
            let mut log = self.log.borrow_mut();
            log.fel_probes += 1;
            let outcome = log.probes.pop_front().unwrap_or(log.probe_default);
            match outcome {
                ProbeOutcome::Present => Ok(true),
                ProbeOutcome::Missing => Ok(false),
                ProbeOutcome::Retryable(message) => Err(FelProbeError::retryable(message).into()),
                ProbeOutcome::Fatal(message) => Err(FelProbeError::fatal(message).into()),
            }
        }

        fn flash_bootloader(
            &mut self,
            _package: &F101Package,
            image: &[u8],
            _selector: Option<&str>,
            _on_progress: &ProgressCallback,
            _cancel: Arc<AtomicBool>,
        ) -> Result<FelIdentity> {
            let mut log = self.log.borrow_mut();
            if log.fail_fel {
                bail!("模拟 FEL 烧录失败：Bootloader 未写入");
            }
            log.bootloader_flashes.push(image.to_vec());
            log.events.push("fel-flash".to_string());
            Ok(FelIdentity {
                chip_id: 0x0019_3700,
                firmware: 2,
                protocol: 1,
            })
        }
    }

    struct FakeLoader {
        script: LoaderScript,
        log: Rc<RefCell<Log>>,
        session_id: u64,
    }

    impl FakeLoader {
        /// 旧会话在设备重新握手后就失效了（真机不会再应答它的 HELLO）。
        fn check_session(&self) -> Result<()> {
            let log = self.log.borrow();
            ensure!(log.session == self.session_id, "模拟：会话 0x{:X} 已失效（设备已重新握手）", self.session_id);
            Ok(())
        }

        /// COMMITTED 状态下除 RESET 外的命令都返回 BAD_SEQUENCE。
        fn check_writable(&self) -> Result<()> {
            self.check_session()?;
            ensure!(!self.log.borrow().committed, "模拟：设备 phase=COMMITTED，除 RESET 外的命令都返回 BAD_SEQUENCE");
            Ok(())
        }

        fn note(&self, event: String) {
            self.log.borrow_mut().events.push(event);
        }

        fn record(&mut self, partition: &str, image: &[u8], custom: bool) -> Result<WriteReport> {
            self.check_writable()?;
            if self.script.fail_partition == Some(partition) {
                if self.script.cancel_on_failure {
                    self.log.borrow().cancel.store(true, Ordering::Relaxed);
                    bail!("用户取消");
                }
                bail!("模拟写入 {partition} 失败");
            }
            {
                let mut log = self.log.borrow_mut();
                log.writes.push(RecordedWrite {
                    partition: partition.to_string(),
                    bytes: image.len(),
                    custom,
                });
                // COMMIT 成功：设备进入 COMMITTED，只有 RESET 或断电/EN 复位能清除。
                log.committed = true;
                log.events.push(format!("write:{partition}@{}", self.session_id));
            }
            Ok(WriteReport {
                partition: partition.to_string(),
                partition_id: partition_id(partition).unwrap_or(PARTITION_APP),
                image_size: u32::try_from(image.len()).unwrap(),
                image_crc32: crc32fast::hash(image),
                codec: Codec::Raw,
                packed_size: u32::try_from(image.len()).unwrap(),
                frame_bytes: 1024,
                nor_readback_verified: true,
            })
        }
    }

    impl LoaderSession for FakeLoader {
        fn hello(&mut self) -> Result<HelloInfo> {
            self.log.borrow_mut().hello_calls += 1;
            self.check_session()?;
            match self.script.hello {
                HelloReply::Info { capabilities } => {
                    self.note(format!("hello@{}", self.session_id));
                    Ok(HelloInfo {
                        protocol_version: 2,
                        app_limit: APP_LIMIT,
                        installed_size: 0,
                        capabilities,
                    })
                }
                HelloReply::Missing => bail!("模拟：F101 串口加载器未应答 HELLO"),
                HelloReply::Protocol(version) => Err(ProtocolVersionError { version }.into()),
            }
        }

        fn select_baud(&mut self, baud: u32) -> Result<()> {
            self.check_writable()?;
            {
                let mut log = self.log.borrow_mut();
                log.bauds.push(baud);
                log.events.push(format!("baud@{}:{baud}", self.session_id));
            }
            Ok(())
        }

        fn write_partition(&mut self, _package: &F101Package, partition: &str, image: &[u8], _on_progress: &ProgressCallback, _cancel: &AtomicBool) -> Result<WriteReport> {
            self.record(partition, image, false)
        }

        fn write_custom_partition(&mut self, _package: &F101Package, partition: &str, image: &[u8], _on_progress: &ProgressCallback, _cancel: &AtomicBool) -> Result<WriteReport> {
            self.record(partition, image, true)
        }

        fn erase_partition(&mut self, _package: &F101Package, partition: &str, _on_progress: &ProgressCallback, _cancel: &AtomicBool) -> Result<EraseReport> {
            self.check_writable()?;
            {
                let mut log = self.log.borrow_mut();
                log.erases.push(partition.to_string());
                log.events.push(format!("erase:{partition}@{}", self.session_id));
            }
            Ok(EraseReport {
                partition: partition.to_string(),
                partition_id: partition_id(partition).unwrap_or(0),
                erased_bytes: 0x1_0000,
                first_sector_readback_verified: true,
            })
        }

        fn software_reset(&mut self) -> Result<()> {
            self.check_session()?;
            if self.script.fail_reset {
                bail!("模拟：设备 RESET 命令没有应答");
            }
            {
                let mut log = self.log.borrow_mut();
                log.resets += 1;
                log.committed = false;
                log.events.push(format!("reset@{}", self.session_id));
            }
            Ok(())
        }

        fn clear_console(&mut self) {}

        fn wait_for_boot(&mut self, expected_source: &str, _timeout: Duration, _cancel: &AtomicBool) -> Result<BootMarkers> {
            self.check_session()?;
            {
                let mut log = self.log.borrow_mut();
                log.boot_waits.push(expected_source.to_string());
                log.events.push(format!("boot@{}", self.session_id));
            }
            Ok(BootMarkers {
                boot_source: expected_source.to_string(),
                ready: true,
            })
        }
    }

    /// 控制器串口：把帧写进共享记录，并按通道回 ACK。
    struct SharedController {
        log: Rc<RefCell<Log>>,
        inbound: VecDeque<u8>,
    }

    impl ControllerLink for SharedController {
        fn write_all(&mut self, data: &[u8]) -> Result<()> {
            let frame: [u8; 4] = data.try_into().expect("控制器命令必须是 4 字节");
            let mut log = self.log.borrow_mut();
            log.controller_frames.push(frame);
            let op = match frame[2] {
                OP_ON => "on",
                OP_OFF => "off",
                _ => "other",
            };
            log.events.push(format!("ctl:{}:{op}", frame[1]));
            // 真机：EN ON 就是断电重启，`phase` 回到空闲——这是 COMMITTED 唯一的软复位解除方式。
            // `HELLO` 清不掉它，换新会话号也不行。
            if frame[1] == log.en_channel && frame[2] == OP_ON {
                log.committed = false;
            }
            // 指定的分区都写完以后控制器不再应答：只让清理阶段失败。
            let silent = log.silent_after_writes.is_some_and(|limit| log.writes.len() >= limit);
            // 兜底 OFF（0x00）没有应答。
            if silent || frame[2] == 0x00 {
                return Ok(());
            }
            let header = 0xB0u8;
            let state = if frame[2] == OP_ON { 1u8 } else { 0u8 };
            let checksum = header.wrapping_add(frame[1]).wrapping_add(state);
            self.inbound.extend([header, frame[1], state, checksum]);
            Ok(())
        }

        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            let count = buf.len().min(self.inbound.len());
            for slot in buf.iter_mut().take(count) {
                *slot = self.inbound.pop_front().expect("长度已检查");
            }
            Ok(count)
        }

        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn controller_timing() -> crate::f101::controller::ControllerTiming {
        crate::f101::controller::ControllerTiming {
            reply: Duration::from_millis(20),
            gap: Duration::ZERO,
            poll: Duration::from_millis(1),
            en_pulse: Duration::from_millis(5),
            en_fel_hold: Duration::from_millis(5),
            fel_release_settle: Duration::from_millis(1),
            fel_poll: Duration::from_millis(1),
        }
    }

    fn options(control: Option<&str>) -> F101Options {
        F101Options {
            port: "COM36".to_string(),
            baud: DEFAULT_BAUD,
            control_port: control.map(str::to_string),
            en_channel: 3,
            fel_channel: 4,
            fel_device: None,
            uart_timeout: Duration::from_millis(120),
            fel_timeout: Duration::from_millis(150),
            boot_timeout: Duration::from_millis(150),
            timing: UartTiming {
                response: Duration::from_millis(5),
                hello_window: Duration::from_millis(20),
                hello_interval: Duration::from_millis(2),
                commit: Duration::from_millis(20),
                poll: Duration::from_millis(1),
            },
        }
    }

    fn progress_log() -> (ProgressCallback, Arc<Mutex<Vec<FlashProgress>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&log);
        (Box::new(move |progress: &FlashProgress| sink.lock().unwrap().push(progress.clone())), log)
    }

    fn messages(log: &Arc<Mutex<Vec<FlashProgress>>>) -> Vec<String> {
        log.lock().unwrap().iter().map(|progress| progress.message.clone()).collect()
    }

    fn partitions(log: &Log) -> Vec<&str> {
        log.writes.iter().map(|write| write.partition.as_str()).collect()
    }

    /// 一个会话内的硬性顺序：先打开串口（`open@N`）→ EN 脉冲 → HELLO → 写分区。
    ///
    /// 「打开先于 EN」是关键：复位后到主机开始读之间的 HELLO 不能漏掉。
    fn assert_session_order(events: &[String], session: u64, partition: &str) {
        let position = |needle: &str| events.iter().position(|event| event == needle).unwrap_or_else(|| panic!("缺少事件 {needle}：{events:?}"));
        let open = position(&format!("open@{session}"));
        let en = events
            .iter()
            .enumerate()
            .skip(open)
            .find(|(_, event)| *event == "ctl:3:on")
            .map(|(index, _)| index)
            .unwrap_or_else(|| panic!("会话 {session} 没有 EN 脉冲：{events:?}"));
        let hello = position(&format!("hello@{session}"));
        let write = position(&format!("write:{partition}@{session}"));
        assert!(open < en, "必须先打开串口再 EN 复位：{events:?}");
        assert!(en < hello, "EN 复位之后才握手：{events:?}");
        assert!(hello < write, "握手之后才写分区：{events:?}");
    }

    /// 写分区之前的 EN 脉冲次数（每个新会话一次）。
    fn en_pulses(events: &[String]) -> usize {
        events.iter().filter(|event| *event == "ctl:3:on").count()
    }

    // ─── 能力足够：零 FEL ───

    #[test]
    fn run_uses_uart_only_when_capabilities_suffice() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("run 成功");

        assert!(!report.bootloader_updated, "能力足够时不得更新 Bootloader");
        assert!(report.fel.is_none());
        assert!(!report.bootloader_readback_verified);
        let state = backend.log.borrow();
        assert_eq!(state.fel_probes, 0, "能力足够时不得访问 FEL");
        assert!(state.bootloader_flashes.is_empty());
        assert_eq!(partitions(&state), vec!["app", "script", "res"], "写入顺序固定");
        assert!(state.writes.iter().all(|write| !write.custom));
        assert_eq!(state.writes[0].bytes, fixture.app.len());
        assert_eq!(state.writes[1].bytes, fixture.script.len());
        assert_eq!(state.writes[2].bytes, fixture.res.len());
        // 每个分区 COMMIT 后设备进入 COMMITTED，必须换会话重新握手（含重新切速）。
        assert_eq!(state.loader_opens, 3, "app/script/res 各自一个会话");
        assert_eq!(state.bauds, vec![DEFAULT_BAUD; 3]);

        // 控制器：每个会话一次「释放 FEL + EN 脉冲」，清理只发 OFF。
        let frames = backend.frames();
        let entry = [(4, OP_OFF), (3, OP_ON), (3, OP_OFF)];
        assert_eq!(&frames[..9], entry.repeat(3).as_slice(), "每个会话都要重新 EN 复位：{frames:?}");
        assert!(frames[9..].iter().all(|(_, op)| *op == OP_OFF), "清理只发 OFF：{frames:?}");

        let boot = report.boot.expect("run 必须有启动证据");
        assert_eq!(boot.source_id, SOURCE_ID);
        assert_eq!(boot.boot_source, SOURCE_ID);
        assert!(boot.ready);
        assert_eq!(boot.reset, ResetSource::Device, "优先设备 RESET");
        assert_eq!(state.resets, 1);
        assert_eq!(report.hello.unwrap().capabilities, FULL_CAPABILITIES);
        assert!(report.hello_before_fel.is_none());
    }

    /// 每个分区 COMMIT 后重新握手：app 后、script 后各一次；写 res 之后不再重连，
    /// 启动验证留在最后一次 COMMIT 的会话上。
    #[test]
    fn run_reconnects_after_each_commit_and_boots_on_the_last_session() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("run 成功");

        let state = backend.log.borrow();
        assert_eq!(state.loader_opens, 3, "app/script/res 各一个会话：{:?}", state.events);
        assert_session_order(&state.events, 1, "app");
        assert_session_order(&state.events, 2, "script");
        assert_session_order(&state.events, 3, "res");
        assert!(!state.events.iter().any(|event| event == "open@4"), "res 之后不得再重连：{:?}", state.events);
        assert_eq!(en_pulses(&state.events), 3, "只有三个入口各一次 EN 脉冲（启动复位走设备 RESET）");
        assert!(state.events.iter().any(|event| event == "reset@3"), "RESET 必须在最后一个会话上：{:?}", state.events);
        assert!(state.events.iter().any(|event| event == "boot@3"), "启动标记必须在最后一个会话上：{:?}", state.events);
        let position = |needle: &str| state.events.iter().position(|event| event == needle).unwrap_or_else(|| panic!("缺少 {needle}"));
        assert!(
            position("write:res@3") < position("reset@3") && position("reset@3") < position("boot@3"),
            "res 写完之后才复位，再等启动标记：{:?}",
            state.events
        );
        assert_eq!(state.resets, 1);
        assert_eq!(state.boot_waits, vec![SOURCE_ID.to_string()]);
        assert_eq!(report.boot.unwrap().reset, ResetSource::Device);
    }

    /// 重新握手失败时立即停下：后续分区零写入，也不去动 Bootloader。
    #[test]
    fn run_stops_when_reconnect_fails() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        // 第一个会话正常写 app；重新握手时设备没有应答（例如没回到 Bootloader）。
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES), LoaderScript::missing()]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("重新握手失败必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("重新握手"), "{text}");
        assert!(text.contains("app"), "错误里要点明失败发生在 app 之后：{text}");
        let state = backend.log.borrow();
        assert_eq!(partitions(&state), vec!["app"], "script/res 零写入");
        assert_eq!(state.loader_opens, 2);
        assert_eq!(state.bootloader_flashes.len(), 0, "不得因重连失败去动 Bootloader");
        assert!(state.boot_waits.is_empty(), "没有启动验证");
    }

    /// 假加载器的 COMMITTED 约束就是真机行为：同一会话连续写两个分区必须失败。
    /// （旧实现「一个 loader 会话连写 app/script/res」会在这里先红。）
    #[test]
    fn fake_loader_rejects_second_write_in_committed_phase() {
        let fixture = Fixture::new();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let mut loader = backend.open_loader("COM36", &UartTiming::default()).expect("打开会话");
        loader.hello().expect("握手");
        loader.write_partition(&fixture.package, "app", &fixture.app, &progress, &cancel).expect("写 app");
        let error = loader
            .write_partition(&fixture.package, "script", &fixture.script, &progress, &cancel)
            .expect_err("COMMITTED 状态下不得再写下一个分区");
        let text = format!("{error:#}");
        assert!(text.contains("COMMITTED"), "{text}");
        // RESET 之后同一会话解除 COMMITTED。
        loader.software_reset().expect("COMMITTED 只接受 RESET");
        loader
            .write_partition(&fixture.package, "script", &fixture.script, &progress, &cancel)
            .expect("RESET 之后可以继续写");
        assert_eq!(partitions(&backend.log.borrow()), vec!["app", "script"]);
    }

    // ─── 握手失败：FEL 只修 Bootloader，然后 UART 写全部分区 ───

    #[test]
    fn run_updates_only_bootloader_via_fel_then_writes_over_uart() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::missing(), LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("握手失败后经 FEL 恢复");

        assert!(report.bootloader_updated);
        assert!(report.bootloader_readback_verified);
        assert!(report.hello_before_fel.is_none(), "第一次根本没有握手");
        let fel = report.fel.expect("必须有 FEL 证据");
        assert_eq!(fel.chip_id, 0x0019_3700);
        assert_eq!(fel.entered_by, "controller");
        assert!(fel.readback_verified);

        let state = backend.log.borrow();
        assert_eq!(state.bootloader_flashes, vec![fixture.bootloader.clone()], "FEL 只写 Bootloader 且字节一致");
        assert_eq!(partitions(&state), vec!["app", "script", "res"]);
        assert_eq!(state.loader_opens, 4, "FEL 之后重新打开串口握手，之后每个 COMMIT 再重连一次");
        assert_session_order(&state.events, 2, "app");
        assert_session_order(&state.events, 3, "script");
        assert_session_order(&state.events, 4, "res");
        assert!(state.events.iter().any(|event| event == "fel-flash"));
        let fel_flash = state.events.iter().position(|event| event == "fel-flash").expect("FEL 烧录");
        let reconnect = state.events.iter().position(|event| event == "open@2").expect("FEL 之后重连");
        assert!(fel_flash < reconnect, "FEL 完成之后才重新打开串口：{:?}", state.events);

        // 控制器顺序：UART 入口 → FEL 入口 → 复位回 UART。
        let frames = backend.frames();
        let fel_entry = [(4, OP_OFF), (3, OP_ON), (4, OP_ON), (3, OP_OFF), (4, OP_OFF)];
        assert!(frames.windows(fel_entry.len()).any(|window| window == fel_entry), "缺少 FEL 入口序列：{frames:?}");
        let last = frames.iter().rposition(|(channel, op)| *channel == 3 && *op == OP_ON).expect("最后一次 EN 脉冲");
        assert!(last > 5, "FEL 之后必须再 EN 复位回 UART：{frames:?}");
    }

    /// run 的 script 分区可以换成调用方提供的自定义完整镜像，其余分区仍用包内镜像。
    #[test]
    fn run_with_custom_script_overlay_writes_it_and_reports() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let overlay = vec![0x77u8; 4096];
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: Some(&overlay) },
            &fixture.package,
            &mut archive,
            &options(None),
            &progress,
            cancel,
        )
        .expect("带自定义 script 的 run");
        let state = backend.log.borrow();
        assert_eq!(partitions(&state), vec!["app", "script", "res"], "顺序不变");
        assert_eq!(state.writes[1].bytes, overlay.len());
        assert!(state.writes[1].custom);
        assert!(!state.writes[0].custom && !state.writes[2].custom, "app/res 仍用包内镜像");
        assert!(report.writes[1].custom);
        assert_eq!(state.bootloader_flashes.len(), 0, "能力足够时不碰 FEL");
    }

    /// 能力不足（缺分区写）时同样只走 FEL 修 Bootloader，再回 UART 写分区。
    #[test]
    fn run_falls_back_to_fel_when_capabilities_are_missing() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(CAP_DEVICE_CONTROL), LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("低能力经 FEL 恢复");

        assert!(report.bootloader_updated);
        let before = report.hello_before_fel.expect("FEL 之前握手过");
        assert_eq!(before.capabilities, CAP_DEVICE_CONTROL);
        assert_eq!(report.hello.expect("FEL 之后重新握手").capabilities, FULL_CAPABILITIES);
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_flashes.len(), 1);
        assert_eq!(partitions(&state), vec!["app", "script", "res"]);
        assert_eq!(state.loader_opens, 4, "低能力会话 + FEL 后重连 + 两次 COMMIT 后重连");
    }

    /// FEL 失败时其他分区必须零写入。
    #[test]
    fn fel_failure_leaves_all_partitions_untouched() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::missing(), LoaderScript::uart(FULL_CAPABILITIES)]);
        backend.log.borrow_mut().fail_fel = true;
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("FEL 失败必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("Bootloader"), "{text}");
        let state = backend.log.borrow();
        assert!(state.writes.is_empty(), "FEL 失败时其他分区零写入");
        assert!(state.bootloader_flashes.is_empty());
    }

    /// 协议版本高于 2 是兼容性错误：直接返回，不访问 FEL、不降级。
    #[test]
    fn newer_protocol_is_rejected_without_fel() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::protocol(3)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("协议版本过高必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("协议版本"), "{text}");
        let state = backend.log.borrow();
        assert_eq!(state.fel_probes, 0, "协议错误不得触发 FEL");
        assert!(state.bootloader_flashes.is_empty());
        assert!(state.writes.is_empty());
    }

    /// 写失败立即停止，后续分区不再写入。
    #[test]
    fn write_failure_stops_before_remaining_partitions() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES).fail_on("script")]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("写 script 失败必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("script"), "{text}");
        assert!(text.contains("不再写入"), "{text}");
        let state = backend.log.borrow();
        assert_eq!(partitions(&state), vec!["app"], "script 失败后不得继续写 res");
        assert_eq!(state.loader_opens, 2, "app 之后重连一次，script 失败即停止");
    }

    /// 取消路径：仍要释放用过的控制器通道。
    #[test]
    fn cancel_during_write_still_releases_channels() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES).cancel_on("script")]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("取消必须报错");
        assert!(format!("{error:#}").contains("用户取消"), "{error:#}");
        let frames = backend.frames();
        assert!(frames.len() >= 5, "取消后仍要释放通道：{frames:?}");
        let tail = &frames[frames.len() - 2..];
        assert!(tail.iter().all(|(_, op)| *op == OP_OFF), "最后两条必须是 OFF：{tail:?}");
        assert_eq!(partitions(&backend.log.borrow()), vec!["app"]);
    }

    // ─── 人工提示（无控制器） ───

    #[test]
    fn manual_mode_emits_uart_and_fel_prompts() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::missing(), LoaderScript::uart(FULL_CAPABILITIES)]);
        // 第一次轮询没有设备，之后（松手前/后又）枚举到。
        backend.log.borrow_mut().probes = VecDeque::from([ProbeOutcome::Missing, ProbeOutcome::Present, ProbeOutcome::Present]);
        let (progress, log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(None),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("人工流程可以完成");

        let messages = messages(&log);
        for prompt in [PROMPT_UART_NO_CONTROLLER, PROMPT_FEL_MANUAL_ENTER, PROMPT_FEL_MANUAL_RELEASE, PROMPT_FEL_MANUAL_RESET] {
            assert!(messages.iter().any(|message| message == prompt), "缺少提示 {prompt}：{messages:?}");
        }
        assert_eq!(report.fel.expect("人工进入 FEL").entered_by, "manual");
        assert!(backend.log.borrow().controller_frames.is_empty(), "没有控制器就不得发控制器帧");
        assert_eq!(partitions(&backend.log.borrow()), vec!["app", "script", "res"]);
    }

    /// 人工进入 FEL 超时：错误里要点明 1F3A:EFE8 和 PD5 不参与。
    #[test]
    fn manual_fel_timeout_reports_hint() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::missing()]);
        backend.log.borrow_mut().probe_default = ProbeOutcome::Missing;
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let mut options = options(None);
        options.fel_timeout = Duration::from_millis(20);
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("人工进入 FEL 超时必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("1F3A:EFE8"), "{text}");
        assert!(text.contains("PD5"), "{text}");
        assert!(backend.log.borrow().writes.is_empty());
    }

    // ─── 复位来源 ───

    /// 加载器没有 RESET 能力时用控制器 EN 脉冲复位。
    #[test]
    fn boot_reset_uses_controller_when_device_control_is_missing() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(NO_RESET_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("控制器复位");
        assert_eq!(report.boot.unwrap().reset, ResetSource::Controller);
        let on_pulses = backend.frames().iter().filter(|(channel, op)| *channel == 3 && *op == OP_ON).count();
        assert_eq!(on_pulses, 4, "每个新会话一次（3）+ 启动复位一次");
        assert_eq!(backend.log.borrow().resets, 0, "不得发设备 RESET");
    }

    /// 没有 RESET 能力也没有控制器：提示人工复位，仍然等待启动标记。
    #[test]
    fn boot_reset_prompts_manual_when_nothing_else_available() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(NO_RESET_CAPABILITIES)]);
        let (progress, log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(None),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("人工复位");
        assert_eq!(report.boot.unwrap().reset, ResetSource::Manual);
        assert!(messages(&log).iter().any(|message| message == PROMPT_BOOT_MANUAL_RESET));
        assert_eq!(backend.log.borrow().boot_waits, vec![SOURCE_ID.to_string()]);
    }

    // ─── 其他命令 ───

    #[test]
    fn script_uses_package_image_by_default_and_accepts_overlay() {
        let fixture = Fixture::new();

        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Script { overlay: None },
            &fixture.package,
            &mut archive,
            &options(None),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("包内 script");
        assert_eq!(partition_id(&report.writes[0].partition), partition_id("script"));
        assert_eq!(report.writes[0].image_bytes as usize, fixture.script.len());
        assert!(!report.writes[0].custom);
        assert_eq!(backend.log.borrow().writes[0].bytes, fixture.script.len());

        let overlay = vec![0x5Au8; 4096];
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Script { overlay: Some(&overlay) },
            &fixture.package,
            &mut archive,
            &options(None),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("自定义 script");
        assert!(report.writes[0].custom);
        assert_eq!(backend.log.borrow().writes[0].bytes, overlay.len());
    }

    /// 自定义镜像只允许 script/littlefs/kv；app/res 的自定义镜像在硬件前就拒绝。
    #[test]
    fn custom_image_is_rejected_for_app_and_res_before_hardware() {
        let fixture = Fixture::new();
        for partition in ["app", "res"] {
            let mut archive = fixture.archive();
            let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
            let (progress, _log) = progress_log();
            let cancel = backend.cancel();
            let error = execute(
                &mut backend,
                F101Request::WritePartition {
                    partition,
                    image: Some(b"custom-image"),
                },
                &fixture.package,
                &mut archive,
                &options(None),
                &progress,
                Arc::clone(&cancel),
            )
            .expect_err("app/res 的自定义镜像必须被拒绝");
            assert!(format!("{error:#}").contains("自定义镜像只允许写"), "{error:#}");
            let state = backend.log.borrow();
            assert_eq!(state.loader_opens, 0, "硬件前拒绝");
        }
    }

    #[test]
    fn write_partition_accepts_custom_littlefs_image() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let image = vec![0x33u8; 0x1000];
        let report = execute(
            &mut backend,
            F101Request::WritePartition {
                partition: "littlefs",
                image: Some(&image),
            },
            &fixture.package,
            &mut archive,
            &options(None),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("自定义 littlefs");
        assert!(report.writes[0].custom);
        assert_eq!(report.writes[0].image_bytes as usize, image.len());
        assert!(report.boot.is_none(), "写 littlefs 不强制启动验证");
        assert!(backend.log.borrow().boot_waits.is_empty());
    }

    #[test]
    fn erase_partition_only_allows_kv_and_littlefs() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::ErasePartitions { partitions: &["kv", "littlefs"] },
            &fixture.package,
            &mut archive,
            &options(None),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("擦除 kv/littlefs");
        assert_eq!(backend.log.borrow().erases, vec!["kv", "littlefs"]);
        assert_eq!(report.erases.len(), 2);
        assert!(report.writes.is_empty());

        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let error = execute(
            &mut backend,
            F101Request::ErasePartitions { partitions: &["app"] },
            &fixture.package,
            &mut archive,
            &options(None),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("不允许擦除 app");
        assert!(format!("{error:#}").contains("kv/littlefs"), "{error:#}");
        assert_eq!(backend.log.borrow().loader_opens, 0);
    }

    /// `bootloader_only` 不打开目标串口，也不写其他分区。
    #[test]
    fn bootloader_only_uses_fel_without_uart() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::BootloaderOnly,
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("只刷 Bootloader");
        assert!(report.bootloader_updated);
        assert!(report.bootloader_readback_verified);
        let state = backend.log.borrow();
        assert_eq!(state.loader_opens, 0, "bootloader_only 不打开目标串口");
        assert_eq!(state.bootloader_flashes, vec![fixture.bootloader.clone()]);
        assert!(state.writes.is_empty());
        assert!(report.boot.is_none());
        assert_eq!(report.operation, "bootloader_only");
    }

    /// `bootloader_only` 必须在没有目标 UART 时也能工作（CLI 可省略 --port）。
    #[test]
    fn bootloader_only_works_without_target_port() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let options = F101Options {
            port: String::new(),
            ..options(Some("COM15"))
        };
        let report = execute(
            &mut backend,
            F101Request::BootloaderOnly,
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            Arc::clone(&cancel),
        )
        .expect("省略目标串口也能只刷 Bootloader");
        assert_eq!(report.port, "", "没有目标 UART 时报告里的 port 为空");
        assert!(report.bootloader_updated);
        assert!(report.boot.is_none());
        let state = backend.log.borrow();
        assert_eq!(state.loader_opens, 0);
        assert_eq!(state.bootloader_flashes, vec![fixture.bootloader.clone()]);
        drop(state);
        // 其余请求仍然必须给出目标串口。
        let mut archive = fixture.archive();
        let error = execute(
            &mut backend,
            F101Request::Script { overlay: None },
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            cancel,
        )
        .expect_err("写 script 必须指定目标串口");
        assert!(format!("{error:#}").contains("未指定 F101 目标串口"), "{error:#}");
        assert_eq!(backend.log.borrow().loader_opens, 0, "缺端口时不得打开串口");
    }

    /// 硬件前校验：缺 res 镜像时不得打开控制器或串口，也不得访问 FEL。
    #[test]
    fn run_requires_all_images_before_touching_hardware() {
        let fixture = Fixture::with_images(&["bootloader", "app", "script"]);
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("缺 res 镜像必须报错");
        assert!(format!("{error:#}").contains("res"), "{error:#}");
        let state = backend.log.borrow();
        assert_eq!(state.loader_opens, 0);
        assert!(state.controller_frames.is_empty());
        assert_eq!(state.fel_probes, 0);
    }

    /// run 无法核对启动标记时必须拒绝，而不是刷完再猜。
    #[test]
    fn run_requires_source_id_before_hardware() {
        let fixture = Fixture::build(&["bootloader", "app", "script", "res"], None);
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(None),
            &progress,
            cancel,
        )
        .expect_err("缺少 source_id 必须报错");
        assert!(format!("{error:#}").contains("source_id"), "{error:#}");
        assert_eq!(backend.log.borrow().loader_opens, 0, "硬件前失败");
    }

    /// 清理失败必须显式报告，不能悄悄成功。
    #[test]
    fn cleanup_failure_is_reported() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        // 三个分区都写完之后控制器静默：只有最终的通道释放会失败。
        backend.log.borrow_mut().silent_after_writes = Some(3);
        let (progress, log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("清理失败必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("释放未确认"), "{text}");
        assert_eq!(partitions(&backend.log.borrow()), vec!["app", "script", "res"], "写入本身已完成");
        let last = messages(&log).pop().unwrap_or_default();
        assert!(last.contains("释放"), "最后一条进度必须说明清理失败：{last}");
    }

    /// RESET 失败不致命：COMMIT 后设备会自动启动，启动标记照样有效，但来源必须如实报告。
    #[test]
    fn reset_failure_falls_back_to_automatic_boot() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES).reset_fails()]);
        let (progress, log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("RESET 失败后仍应等到自动启动标记");

        let boot = report.boot.expect("必须有启动证据");
        assert_eq!(boot.reset, ResetSource::Automatic, "不得虚称 RESET 成功");
        assert_eq!(boot.boot_source, SOURCE_ID);
        assert!(boot.ready);
        let state = backend.log.borrow();
        assert_eq!(state.resets, 0, "RESET 没有生效");
        assert_eq!(state.boot_waits, vec![SOURCE_ID.to_string()], "仍然等待启动标记");
        let warnings = messages(&log);
        assert!(
            warnings.iter().any(|message| message.contains("RESET") && message.contains("自动启动")),
            "必须明确警告 RESET 失败并说明会自动启动：{warnings:?}"
        );
        assert!(
            warnings.iter().any(|message| message.contains("自动启动") && message.contains("启动证据")),
            "启动证据要写明复位来源：{warnings:?}"
        );
    }

    /// 探测返回的多设备歧义是 fatal：必须立刻中止，不能等满 fel_timeout 再报「未找到」。
    #[test]
    fn ambiguous_fel_error_aborts_immediately() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::missing()]);
        backend.log.borrow_mut().probe_default = ProbeOutcome::Fatal("检测到多个 F101 FEL 设备（1:2, 1:3），请用 bus:port 指定其中一个");
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let mut options = options(Some("COM15"));
        options.fel_timeout = Duration::from_secs(300);
        let started = std::time::Instant::now();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("多设备歧义必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("多个 F101 FEL 设备"), "{text}");
        assert!(started.elapsed() < Duration::from_secs(30), "必须立即返回，不能轮询到超时：{:?}", started.elapsed());
        let state = backend.log.borrow();
        assert_eq!(state.fel_probes, 1, "探测一次就把错误抛出去");
        assert!(state.writes.is_empty());
        assert!(state.bootloader_flashes.is_empty());
    }

    /// 无控制器（人工）路径上的多设备歧义同样是 fatal：立即报错，不轮询到超时。
    #[test]
    fn manual_ambiguous_fel_error_aborts_immediately() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::missing()]);
        backend.log.borrow_mut().probe_default = ProbeOutcome::Fatal("检测到多个 F101 FEL 设备（1:2, 1:3），请用 bus:port 指定其中一个");
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let mut options = options(None);
        options.fel_timeout = Duration::from_secs(300);
        let started = std::time::Instant::now();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("人工路径的多设备歧义必须立即报错");
        assert!(format!("{error:#}").contains("多个 F101 FEL 设备"), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(30), "必须立即返回：{:?}", started.elapsed());
        let state = backend.log.borrow();
        assert_eq!(state.fel_probes, 1, "fatal 只探测一次");
        assert!(state.writes.is_empty());
        assert!(state.bootloader_flashes.is_empty());
    }

    /// 控制器路径：第一次探测是可重试失败（权限/占用），窗口内继续轮询后成功进 FEL。
    #[test]
    fn controller_fel_entry_retries_retryable_probe_then_succeeds() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::missing(), LoaderScript::uart(FULL_CAPABILITIES)]);
        backend.log.borrow_mut().probes = VecDeque::from([
            ProbeOutcome::Retryable("F101 FEL 设备已枚举但无法打开（权限/被占用）：打开 USB 设备失败"),
            // 控制器 enter_fel 的轮询命中 + 松开 CH4 后的复查。
            ProbeOutcome::Present,
            ProbeOutcome::Present,
        ]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("可重试的探测失败之后必须能继续");

        assert!(report.bootloader_updated, "可重试失败不能把流程判死");
        assert_eq!(report.fel.expect("进入过 FEL").entered_by, "controller");
        let state = backend.log.borrow();
        assert_eq!(state.fel_probes, 3, "可重试失败 → 检到设备 → 复查：{:?}", state.events);
        assert_eq!(partitions(&state), vec!["app", "script", "res"]);
    }

    /// 人工路径：第一次探测是可重试失败，窗口内继续轮询后成功进 FEL。
    #[test]
    fn manual_fel_retries_retryable_probe_then_succeeds() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::missing(), LoaderScript::uart(FULL_CAPABILITIES)]);
        backend.log.borrow_mut().probes = VecDeque::from([
            ProbeOutcome::Retryable("F101 FEL 版本握手失败：USB 传输失败: 设备未就绪"),
            ProbeOutcome::Present,
            ProbeOutcome::Present,
        ]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(None),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("可重试的探测失败之后必须能继续");

        assert!(report.bootloader_updated);
        assert_eq!(report.fel.expect("进入过 FEL").entered_by, "manual");
        let state = backend.log.borrow();
        assert_eq!(state.fel_probes, 3, "可重试失败 → 检测到设备 → 复查：{:?}", state.events);
        assert_eq!(partitions(&state), vec!["app", "script", "res"]);
    }

    /// 一直可重试失败：超时错误要带上最后一次探测错误，而不是只报「没出现」。
    #[test]
    fn fel_timeout_reports_last_retryable_error() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::missing()]);
        backend.log.borrow_mut().probe_default = ProbeOutcome::Retryable("F101 FEL 设备已枚举但无法打开（权限/被占用）");
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let mut options = options(Some("COM15"));
        options.fel_timeout = Duration::from_millis(30);
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("一直失败必须超时报错");
        let text = format!("{error:#}");
        assert!(text.contains("未检测到 F101 FEL 设备"), "{text}");
        assert!(text.contains("1F3A:EFE8"), "{text}");
        assert!(text.contains("权限/被占用"), "超时要说明最后一次错误：{text}");
        let state = backend.log.borrow();
        assert!(state.fel_probes > 1, "窗口内必须反复轮询：{}", state.fel_probes);
        assert!(state.bootloader_flashes.is_empty());
    }

    /// 人工路径的超时同样要返回最后一次可重试错误。
    #[test]
    fn manual_fel_timeout_reports_last_retryable_error() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::missing()]);
        backend.log.borrow_mut().probe_default = ProbeOutcome::Retryable("F101 FEL 版本握手失败：USB 传输失败: 设备未就绪");
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let mut options = options(None);
        options.fel_timeout = Duration::from_millis(30);
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("一直失败必须超时报错");
        let text = format!("{error:#}");
        assert!(text.contains("1F3A:EFE8"), "{text}");
        assert!(text.contains("PD5"), "{text}");
        assert!(text.contains("版本握手失败"), "超时要说明最后一次错误：{text}");
        assert!(backend.log.borrow().fel_probes > 1);
    }

    /// 重新打开会话（新 session id）**不能**解除 COMMITTED：真机 `main.c` 的 `HELLO` 不清
    /// `phase`，不同会话号的帧会被忽略；只有 `RESET` 或断电/EN 复位才行。
    /// 这条测试就是把「清 committed 放回 open_loader」挡住的护栏。
    #[test]
    fn reopening_loader_without_reset_stays_committed() {
        let fixture = Fixture::new();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        // 有控制器：只有 EN ON（ctl:3:on）才算复位，`open_loader` 不得代替复位。
        let mut controller = backend.open_controller("COM15").expect("打开控制器");

        let mut loader = backend.open_loader("COM36", &UartTiming::default()).expect("打开会话");
        loader.hello().expect("握手");
        loader.write_partition(&fixture.package, "app", &fixture.app, &progress, &cancel).expect("写 app");
        drop(loader);

        let mut reopened = backend.open_loader("COM36", &UartTiming::default()).expect("重新打开会话");
        reopened.hello().expect("同一会话的新 HELLO 仍会应答");
        let error = reopened
            .write_partition(&fixture.package, "script", &fixture.script, &progress, &cancel)
            .expect_err("没有复位就不能写下一个分区");
        assert!(format!("{error:#}").contains("COMMITTED"), "{error:#}");

        // EN 复位（ctl:3:on）之后才解除：不需要再换会话号。
        controller.enter_uart(DEFAULT_EN_CHANNEL, DEFAULT_FEL_CHANNEL, &cancel).expect("EN 复位");
        reopened
            .write_partition(&fixture.package, "script", &fixture.script, &progress, &cancel)
            .expect("EN 复位之后同一会话即可继续写");
        assert_eq!(partitions(&backend.log.borrow()), vec!["app", "script"]);
    }

    // ─── 选项校验 ───

    #[test]
    fn options_validation_rejects_bad_combinations() {
        let base = options(Some("COM15"));
        base.validate().expect("合法选项");

        let same_port = F101Options {
            port: "com15".to_string(),
            ..base.clone()
        };
        assert!(format!("{:#}", same_port.validate().unwrap_err()).contains("不能是同一个端口"));

        let bad_baud = F101Options { baud: 9600, ..base.clone() };
        assert!(format!("{:#}", bad_baud.validate().unwrap_err()).contains("速率"));

        let same_channel = F101Options { fel_channel: 3, ..base.clone() };
        assert!(format!("{:#}", same_channel.validate().unwrap_err()).contains("不能相同"));

        let bad_selector = F101Options {
            fel_device: Some("没有冒号".to_string()),
            ..base.clone()
        };
        assert!(format!("{:#}", bad_selector.validate().unwrap_err()).contains("USB 选择器"));

        let auto_selector = F101Options {
            fel_device: Some("auto".to_string()),
            ..base.clone()
        };
        assert_eq!(auto_selector.validate().unwrap().fel_device, None);

        let zero_timeout = F101Options {
            boot_timeout: Duration::ZERO,
            ..base
        };
        assert!(format!("{:#}", zero_timeout.validate().unwrap_err()).contains("必须大于 0"));
    }
}
