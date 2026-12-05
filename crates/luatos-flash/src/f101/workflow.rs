//! F101 顶层刷机编排：先 UART、必要时才更新 Bootloader，然后全部走 UART。
//!
//! 用户硬性流程（顺序不可调换）：
//! 1. 先释放 FEL 并让目标回到 Bootloader UART，发 `HELLO` 并按操作检查能力位，随后一次性
//!    全量比对 `PARTINFO` 与包内 `partitions.json`；
//! 2. 只有「握手失败（无 Bootloader/超时）」「缺少当前操作所需能力」「分区布局不一致」才更新
//!    Bootloader，且必须先试 UART 维护写，失败才降级 FEL **只**更新 Bootloader 并读回校验，
//!    其他分区此时零写入；未授权（`--update-bootloader`）时直接报错，不碰任何硬件；
//! 3. 随后复位回 UART，重新握手并重新判定，app/script/littlefs/kv 全部走 UART；
//! 4. 不需要更新时不得访问 FEL；协议版本高于 2、端口打开失败等配置/兼容错误直接返回，不降级。
//!    两条通道都失败时，错误必须点明「设备可能已无法从 NOR 启动，需要按住 FEL 上电」。
//!
//! F101S3/S4 的刷机逻辑完全一致，没有任何型号分支：完整 run 只要求分区读写、写 app
//! （给了 `--script` 或包内带 script.bin 时再写 script；101 布局没有 res 镜像，`reserved` 不写）。
//!
//! 设备每成功 `COMMIT` 一个分区就进入 `COMMITTED`：除 `RESET` 外所有命令都返回
//! `BAD_SEQUENCE`（同一会话的 `HELLO` 仍会应答，`PARTINFO` 不行；换新会话号再 `HELLO`
//! 会被设备忽略，`phase` 不会因此改变），约 2 秒后还会自动启动。因此只要后面还有分区
//! 要写，就必须丢弃旧会话、重新打开串口、**真正复位**（目标串口 RTS 脉冲/EN 脉冲/断电/人工复位）
//! 再重新握手（`reenter_loader`）；只换会话号清不掉 `COMMITTED`。
//! 启动验证则留在最后一次 `COMMIT` 的会话上。
//! 所有「复位 + 握手」都遵循「先打开串口、再复位（RTS/EN 脉冲）」，避免漏掉复位后的第一轮 `HELLO`。
//!
//! `run`/`script`/`write_partition`/`erase_partition` 共用同一套入口策略；`bootloader_only`
//! 等价于显式授权更新 Bootloader：给了目标串口就先走 UART 维护写，失败降级 FEL，
//! 省略目标串口时只能走 FEL。
//! 配置了 [`F101Options::rts_reset`] 时，复位就是目标串口自己的 RTS→RESET 脉冲（同一条 UART，
//! 不重开串口）；否则有控制器时全自动（CH3 EN / CH4 FEL），没有控制器时在同一条命令里通过
//! [`ProgressCallback`] 给出人工操作提示并继续等待，而不是要求用户换一条命令。
//!
//! 启动证据只认 `F101_BOOT`/`F101_CSDK_BOOT source=<source_id>` 加就绪证据：显式标记
//! `F101_UART_READY`/`F101_CSDK_READY`，或标准 `luat_main()` 打印的 `LuatOS@<型号>` 版本行
//! （用户烧自定义脚本、不含 CSDK 就绪标记时仍能确认新固件已运行）；`source_id` 从 app 镜像
//! 的启动行提取，不写在包元数据里。`F101CTL HASHFW` 已停用，因此不作为任何判定条件。
//! 控制器/设备的 ACK 也不等于硬件状态，最终都以 UART HELLO 与 FEL 枚举复查为准。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use luatos_soc::{F101Package, SocArchive, F101_RUN_IMAGES};
use serde::Serialize;

use crate::f101::bootloader::{self, BootloaderChannel, HandshakeState, UpdateOutcome, UpdateReason};
use crate::f101::controller::{ChannelPair, Controller, ResetControl, EN_FEL_HOLD, EN_PULSE};
use crate::f101::fel::{is_retryable, FelSelector};
use crate::f101::uart::{
    BootMarkers, EraseReport, HelloInfo, PartitionInfo, ProtocolVersionError, SerialLink, UartLoader, UartTiming, WriteReport, CAP_DEVICE_CONTROL, CAP_MAINTENANCE, CAP_PARTITION,
    DEFAULT_BAUD, FAST_BAUD, READY_EVIDENCE, SUPPORTED_BAUDS,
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

/// 没有控制器且未配置 RTS 复位时，握手前的人工提示。
pub const PROMPT_UART_NO_CONTROLLER: &str = "无控制器：请保持 FEL 松开，手动 EN 复位或断电重新上电；本程序会持续握手，直到收到 Bootloader 的 HELLO";
/// 无控制器时，进入 FEL 的人工提示。
pub const PROMPT_FEL_MANUAL_ENTER: &str = "无控制器：请按住 FEL 触点，再手动 EN 复位或断电重新上电；检测到 1F3A:EFE8 后本工具会提示松开 FEL";
/// 检测到 FEL 设备后要求松手的提示（松手后还要复查设备仍在）。
pub const PROMPT_FEL_MANUAL_RELEASE: &str = "已检测到 F101 FEL 设备（1F3A:EFE8）：请松开 FEL 触点，本工具复查设备仍在后继续";
/// FEL 更新完成后（未配置 RTS 复位时）要求人工复位回 UART 的提示。
pub const PROMPT_FEL_MANUAL_RESET: &str = "Bootloader 已通过 FEL 更新：请再次手动 EN 复位或断电重新上电，回到 Bootloader UART；本程序会继续握手";
/// 省略目标串口时 FEL 更新完成的提示：本次不会回连握手，别要求用户回 Bootloader UART。
pub const PROMPT_FEL_NO_TARGET_PORT: &str = "Bootloader 已通过 FEL 更新：本次没有目标串口，不会回连握手核对；如需验证请手动 EN 复位或断电重新上电启动应用";
/// 无 RESET 能力、未配置 RTS 且没有控制器时，等待启动标记前的提示。
pub const PROMPT_BOOT_MANUAL_RESET: &str =
    "加载器不支持软件复位且没有控制器：请手动 EN 复位或断电重新上电，本工具等待启动行（F101_CSDK_BOOT/F101_BOOT）与就绪标记（F101_CSDK_READY/F101_UART_READY）";

/// `PARTINFO` 读失败是通信/设备错误：不能折成空表当成「设备分区全丢」，
/// 否则一次串口抖动就会被判成布局不一致并触发 Bootloader 擦写。
const PARTINFO_FAILURE: &str = "读取 F101 加载器 PARTINFO 失败：这是通信/设备错误，不能当作分区布局不一致";

/// 人工进入 FEL 时的枚举轮询间隔。
const MANUAL_FEL_POLL: Duration = Duration::from_millis(250);
/// 人工松开 FEL 后、访问 SPI NOR 前的稳定等待。
///
/// FEL 触点按住时会**短路 NOR 片选**，松手不够快就会把 JEDEC ID 读成 `0x000000`（真机实测：
/// 800 ms 时前三次全失败）。USB 枚举反映不出按键是否松开（松开后 `1F3A:EFE8` 依然在），
/// 只能靠时间窗，所以给人工松手留 3 秒。
///
/// 单元测试用 1 ms：夹具里的「松手」是瞬时的，套件不该为人工动作多花 3 秒。
const MANUAL_FEL_RELEASE_SETTLE: Duration = if cfg!(test) { Duration::from_millis(1) } else { Duration::from_millis(3000) };

// ─── 选项与校验 ──────────────────────────────────────────────────────────────

/// 顶层刷机选项（CLI 直接填充）。
#[derive(Debug, Clone)]
pub struct F101Options {
    /// 目标 UART（烧录/日志口，8N1；DTR 恒为低，RTS 只在配置 RTS 复位时脉冲）。
    pub port: String,
    /// 握手后的传输速率；默认 115200，允许 1/2/6 Mbps。
    pub baud: u32,
    /// 串口加载器的握手速率：旧 Bootloader 115200，新 Bootloader 6000000。
    ///
    /// `None` 表示自动探测：先按固件包 `download.bootloader_br` 握手，无应答再回退
    /// [`DEFAULT_BAUD`]（旧 Bootloader）。`Some` 时只用这个速率，不再探测。
    pub loader_baud: Option<u32>,
    /// 外部光耦控制器串口（9600 8N1）；`None` 表示人工复位/进 FEL。
    pub control_port: Option<String>,
    /// 目标串口 RTS→RESET 复位的脉宽；`Some` 时同一 UART 上脉冲 RTS（与 `control_port` 互斥）。
    pub rts_reset: Option<Duration>,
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
    /// 是否授权在检测到需要时更新 Bootloader（先 UART 维护写，失败降级 FEL）。
    pub update_bootloader: bool,
    /// 串口加载器的主机时序（默认取参考主机；测试会缩短）。
    pub timing: UartTiming,
}

impl Default for F101Options {
    fn default() -> Self {
        Self {
            port: String::new(),
            baud: DEFAULT_BAUD,
            loader_baud: None,
            control_port: None,
            rts_reset: None,
            en_channel: DEFAULT_EN_CHANNEL,
            fel_channel: DEFAULT_FEL_CHANNEL,
            fel_device: None,
            uart_timeout: DEFAULT_UART_TIMEOUT,
            fel_timeout: DEFAULT_FEL_TIMEOUT,
            boot_timeout: DEFAULT_BOOT_TIMEOUT,
            update_bootloader: false,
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

    /// 固定串口加载器的握手速率（旧 Bootloader 115200，新 Bootloader 6000000）。
    pub fn with_loader_baud(mut self, baud: u32) -> Self {
        self.loader_baud = Some(baud);
        self
    }

    /// 自动探测握手速率（先包内声明，再回退 115200）。
    pub fn with_auto_loader_baud(mut self) -> Self {
        self.loader_baud = None;
        self
    }

    /// 校验并生成不可变配置；所有格式错误都在访问硬件之前报出。
    pub fn validate(&self) -> Result<F101Config> {
        self.validate_with_port(true)
    }

    /// `bootloader_only` 给了目标串口就先走 UART 维护写，省略时只能走 USB FEL，
    /// 因此允许目标串口为空。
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
                "控制器串口与目标串口不能是同一个端口（{port}）：控制器是 9600 8N1 的光耦板，目标口是串口加载器（115200 或 6000000 8N1）"
            );
        }
        let rts_reset = self.rts_reset;
        if let Some(pulse) = rts_reset {
            ensure!(
                control_port.is_none(),
                "F101 RTS 复位与控制器串口不能同时配置：RTS 复位脉冲目标串口自己的 RESET 线，控制器则在独立串口上做 EN 脉冲，请只选一种复位方式"
            );
            ensure!(!pulse.is_zero(), "F101 RTS 复位脉宽必须大于 0ms（当前 {}ms）", pulse.as_millis());
        }
        ensure!(
            SUPPORTED_BAUDS.contains(&self.baud),
            "不支持的 F101 串口速率 {}（仅支持 115200、1000000、2000000、6000000）",
            self.baud
        );
        if let Some(loader_baud) = self.loader_baud {
            ensure!(
                SUPPORTED_BAUDS.contains(&loader_baud),
                "不支持的 F101 加载器握手速率 {loader_baud}（仅支持 115200、1000000、2000000、6000000）"
            );
            // 新 Bootloader 以 6 Mbaud 握手后不接受 BAUD 切回 115200；直接报出配置矛盾。
            ensure!(
                loader_baud == DEFAULT_BAUD || self.baud != DEFAULT_BAUD,
                "F101 加载器以 {loader_baud} 握手时不能把传输速率设为 115200（设备不接受 BAUD 切回 115200）"
            );
        }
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
            loader_baud: self.loader_baud,
            control_port,
            rts_reset,
            channels,
            fel_device,
            uart_timeout: self.uart_timeout,
            fel_timeout: self.fel_timeout,
            boot_timeout: self.boot_timeout,
            update_bootloader: self.update_bootloader,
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
    /// 串口加载器握手速率；`None` 表示自动探测。
    pub loader_baud: Option<u32>,
    /// 控制器串口。
    pub control_port: Option<String>,
    /// 目标串口 RTS 复位脉宽（`None` 表示不启用）。
    pub rts_reset: Option<Duration>,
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
    /// 是否授权更新 Bootloader。
    pub update_bootloader: bool,
    /// 串口时序。
    pub timing: UartTiming,
}

impl F101Config {
    /// 本次会话要尝试的加载器握手速率（按优先级）。
    ///
    /// - 显式 `--loader-baud`：只试该速率，不做猜测。
    /// - 自动：先试固件包 `download.bootloader_br`（新包 6000000、旧包 115200），
    ///   再回退 115200 与 6000000，兼容「新包刷旧设备」和「旧包刷新设备」。
    pub fn loader_candidates(&self, package: &F101Package) -> Vec<u32> {
        if let Some(baud) = self.loader_baud {
            return vec![baud];
        }
        let mut candidates = vec![package.bootloader_baud()];
        for fallback in [DEFAULT_BAUD, FAST_BAUD] {
            if !candidates.contains(&fallback) {
                candidates.push(fallback);
            }
        }
        candidates
    }
}

// ─── 请求 ────────────────────────────────────────────────────────────────────

/// 一次刷机请求。所有 `Some` 镜像都是调用方已经准备好的完整镜像字节。
#[derive(Debug, Clone)]
pub enum F101Request<'a> {
    /// 整包刷机：必要时先更新 Bootloader（UART 维护写优先，失败降级 FEL），
    /// 然后 UART 写 app/script 并验证启动。完整 run 不再写 res。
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
    /// 只更新 Bootloader：给了目标串口就先走 UART 维护写，失败降级 FEL；
    /// 省略目标串口时只能走 USB FEL。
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
            Self::WritePartition { .. } => CAP_PARTITION,
            Self::ErasePartitions { .. } => CAP_PARTITION,
            Self::BootloaderOnly => 0,
        }
    }
}

// ─── 报告 ────────────────────────────────────────────────────────────────────

/// 一次 Bootloader 更新的证据。
#[derive(Debug, Clone, Serialize)]
pub struct BootloaderUpdateRecord {
    /// 触发原因的可读描述。
    pub reason: String,
    /// 实际生效的通道。
    pub channel: BootloaderChannel,
    /// 设备是否读回校验通过。
    pub readback_verified: bool,
}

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
    /// 目标串口 RTS→RESET 复位脉宽（毫秒）；未配置 `--rts-reset` 时为 `null`。
    pub rts_reset_ms: Option<u64>,
    /// 控制器 EN 通道（核心电源）。
    pub en_channel: u8,
    /// 控制器 FEL 通道。
    pub fel_channel: u8,
    /// 固件包 source_id（启动标记比对用）。
    pub source_id: Option<String>,
    /// 是否通过 FEL 更新过 Bootloader。
    pub bootloader_updated: bool,
    /// Bootloader 回读校验是否通过（只统计经 FEL 的更新；UART 通道见 [`BootloaderUpdateRecord::readback_verified`]）。
    pub bootloader_readback_verified: bool,
    /// Bootloader 更新记录（未更新时为 `null`）。
    pub bootloader_update: Option<BootloaderUpdateRecord>,
    /// FEL 详情。
    pub fel: Option<FelRecord>,
    /// Bootloader 更新前的握手（没有握手时缺省）。名字沿用旧版，UART 通道也会填。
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
            rts_reset_ms: config.rts_reset.map(|pulse| pulse.as_millis() as u64),
            en_channel: config.channels.en,
            fel_channel: config.channels.fel,
            source_id,
            bootloader_updated: false,
            bootloader_readback_verified: false,
            bootloader_update: None,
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
    /// 目标串口 RTS→RESET 脉冲（同一条 UART，不重开串口）。
    Rts,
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
    /// 启动行（`F101_BOOT` 或 `F101_CSDK_BOOT`）的 `source=` 实际值（已与期望比对）。
    pub boot_source: String,
    /// 是否捕获就绪证据（`F101_UART_READY`/`F101_CSDK_READY` 或 `LuatOS@` 版本行）。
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
    /// 以 `baud`（设备上已安装的 Bootloader 握手速率）打开目标 UART 并返回加载器会话。
    fn open_loader(&mut self, port: &str, baud: u32, timing: &UartTiming) -> Result<Box<dyn LoaderSession>>;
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
    /// 在指定窗口内握手；默认忽略窗口，直接用 [`LoaderSession::hello`]。
    fn hello_with_window(&mut self, _window: Duration) -> Result<HelloInfo> {
        self.hello()
    }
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
    /// 目标串口 RTS→RESET 复位：同一条 UART 上拉高 `pulse` 后拉低（不重开串口）。
    fn rts_reset(&mut self, pulse: Duration) -> Result<()>;
    /// 丢弃复位前的控制台内容，确保启动标记只可能来自本次启动。
    fn clear_console(&mut self);
    /// 等待启动标记（`console_baud` 是固件包声明的应用控制台速率）。
    fn wait_for_boot(&mut self, expected_source: &str, console_baud: u32, timeout: Duration, cancel: &AtomicBool) -> Result<BootMarkers>;
    /// 查询 `PARTINFO`。
    fn partinfo(&mut self) -> Result<Vec<PartitionInfo>>;
    /// 通过 UART 维护写更新 Bootloader。
    fn write_bootloader_maintenance(&mut self, package: &F101Package, image: &[u8], on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<WriteReport>;
}

/// 生产后端：真实串口 + 真实 USB FEL。
#[derive(Debug, Default, Clone, Copy)]
pub struct F101Hardware;

impl FlashBackend for F101Hardware {
    fn open_loader(&mut self, port: &str, baud: u32, timing: &UartTiming) -> Result<Box<dyn LoaderSession>> {
        let link = SerialLink::open(port, baud).with_context(|| format!("以 {baud} 8N1 打开 F101 目标串口 {port} 失败"))?;
        Ok(Box::new(UartLoader::with_timing_baud(link, baud, timing.clone())))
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

    fn hello_with_window(&mut self, window: Duration) -> Result<HelloInfo> {
        UartLoader::hello_with_window(self, window)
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

    fn rts_reset(&mut self, pulse: Duration) -> Result<()> {
        UartLoader::rts_reset(self, pulse)
    }

    fn clear_console(&mut self) {
        // 复位前的控制台内容可能是上一轮启动的残留，不能当成本次启动证据。
        self.take_console();
    }

    fn wait_for_boot(&mut self, expected_source: &str, console_baud: u32, timeout: Duration, cancel: &AtomicBool) -> Result<BootMarkers> {
        UartLoader::wait_for_boot(self, expected_source, console_baud, timeout, cancel)
    }

    fn partinfo(&mut self) -> Result<Vec<PartitionInfo>> {
        UartLoader::partinfo(self)
    }

    fn write_bootloader_maintenance(&mut self, package: &F101Package, image: &[u8], on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<WriteReport> {
        UartLoader::write_bootloader_maintenance(self, package, image, on_progress, cancel)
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
    /// `run`/`bootloader_only` 预先读好的 Bootloader 镜像；其他请求在需要更新 Bootloader 时才读
    /// （UART 维护写与 FEL 都用这一份）。
    bootloader: Option<Vec<u8>>,
    writes: Vec<PlannedWrite>,
    erases: Vec<String>,
    /// 是否需要 UART（省略目标串口的 `bootloader_only` 不需要）。
    needs_uart: bool,
    /// 是否需要等待启动标记（只有 `run`）。
    verify_boot: bool,
    /// `flash bootloader`：无条件更新 Bootloader，不看 `assess` 结果。
    explicit_bootloader: bool,
}

impl Plan {
    fn prepare(request: &F101Request<'_>, package: &F101Package, archive: &mut SocArchive) -> Result<Self> {
        match request {
            F101Request::Run { script_overlay } => {
                package
                    .require_run_images()
                    .with_context(|| format!("F101 完整刷机需要固件包内的 {} 镜像", run_image_list()))?;
                ensure!(
                    package.source_id().is_some_and(|source| !source.trim().is_empty()),
                    "无法从 app.img 提取启动标记 source_id（没有 F101_CSDK_BOOT/F101_BOOT 启动行），无法核对刷机后的启动身份"
                );
                // 整包（含 bootloader）在任何硬件动作之前读完并按元数据核对 SHA-256。
                let bootloader = package.image_bytes("bootloader", archive)?;
                // 顺序固定：app → script；101 布局的 res 位置是保留区，不写。
                let mut writes = vec![PlannedWrite {
                    partition: "app".to_string(),
                    image: package.image_bytes("app", archive)?,
                    custom: false,
                }];
                // 脚本分区：用户脚本优先；旧包的 script.bin 次之；新 SDK 的包两者都没有时保持设备现状。
                match script_overlay {
                    Some(bytes) => writes.push(PlannedWrite {
                        partition: "script".to_string(),
                        image: custom_image(package, "script", bytes)?,
                        custom: true,
                    }),
                    None => {
                        if let Some(script) = package_script(package, archive)? {
                            writes.push(PlannedWrite {
                                partition: "script".to_string(),
                                image: script,
                                custom: false,
                            });
                        }
                    }
                }
                Ok(Self {
                    bootloader: Some(bootloader),
                    writes,
                    erases: Vec::new(),
                    needs_uart: true,
                    verify_boot: true,
                    explicit_bootloader: false,
                })
            }
            F101Request::Script { overlay } => {
                let (image, custom) = match overlay {
                    Some(bytes) => (custom_image(package, "script", bytes)?, true),
                    None => (package_script(package, archive)?.with_context(missing_script_hint)?, false),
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
                    explicit_bootloader: false,
                })
            }
            F101Request::WritePartition { partition, image } => {
                let partition = *partition;
                ensure!(
                    matches!(partition, "app" | "script" | "kv" | "littlefs"),
                    "F101 只支持写 app/script/kv/littlefs 分区，收到 {partition}（101 布局没有 res，升级暂存区不对外开放）"
                );
                let (image, custom) = match image {
                    Some(bytes) => {
                        ensure!(
                            matches!(partition, "script" | "kv" | "littlefs"),
                            "自定义镜像只允许写 script/kv/littlefs；{partition} 必须使用固件包内镜像（保留包内 SHA-256 校验）"
                        );
                        (custom_image(package, partition, bytes)?, true)
                    }
                    None if partition == "script" => (package_script(package, archive)?.with_context(missing_script_hint)?, false),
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
                    explicit_bootloader: false,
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
                    explicit_bootloader: false,
                })
            }
            F101Request::BootloaderOnly => Ok(Self {
                bootloader: Some(package.image_bytes("bootloader", archive).context("F101 固件包缺少 bootloader 镜像")?),
                writes: Vec::new(),
                erases: Vec::new(),
                needs_uart: false,
                verify_boot: false,
                explicit_bootloader: true,
            }),
        }
    }
}

/// 完整 run 需要的包内镜像角色清单（S3/S4 统一，来自 `luatos_soc`）。
fn run_image_list() -> String {
    F101_RUN_IMAGES.join("/")
}

/// 包内脚本镜像（旧包才有）。新 SDK 的 101 固件包不打包脚本，返回 `None`。
fn package_script(package: &F101Package, archive: &mut SocArchive) -> Result<Option<Vec<u8>>> {
    match package.image("script") {
        Some(_) => Ok(Some(package.image_bytes("script", archive)?)),
        None => Ok(None),
    }
}

/// 需要包内脚本却拿不到时的提示：引导用户用 `--script` 现场合成 LuaDB 写入脚本分区。
fn missing_script_hint() -> String {
    "F101 固件包不含脚本镜像（SDK 不再把 Lua 脚本打进 101 固件，script 分区由刷机时合成 LuaDB 写入）：请用 --script <Lua 目录> 指定 Lua 脚本".to_string()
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
    let mut plan = Plan::prepare(&request, package, archive)?;
    if plan.explicit_bootloader && !config.port.is_empty() {
        // 给了目标串口：`flash bootloader` 也先走 UART 维护写。
        plan.needs_uart = true;
    }
    let mut report = F101Report::new(request.name(), &config, package.source_id().map(str::to_string));
    let controller = match config.control_port.as_deref() {
        Some(port) => Some(backend.open_controller(port).with_context(|| format!("打开 F101 控制器串口 {port} 失败"))?),
        None => None,
    };
    let loader_candidates = config.loader_candidates(package);
    let initial_loader_baud = loader_candidates.first().copied().unwrap_or(DEFAULT_BAUD);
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
        loader_candidates,
        loader_baud: initial_loader_baud,
        hello: None,
        nor_write: NorWrite::NotStarted,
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

/// 整包刷机：必要时先更新 Bootloader（UART 维护写优先，失败降级 FEL），
/// 随后 UART 写 app/script 并验证启动标记。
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

/// 只更新 Bootloader（不碰 app/script/res）：给了目标串口就先走 UART 维护写，失败降级 FEL；
/// 省略目标串口时只走 USB FEL（没有可回连的 UART，FEL 的整包读回就是唯一证据）。
pub fn bootloader_only(package: &F101Package, archive: &mut SocArchive, options: &F101Options, on_progress: &ProgressCallback, cancel: Arc<AtomicBool>) -> Result<F101Report> {
    execute(&mut F101Hardware, F101Request::BootloaderOnly, package, archive, options, on_progress, cancel)
}

// ─── 会话状态机 ──────────────────────────────────────────────────────────────

/// 握手结果：`Missing` 才允许更新 Bootloader；协议不兼容在 `handshake` 里直接返回错误。
enum Handshake {
    Ready(HelloInfo),
    Missing(anyhow::Error),
}

/// 一次刷机会话：UART 入口、Bootloader 更新与后续写入都挂在它上面。
///
/// [`crate::f101::bootloader`] 只借用 `loader` 字段、[`Session::target_port`] 与下面几个
/// `pub(crate)` 方法；其余状态保持私有，避免更新器绕过入口策略直接操作会话。
pub(crate) struct Session<'a> {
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
    /// 当前可用的串口加载器会话（`None` 表示还没有会话可走 UART）。
    pub(crate) loader: Option<Box<dyn LoaderSession>>,
    /// 首次连接时要尝试的握手速率（按优先级）；显式 `--loader-baud` 时只有一项。
    loader_candidates: Vec<u32>,
    /// 当前/下一次打开串口使用的握手速率：Bootloader 更新成功后切换到新包的
    /// `download.bootloader_br`。
    loader_baud: u32,
    hello: Option<HelloInfo>,
    /// FEL 通道的 NOR 写入进度（只被 Bootloader 更新器读取）。
    nor_write: NorWrite,
    report: &'a mut F101Report,
}

/// FEL 通道的 NOR 写入进度：决定失败时能不能说「设备可能已无法从 NOR 启动」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NorWrite {
    /// 还没开始擦写：用户取消、探测/进入 FEL 失败都属这一档。
    NotStarted,
    /// 已发出擦写：失败时无法确定 NOR 里是什么内容。
    Started,
    /// 写入并整包读回校验完成。
    Completed,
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
    /// 执行计划：UART 入口（含必要时的 Bootloader 更新）→ 写入/擦除 → 启动验证。
    fn drive(&mut self) -> Result<()> {
        if !self.plan.needs_uart {
            // 只有 `flash bootloader` 会把 `needs_uart` 置 false；将来新增请求必须显式处理，
            // 不能在这里静默刷 Bootloader 并跳过 writes/erases/verify_boot。
            ensure!(self.plan.explicit_bootloader, "内部错误：只有 flash bootloader 可以跳过串口直接走 FEL");
            let image = self.bootloader_image()?;
            let outcome = bootloader::update(self, &UpdateReason::Explicit, &image)?;
            self.record_bootloader_update(&UpdateReason::Explicit, outcome);
            return Ok(());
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

    pub(crate) fn emit(&self, percent: f32, message: &str) {
        (self.on_progress)(&FlashProgress::info("F101", percent, message));
    }

    fn open_loader(&mut self) -> Result<Box<dyn LoaderSession>> {
        self.backend
            .open_loader(&self.config.port, self.loader_baud, &self.config.timing)
            .context("打开 F101 目标串口失败")
    }

    /// Bootloader 更新成功后，设备上的加载器已经换成包内版本：后续回连
    /// 必须按包声明的 `download.bootloader_br` 握手，而不是旧 Bootloader 的速率。
    pub(crate) fn adopt_package_loader_baud(&mut self) {
        self.loader_baud = self.package.bootloader_baud();
    }

    /// 让设备回到 Bootloader UART：配置了 RTS 就在同一条 UART 上脉冲目标串口 RTS，
    /// 否则有控制器就 EN 脉冲，都没有就明确提示人工复位。
    ///
    /// RTS 复位失败必须立即中止：线没接对时继续握手只会等到超时，还可能被误判成
    /// 「没有 Bootloader」而触发 FEL。
    fn enter_uart_mode(&mut self, loader: &mut dyn LoaderSession) -> Result<()> {
        if let Some(pulse) = self.config.rts_reset {
            self.emit(0.0, &format!("目标串口 RTS 复位：RTS 拉高 {} ms 触发 RESET，再拉低释放", pulse.as_millis()));
            loader.rts_reset(pulse).context("目标串口 RTS 复位失败：已中止，不再握手也不再写入分区")?;
            return Ok(());
        }
        let channels = self.config.channels;
        if self.controller.is_none() {
            self.emit(0.0, &format!("{PROMPT_UART_NO_CONTROLLER}（本次握手速率 {} 8N1）", self.loader_baud));
            return Ok(());
        }
        self.emit(
            0.0,
            &format!("控制器复位到 UART：释放 CH{} FEL，CH{} EN 脉冲 {} ms", channels.fel, channels.en, EN_PULSE.as_millis()),
        );
        let controller = self.controller.as_deref_mut().expect("已判断存在控制器");
        controller.enter_uart(channels.en, channels.fel, &self.cancel).context("控制器复位到 UART 模式失败")
    }

    /// 单个握手速率尝试窗口。
    ///
    /// 最后一个候选用完整的 `uart_timeout`（人工复位也要留足时间）；前面的候选在
    /// 自动复位（RTS/控制器）下只需要约 3 秒就能判断，避免为了探测另一个速率等 2 分钟。
    /// 人工复位没有可观察的复位动作，给 20 秒让人按下复位。
    fn candidate_window(&self, last: bool) -> Duration {
        if last {
            return self.config.uart_timeout;
        }
        if self.config.rts_reset.is_some() || self.config.control_port.is_some() {
            Duration::from_secs(3)
        } else {
            Duration::from_secs(20)
        }
    }

    /// 在 `window` 内持续发 HELLO；只有「没有应答」被认为是可恢复的握手失败。
    fn handshake(&mut self, loader: &mut dyn LoaderSession, window: Duration) -> Result<Handshake> {
        check_cancel(&self.cancel)?;
        let rts = match self.config.rts_reset {
            Some(pulse) => format!("RTS 仅在复位时拉高 {} ms", pulse.as_millis()),
            None => "RTS 保持低".to_string(),
        };
        self.emit(0.0, &format!("在 {} 秒内持续握手（{} 8N1，DTR 低，{rts}）", window.as_secs_f32(), self.loader_baud));
        match loader.hello_with_window(window) {
            Ok(info) => Ok(Handshake::Ready(info)),
            // 协议版本过高/为 0 是兼容性问题：直接返回，绝不降级去动 FEL。
            Err(error) if is_protocol_error(&error) => Err(error),
            Err(error) => Ok(Handshake::Missing(error)),
        }
    }

    /// 按候选速率逐个握手 → 全量比对 → 需要时更新 Bootloader → 采用会话。
    fn connect_uart(&mut self) -> Result<()> {
        let required = self.required;
        let candidates = self.loader_candidates.clone();
        let mut found: Option<(Box<dyn LoaderSession>, HelloInfo, Vec<PartitionInfo>)> = None;
        let mut missing: Option<anyhow::Error> = None;
        for (index, baud) in candidates.iter().enumerate() {
            let last = index + 1 == candidates.len();
            self.loader_baud = *baud;
            // 先打开串口：端口打不开只是配置错误，直接返回，连复位都不做。
            // 打开必须先于复位（RTS 脉冲/EN 脉冲），否则复位后到主机开始读之间的 HELLO 会漏掉。
            let mut loader = self.open_loader()?;
            self.enter_uart_mode(&mut *loader)?;
            match self.handshake(&mut *loader, self.candidate_window(last))? {
                Handshake::Ready(info) => {
                    let partinfo = match loader.partinfo() {
                        Ok(entries) => entries,
                        // 能力不足时设备本来就不接受 PARTINFO；交给 assess 报 MissingCapabilities。
                        Err(_) if !info.supports(CAP_PARTITION) => Vec::new(),
                        Err(error) => return Err(error.context(PARTINFO_FAILURE)),
                    };
                    found = Some((loader, info, partinfo));
                    if !last {
                        self.emit(0.0, &format!("加载器以 {baud} 8N1 握手成功（自动探测）"));
                    }
                    break;
                }
                Handshake::Missing(error) => {
                    missing = Some(error);
                    if !last {
                        self.emit(0.0, &format!("{baud} 8N1 握手无应答，尝试下一个握手速率"));
                    }
                }
            }
        }

        if found.is_none() {
            let error = missing.unwrap_or_else(|| anyhow::anyhow!("未收到 F101 串口加载器握手"));
            self.emit(0.0, &format!("未收到 F101 串口加载器握手（{error:#}）"));
        }

        let reason = if self.plan.explicit_bootloader {
            Some(UpdateReason::Explicit)
        } else {
            let state = match &found {
                Some((_, info, partinfo)) => HandshakeState::Ready {
                    hello: info,
                    partinfo: partinfo.as_slice(),
                },
                None => HandshakeState::Missing,
            };
            bootloader::assess(self.package, state, required)
        };

        let Some(reason) = reason else {
            let (loader, info, _) = found.expect("assess 返回 None 时必然已经握手");
            return self.adopt_loader(loader, info);
        };

        if !self.plan.explicit_bootloader && !self.config.update_bootloader {
            bail!("{}", bootloader::unauthorized_message(&reason));
        }

        if let Some((loader, info, _)) = found {
            self.report.hello_before_fel = Some(HelloRecord::from_hello(info));
            self.adopt_loader(loader, info)?;
        }
        let image = self.bootloader_image()?;
        let outcome = bootloader::update(self, &reason, &image)?;
        self.record_bootloader_update(&reason, outcome);
        Ok(())
    }

    /// 重新建立 loader 会话：丢弃旧会话 → 打开新 UART → RTS/EN 复位或人工提示 → HELLO → 切速。
    ///
    /// COMMITTED 只能靠真正复位解除（`RESET`、目标串口 RTS 脉冲、EN 脉冲/断电、或人工复位）：
    /// 设备会忽略不同会话号的 `HELLO`，所以这一步必须带复位；只换会话号是无效的。
    ///
    /// 这里**不做**能力门禁：更新 Bootloader 之后「握手成功但能力仍缺」必须由调用方的
    /// [`Session::reassess`] 报出具体原因并停下，否则会被误当成「回连握手失败」再擦写一次
    /// Bootloader（来回擦写只会增加变砖概率）。
    pub(crate) fn reconnect_loader(&mut self) -> Result<()> {
        // 旧会话已经不可用；同一个串口也不能同时打开两次，所以先丢掉再打开。
        self.loader = None;
        let mut loader = self.open_loader()?;
        self.enter_uart_mode(&mut *loader)?;
        self.emit(0.0, &format!("重新握手：等待 F101 串口加载器 HELLO（{} 8N1）", self.loader_baud));
        let info = match self.handshake(&mut *loader, self.config.uart_timeout)? {
            Handshake::Ready(info) => info,
            Handshake::Missing(error) => bail!(
                "{} 秒内没等到 F101 串口加载器重新握手（{error:#}）：请确认设备已复位回 Bootloader",
                self.config.uart_timeout.as_secs_f32()
            ),
        };
        self.adopt_loader(loader, info)
    }

    /// [`Session::reconnect_loader`] + 能力门禁：后续分区写入要求加载器满足本次操作的能力位。
    ///
    /// `drive` 在写下一个分区/擦除之前用它换会话；只更新 Bootloader 之后的回连走
    /// [`Session::reconnect_loader`]，把能力判定留给 `assess`。
    fn reenter_loader(&mut self) -> Result<()> {
        self.reconnect_loader()?;
        let info = self.hello.context("尚未与 F101 串口加载器握手")?;
        ensure!(
            info.supports(self.required),
            "重新握手后加载器仍缺少{}（能力字 0x{:08X}），后续分区不再写入",
            missing_text(&info, self.required),
            info.capabilities
        );
        Ok(())
    }

    /// 记录本次 Bootloader 更新的通道与证据。
    fn record_bootloader_update(&mut self, reason: &UpdateReason, outcome: UpdateOutcome) {
        self.report.bootloader_update = Some(BootloaderUpdateRecord {
            reason: bootloader::describe(reason),
            channel: outcome.channel,
            readback_verified: outcome.readback_verified,
        });
    }

    /// FEL 通道的 NOR 写入进度（`bootloader` 用它判断失败时能不能说 NOR 可能坏了）。
    pub(crate) fn nor_write(&self) -> NorWrite {
        self.nor_write
    }

    /// 目标串口（`bootloader` 判断「能不能回连核对」时只读这一项）。
    pub(crate) fn target_port(&self) -> &str {
        &self.config.port
    }

    /// 实际使用的传输速率。
    ///
    /// 新 Bootloader 以 6 Mbaud 握手后不接受 BAUD 切回 115200；这种情况下配置里的
    /// 默认 115200 不能照搬，直接沿用握手速率。显式配置 1/2/6 Mbaud 时仍按配置切速。
    fn effective_baud(&self) -> u32 {
        if self.loader_baud != DEFAULT_BAUD && self.config.baud == DEFAULT_BAUD {
            self.loader_baud
        } else {
            self.config.baud
        }
    }

    /// 采用已握手的加载器：切速并记录证据。
    fn adopt_loader(&mut self, mut loader: Box<dyn LoaderSession>, info: HelloInfo) -> Result<()> {
        let baud = self.effective_baud();
        loader.select_baud(baud).context("切换 F101 串口速率失败")?;
        self.report.baud = baud;
        self.emit(
            0.0,
            &format!("F101 串口加载器就绪：协议 v{}，能力字 0x{:08X}，速率 {}", info.protocol_version, info.capabilities, baud),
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
            .context("F101 固件包缺少可用的 Bootloader 镜像，无法更新 Bootloader")
    }

    /// 用当前会话重新读取 `PARTINFO` 并判定是否仍需更新。
    pub(crate) fn reassess(&mut self) -> Result<Option<UpdateReason>> {
        let required = self.required;
        let hello = self.hello.context("尚未与 F101 串口加载器握手")?;
        let partinfo = {
            let loader = self.loader.as_mut().context("尚未建立 F101 串口加载器会话")?;
            match loader.partinfo() {
                Ok(entries) => entries,
                // 能力不足时设备本来就不接受 PARTINFO；交给 assess 报 MissingCapabilities。
                Err(_) if !hello.supports(CAP_PARTITION) => Vec::new(),
                Err(error) => return Err(error.context(PARTINFO_FAILURE)),
            }
        };
        let state = HandshakeState::Ready {
            hello: &hello,
            partinfo: &partinfo,
        };
        Ok(bootloader::assess(self.package, state, required))
    }

    /// 用当前 UART 会话做一次 Bootloader 维护写。
    pub(crate) fn write_bootloader_over_uart(&mut self, image: &[u8]) -> Result<WriteReport> {
        let loader = self.loader.as_mut().context("尚未建立 F101 串口加载器会话")?;
        loader.write_bootloader_maintenance(self.package, image, self.on_progress, &self.cancel)
    }

    /// 探测 →（必要时）进入 FEL 模式 → 写 Bootloader → 松开 FEL。
    ///
    /// 已经枚举到 FEL 设备时直接用，不再执行进入 FEL 的复位序列。
    pub(crate) fn flash_bootloader_via_fel(&mut self, image: &[u8]) -> Result<()> {
        let selector = self.config.fel_device.clone();
        let channels = self.config.channels;
        let manual = self.controller.is_none();

        match self.probe_fel(selector.as_deref())? {
            FelProbe::Present => self.emit(
                0.0,
                "已枚举到 F101 FEL 设备：现在访问 SPI NOR 写 Bootloader（FEL 会短路 NOR 片选，若读写失败请先松开 FEL 触点）",
            ),
            FelProbe::Missing | FelProbe::NotReady(_) => {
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
            }
        }

        self.emit(0.0, "FEL 在线：只更新 Bootloader（其他分区零写入），写完读回整包核对 SHA-256");
        // 从这里开始 NOR 可能已被擦写：之后的失败不能再声称「设备没被碰」。
        self.nor_write = NorWrite::Started;
        let identity = self
            .backend
            .flash_bootloader(self.package, image, selector.as_deref(), self.on_progress, Arc::clone(&self.cancel))
            .context("通过 FEL 更新 F101 Bootloader 失败")?;
        self.nor_write = NorWrite::Completed;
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
            // 没有目标串口时 update() 直接返回、不会回连握手：要求「复位回 Bootloader UART」是假的。
            if self.target_port().is_empty() {
                self.emit(0.0, PROMPT_FEL_NO_TARGET_PORT);
            } else if self.config.rts_reset.is_some() {
                // 配置了 RTS 复位就别再要求人工复位：接下来 reconnect_loader 会在同一个串口上自动脉冲 RTS（只回连，不做能力门禁）。
                self.emit(0.0, "Bootloader 已通过 FEL 更新：接下来由目标串口 RTS 复位回到 Bootloader UART（无需人工复位）");
            } else {
                self.emit(0.0, PROMPT_FEL_MANUAL_RESET);
            }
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
                    self.emit(
                        0.0,
                        &format!("正在等待 NOR 恢复（FEL 会短路 NOR 片选）：{} ms 后再访问 SPI NOR", MANUAL_FEL_RELEASE_SETTLE.as_millis()),
                    );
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

    /// 复位并等待启动行 `F101_BOOT`/`F101_CSDK_BOOT source=<source_id>` 与就绪证据：
    /// 显式标记 `F101_UART_READY`/`F101_CSDK_READY`，或 `luat_main()` 打印的 `LuatOS@<型号>` 版本行。
    ///
    /// 优先设备 `RESET`（可选能力），否则用目标串口 RTS 脉冲，再次是控制器 EN 脉冲，
    /// 最后才是人工复位。`RESET` 失败不算致命：设备在 `COMMIT` 后本来就会自动启动，
    /// 标记照样是有效证据，但报告必须如实写成「自动启动」，不能冒充 RESET 成功。
    /// RTS 与控制器则是真的把设备拉了复位：失败就中止，不继续等启动标记。
    fn verify_boot(&mut self) -> Result<()> {
        let source = self
            .report
            .source_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .context("app.img 缺少启动行，无法核对启动标记 source=<source_id>")?;
        let mut loader = self.loader.take().context("尚未建立 F101 串口加载器会话")?;
        let hello = self.hello.context("尚未与 F101 串口加载器握手")?;
        // 先清掉复位前的控制台内容，避免把上一轮启动的标记当成本次证据。
        loader.clear_console();
        let reset = if hello.supports(CAP_DEVICE_CONTROL) {
            self.emit(0.0, "请求设备软件复位（RESET），等待启动行与就绪标记");
            match loader.software_reset() {
                Ok(()) => ResetSource::Device,
                Err(error) => {
                    self.emit(0.0, &format!("设备软件复位（RESET）失败：{error:#}；设备在 COMMIT 后约 2 秒会自动启动，继续等待启动标记"));
                    ResetSource::Automatic
                }
            }
        } else if let Some(pulse) = self.config.rts_reset {
            self.emit(0.0, "加载器不支持 RESET：用目标串口 RTS 脉冲复位，等待启动行与就绪标记");
            loader.rts_reset(pulse).context("目标串口 RTS 复位失败，无法继续等待启动标记")?;
            ResetSource::Rts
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
        let console_baud = self.package.log_baud();
        self.emit(0.0, &format!("按固件包声明的控制台速率 {console_baud} 监听启动日志"));
        let markers = loader
            .wait_for_boot(&source, console_baud, self.config.boot_timeout, &self.cancel)
            .with_context(|| format!("等待 F101 启动标记失败（source={source}）"))?;
        self.emit(
            100.0,
            &format!(
                "启动证据：source={} + 就绪证据（{READY_EVIDENCE}；复位来源 {}）",
                markers.boot_source,
                match reset {
                    ResetSource::Device => "设备 RESET",
                    ResetSource::Rts => "目标串口 RTS",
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
pub(crate) fn missing_capabilities(info: &HelloInfo, required: u32) -> Vec<&'static str> {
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

    use super::*;
    use crate::f101::controller::{ControllerLink, OP_OFF, OP_ON};
    use crate::f101::fel::FelProbeError;
    use crate::f101::uart::{partition_id, Codec, HostRejected, PARTITION_APP, PARTITION_BOOTLOADER, PARTITION_FLAG_READ};

    /// 测试分区表：几何与 101 布局一致（16 MiB NOR，6 个分区连成整片）。
    const TEST_PARTITIONS: [(&str, u32, u32); 6] = [
        ("app", 0x020000, 0x380000),
        ("script", 0x3A0000, 0x380000),
        ("kv", 0xFF0000, 0x010000),
        ("littlefs", 0xC20000, 0x3D0000),
        ("bootloader", 0x000000, 0x020000),
        ("upgrade", 0x720000, 0x500000),
    ];
    const FLASH_SIZE: u64 = 0x100_0000;
    const APP_LIMIT: u32 = 0x38_0000;
    const SOURCE_ID: &str = "f101-workflow-test";
    /// 完整能力：分区写 + 维护写 + 设备 RESET（维护写只供协议层维护写，不参与 run）。
    const FULL_CAPABILITIES: u32 = CAP_PARTITION | CAP_MAINTENANCE | CAP_DEVICE_CONTROL;
    /// 完整 run 的最低能力：只要有分区读写。
    const NO_RESET_CAPABILITIES: u32 = CAP_PARTITION;

    /// 能通过 `egon_image_valid` 的 8192 字节 eGON 镜像（`jal x0, 0x40`）。
    fn egon_bootloader() -> Vec<u8> {
        const SIZE: usize = 8192;
        let mut image = vec![0u8; SIZE];
        // JAL x0, 0x40：opcode 0x6F + 分散存储的立即数。
        let offset = 0x40u32;
        let instruction = 0x6f | (((offset >> 12) & 0xff) << 12) | (((offset >> 11) & 1) << 20) | (((offset >> 1) & 0x3ff) << 21) | (((offset >> 20) & 1) << 31);
        image[..4].copy_from_slice(&instruction.to_le_bytes());
        image[4..12].copy_from_slice(b"eGON.BT0");
        image[16..20].copy_from_slice(&(SIZE as u32).to_le_bytes());
        // 校验和：第 3 个字按固定种子计入。
        let mut sum = 0u32;
        for (index, chunk) in image.as_chunks::<4>().0.iter().enumerate() {
            let word = if index == 3 { 0x5f0a_6c39 } else { u32::from_le_bytes(*chunk) };
            sum = sum.wrapping_add(word);
        }
        image[12..16].copy_from_slice(&sum.to_le_bytes());
        image
    }

    /// 最小 ZIP .soc：info.json + 需要的角色镜像。
    struct Fixture {
        _file: tempfile::NamedTempFile,
        package: F101Package,
        app: Vec<u8>,
        script: Vec<u8>,
        bootloader: Vec<u8>,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_images(&["bootloader", "app", "script"])
        }

        /// F101S4 测试夹具：chip.type 换成 S4，分区几何沿用同一份 101 布局。
        fn s4() -> Self {
            Self::build(&["bootloader", "app", "script"], Some(SOURCE_ID), "f101s4", true)
        }

        /// 新 SDK 的 101 包：`info.json` 仍声明 `script.file`（现场合成的镜像名与 VM 参数），
        /// 但归档里没有 script.bin；`partitions.json` 仍有 script 分区。
        fn modern(chip_type: &str) -> Self {
            Self::build(&["bootloader", "app", "script"], Some(SOURCE_ID), chip_type, false)
        }

        fn with_images(names: &[&str]) -> Self {
            Self::build(names, Some(SOURCE_ID), "f101s3", true)
        }

        /// `names` 只挑角色分区（bootloader/app/script，其它名字忽略，分区分量与镜像一起取舍）；
        /// `script_embedded` 决定归档里是否真的带 `script.bin`（`info.json` 的 `script` 段始终声明，
        /// 新 SDK 的包只是没有这个文件）；`source_id` 决定 app 镜像里是否带
        /// `F101_CSDK_BOOT … source=` 启动行。
        fn build(names: &[&str], source_id: Option<&str>, chip_type: &str, script_embedded: bool) -> Self {
            Self::build_with_log_br(names, source_id, chip_type, script_embedded, DEFAULT_BAUD)
        }

        /// 固件包声明自己的应用控制台速率（新 SDK 的 101 包把 `user.log_br` 设成 6000000）。
        fn with_log_br(log_br: u32) -> Self {
            Self::build_with_log_br(&["bootloader", "app", "script"], Some(SOURCE_ID), "f101s3", true, log_br)
        }

        fn build_with_log_br(names: &[&str], source_id: Option<&str>, chip_type: &str, script_embedded: bool, log_br: u32) -> Self {
            let bootloader = egon_bootloader();
            let mut app = vec![0x11u8; 8192];
            if let Some(source) = source_id {
                app.extend_from_slice(format!("\0F101_CSDK_BOOT board=air8607 model={chip_type} source={source}\n\0").as_bytes());
            }
            let script = b"script-image-for-f101-workflow".to_vec();
            let files: [(&str, &str, &Vec<u8>); 3] = [("bootloader", "bootloader.bin", &bootloader), ("app", "app.img", &app), ("script", "script.bin", &script)];
            let mut partitions = serde_json::Map::new();
            for (name, offset, size) in TEST_PARTITIONS {
                // 角色分区只按 `names` 生成（缺哪个角色，包就真的没有那个分区/镜像）。
                if matches!(name, "bootloader" | "app" | "script") && !names.contains(&name) {
                    continue;
                }
                partitions.insert(name.to_string(), serde_json::json!({"offset": format!("0x{offset:X}"), "size": format!("0x{size:X}")}));
            }
            let layout = serde_json::json!({
                "firmware_type": 101,
                "flash_size": format!("0x{FLASH_SIZE:X}"),
                "erase_size": "0x1000",
                "partitions": partitions,
            });
            let info = serde_json::json!({
                "version": 1,
                "chip": {"type": chip_type},
                "rom": {"file": "app.img"},
                "script": {"file": "script.bin", "lua": "5.3", "bitw": 64, "use-luac": true, "use-debug": true},
                "download": {"bl_addr": "0", "app_addr": "20000", "script_addr": "3A0000",
                             "bootloader_br": "6000000", "force_br": "6000000"},
                "user": {"log_br": log_br.to_string(), "type": "soc"},
            });

            let file = tempfile::NamedTempFile::new().unwrap();
            let mut writer = zip::ZipWriter::new(file.reopen().unwrap());
            let options = zip::write::SimpleFileOptions::default();
            for (name, data) in [
                ("info.json", serde_json::to_vec(&info).unwrap()),
                (luatos_soc::F101_PARTITIONS_FILE, serde_json::to_vec(&layout).unwrap()),
            ] {
                writer.start_file(name, options).unwrap();
                writer.write_all(&data).unwrap();
            }
            for (partition, file_name, data) in files {
                if names.contains(&partition) && (script_embedded || partition != "script") {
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
        /// RTS→RESET 线路没接好：pulse 直接失败。
        fail_rts: bool,
        /// 加载器上报的 PARTINFO（offset, size, flags）；`None` 表示与包内布局一致。
        partitions: Option<Vec<(u32, u32, u32)>>,
        /// UART 维护写 Bootloader 失败。
        fail_bootloader_maintenance: bool,
        /// UART 维护写 Bootloader 被主机侧校验拒绝（镜像不是 eGON 之类）。
        reject_bootloader_maintenance: bool,
        /// `PARTINFO` 读取失败（模拟串口超时/CRC/应答长度不符）。
        fail_partinfo: bool,
    }

    impl LoaderScript {
        fn uart(capabilities: u32) -> Self {
            Self {
                hello: HelloReply::Info { capabilities },
                fail_partition: None,
                cancel_on_failure: false,
                fail_reset: false,
                fail_rts: false,
                partitions: None,
                fail_bootloader_maintenance: false,
                reject_bootloader_maintenance: false,
                fail_partinfo: false,
            }
        }

        fn missing() -> Self {
            Self {
                hello: HelloReply::Missing,
                fail_partition: None,
                cancel_on_failure: false,
                fail_reset: false,
                fail_rts: false,
                partitions: None,
                fail_bootloader_maintenance: false,
                reject_bootloader_maintenance: false,
                fail_partinfo: false,
            }
        }

        fn protocol(version: u32) -> Self {
            Self {
                hello: HelloReply::Protocol(version),
                fail_partition: None,
                cancel_on_failure: false,
                fail_reset: false,
                fail_rts: false,
                partitions: None,
                fail_bootloader_maintenance: false,
                reject_bootloader_maintenance: false,
                fail_partinfo: false,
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

        fn rts_fails(mut self) -> Self {
            self.fail_rts = true;
            self
        }

        fn with_partitions(mut self, partitions: Vec<(u32, u32, u32)>) -> Self {
            self.partitions = Some(partitions);
            self
        }

        fn fail_bootloader_maintenance(mut self) -> Self {
            self.fail_bootloader_maintenance = true;
            self
        }

        fn reject_bootloader_maintenance(mut self) -> Self {
            self.reject_bootloader_maintenance = true;
            self
        }

        fn fail_partinfo(mut self) -> Self {
            self.fail_partinfo = true;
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
        /// 每次打开串口时使用的握手速率。
        loader_bauds: Vec<u32>,
        controller_opens: usize,
        hello_calls: usize,
        bauds: Vec<u32>,
        writes: Vec<RecordedWrite>,
        erases: Vec<String>,
        resets: usize,
        boot_waits: Vec<String>,
        /// 等待启动标记时使用的控制台速率（必须等于固件包的 `user.log_br`）。
        console_bauds: Vec<u32>,
        fel_probes: usize,
        bootloader_flashes: Vec<Vec<u8>>,
        /// UART 维护写 Bootloader 的镜像记录。
        bootloader_maintenance: Vec<Vec<u8>>,
        fail_fel: bool,
        /// FEL 烧录被主机侧校验拒绝（镜像结构非法之类）。
        reject_fel: bool,
        /// 探测 FEL 时置位取消标志（模拟用户在等 FEL 时按了 Ctrl-C）。
        cancel_on_fel_probe: bool,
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
        /// 目标串口 RTS 复位模式：人工复位没人能观察，`open_loader` 不得代替它清 COMMITTED。
        rts_mode: bool,
        /// RTS 复位脉冲的脉宽（与设备 `RESET` 的 `resets` 分开计数）。
        rts_pulses: Vec<Duration>,
        /// 关键动作顺序：`open@N` / `hello@N` / `ctl:3:on` / `rts@N` / `write:app@N` / `reset@N` / `boot@N`。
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
        fn open_loader(&mut self, _port: &str, baud: u32, _timing: &UartTiming) -> Result<Box<dyn LoaderSession>> {
            let script = self.next_script();
            let session_id = {
                let mut log = self.log.borrow_mut();
                log.loader_opens += 1;
                log.loader_bauds.push(baud);
                log.next_session += 1;
                let session_id = log.next_session;
                // 真机 `main.c`：换会话号只让旧会话失效（旧会话的帧被忽略），`HELLO` 不清 `phase`。
                log.session = session_id;
                // 手动模式没有控制器，人工复位这个物理动作没人能观察：按提示当作已复位。
                // 但配置了 RTS 复位时物理复位是可观察的（`rts@N`），必须由 `rts_reset` 自己清 COMMITTED，
                // 否则这条测试就证明不了「第二分区真的靠 RTS 解除了 COMMITTED」。
                if !log.has_controller && !log.rts_mode {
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
            {
                let mut log = self.log.borrow_mut();
                log.controller_opens += 1;
                log.has_controller = true;
            }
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
            if log.cancel_on_fel_probe {
                log.cancel.store(true, Ordering::Relaxed);
            }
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
            if log.reject_fel {
                return Err(anyhow::Error::new(HostRejected("模拟 FEL 镜像 eGON 结构非法".to_string())));
            }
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

        /// RTS→RESET 是同一条 UART 上的物理复位：会话不变，COMMITTED 被清掉。
        ///
        /// 尝试本身也要留痕（`rts@N`），失败时只记尝试、不清 COMMITTED，才能证明失败确实中止了流程。
        fn rts_reset(&mut self, pulse: Duration) -> Result<()> {
            self.check_session()?;
            self.note(format!("rts@{}", self.session_id));
            if self.script.fail_rts {
                bail!("模拟：RTS→RESET 没有接到复位线");
            }
            let mut log = self.log.borrow_mut();
            log.rts_pulses.push(pulse);
            log.committed = false;
            Ok(())
        }

        fn clear_console(&mut self) {}

        fn wait_for_boot(&mut self, expected_source: &str, console_baud: u32, _timeout: Duration, _cancel: &AtomicBool) -> Result<BootMarkers> {
            self.check_session()?;
            {
                let mut log = self.log.borrow_mut();
                log.boot_waits.push(expected_source.to_string());
                log.console_bauds.push(console_baud);
                log.events.push(format!("boot@{}", self.session_id));
            }
            Ok(BootMarkers {
                boot_source: expected_source.to_string(),
                ready: true,
            })
        }

        fn partinfo(&mut self) -> Result<Vec<PartitionInfo>> {
            self.check_writable()?;
            if self.script.fail_partinfo {
                bail!("模拟 PARTINFO 读取失败：应答超时");
            }
            let entries = self.script.partitions.clone().unwrap_or_else(loader_partitions);
            Ok(entries
                .into_iter()
                .enumerate()
                .map(|(index, (offset, size, flags))| PartitionInfo {
                    id: index as u32,
                    offset,
                    size,
                    flags,
                })
                .collect())
        }

        fn write_bootloader_maintenance(&mut self, _package: &F101Package, image: &[u8], _on_progress: &ProgressCallback, _cancel: &AtomicBool) -> Result<WriteReport> {
            self.check_writable()?;
            // 尝试本身也要留痕（失败也算试过），否则「必须先尝试 UART 维护写」无法断言。
            self.log.borrow_mut().bootloader_maintenance.push(image.to_vec());
            self.note(format!("maint-boot@{}", self.session_id));
            if self.script.fail_bootloader_maintenance {
                bail!("模拟 UART 维护写 Bootloader 失败");
            }
            if self.script.reject_bootloader_maintenance {
                return Err(anyhow::Error::new(HostRejected("模拟镜像不是 eGON".to_string())));
            }
            self.log.borrow_mut().committed = true;
            Ok(WriteReport {
                partition: "bootloader".to_string(),
                partition_id: PARTITION_BOOTLOADER,
                image_size: u32::try_from(image.len()).unwrap(),
                image_crc32: crc32fast::hash(image),
                codec: Codec::Raw,
                packed_size: u32::try_from(image.len()).unwrap(),
                frame_bytes: 1024,
                nor_readback_verified: true,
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
            loader_baud: Some(DEFAULT_BAUD),
            control_port: control.map(str::to_string),
            rts_reset: None,
            en_channel: 3,
            fel_channel: 4,
            fel_device: None,
            uart_timeout: Duration::from_millis(120),
            fel_timeout: Duration::from_millis(150),
            boot_timeout: Duration::from_millis(150),
            update_bootloader: false,
            timing: UartTiming {
                response: Duration::from_millis(5),
                hello_window: Duration::from_millis(20),
                hello_interval: Duration::from_millis(2),
                commit: Duration::from_millis(20),
                poll: Duration::from_millis(1),
            },
        }
    }

    /// 不指定 `--loader-baud`：由工作流按包内 `bootloader_br` 和回退速率自动探测。
    fn auto_options(control: Option<&str>) -> F101Options {
        F101Options {
            loader_baud: None,
            ..options(control)
        }
    }

    /// 报告 JSON 的 `rts_reset_ms` 如实反映配置：100 ms 输出 100，未启用 RTS 输出 null。
    #[test]
    fn report_json_rts_reset_ms_is_100_or_null() {
        let config = options(None).validate().expect("合法选项");
        let without_rts = serde_json::to_value(F101Report::new("run", &config, None)).expect("报告可序列化");
        assert!(without_rts["rts_reset_ms"].is_null(), "未配置 RTS 时 JSON 必须是 null: {without_rts}");

        let config = F101Options {
            rts_reset: Some(Duration::from_millis(100)),
            ..options(None)
        }
        .validate()
        .expect("RTS 选项合法");
        let with_rts = serde_json::to_value(F101Report::new("run", &config, None)).expect("报告可序列化");
        assert_eq!(with_rts["rts_reset_ms"], serde_json::json!(100), "RTS 报告必须带实际脉宽: {with_rts}");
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

    /// 事件首次出现的位置。
    fn event_position(events: &[String], needle: &str) -> usize {
        events.iter().position(|event| event == needle).unwrap_or_else(|| panic!("缺少事件 {needle}：{events:?}"))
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
        assert_eq!(report.rts_reset_ms, None, "未配置 RTS 时报告不得虚构脉宽");
        let json = serde_json::to_value(&report).expect("报告可序列化");
        assert!(json["rts_reset_ms"].is_null(), "无 RTS 的 JSON 报告必须为 null: {json}");
        assert!(report.fel.is_none());
        assert!(!report.bootloader_readback_verified);
        let state = backend.log.borrow();
        assert_eq!(state.fel_probes, 0, "能力足够时不得访问 FEL");
        assert!(state.bootloader_flashes.is_empty());
        assert_eq!(partitions(&state), vec!["app", "script"], "run 只写 app/script，旧包 res 不参与");
        assert!(state.writes.iter().all(|write| !write.custom));
        assert_eq!(state.writes[0].bytes, fixture.app.len());
        assert_eq!(state.writes[1].bytes, fixture.script.len());
        // 每个分区 COMMIT 后设备进入 COMMITTED，必须换会话重新握手（含重新切速）。
        assert_eq!(state.loader_opens, 2, "app/script 各自一个会话");
        assert_eq!(state.bauds, vec![DEFAULT_BAUD; 2]);

        // 控制器：每个会话一次「释放 FEL + EN 脉冲」，清理只发 OFF。
        let frames = backend.frames();
        let entry = [(4, OP_OFF), (3, OP_ON), (3, OP_OFF)];
        assert_eq!(&frames[..6], entry.repeat(2).as_slice(), "每个会话都要重新 EN 复位：{frames:?}");
        assert!(frames[6..].iter().all(|(_, op)| *op == OP_OFF), "清理只发 OFF：{frames:?}");

        let boot = report.boot.expect("run 必须有启动证据");
        assert_eq!(boot.source_id, SOURCE_ID);
        assert_eq!(boot.boot_source, SOURCE_ID);
        assert!(boot.ready);
        assert_eq!(boot.reset, ResetSource::Device, "优先设备 RESET");
        assert_eq!(state.resets, 1);
        assert_eq!(report.hello.unwrap().capabilities, FULL_CAPABILITIES);
        assert!(report.hello_before_fel.is_none());
    }

    /// 每个分区 COMMIT 后重新握手：app 后一次；script 是最后会话，写完后不再重连，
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
        assert_eq!(state.loader_opens, 2, "app/script 各一个会话：{:?}", state.events);
        assert_session_order(&state.events, 1, "app");
        assert_session_order(&state.events, 2, "script");
        assert!(!state.events.iter().any(|event| event == "open@3"), "script 之后不得再重连：{:?}", state.events);
        assert_eq!(en_pulses(&state.events), 2, "两个入口各一次 EN 脉冲（启动复位走设备 RESET）");
        assert!(state.events.iter().any(|event| event == "reset@2"), "RESET 必须在最后一个会话上：{:?}", state.events);
        assert!(state.events.iter().any(|event| event == "boot@2"), "启动标记必须在最后一个会话上：{:?}", state.events);
        let position = |needle: &str| state.events.iter().position(|event| event == needle).unwrap_or_else(|| panic!("缺少 {needle}"));
        assert!(
            position("write:script@2") < position("reset@2") && position("reset@2") < position("boot@2"),
            "script 写完之后才复位，再等启动标记：{:?}",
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
        assert_eq!(partitions(&state), vec!["app"], "script 零写入");
        assert_eq!(state.loader_opens, 2);
        assert_eq!(state.bootloader_flashes.len(), 0, "不得因重连失败去动 Bootloader");
        assert!(state.boot_waits.is_empty(), "没有启动验证");
    }

    /// 假加载器的 COMMITTED 约束就是真机行为：同一会话连续写两个分区必须失败。
    /// （旧实现「一个 loader 会话连写 app/script」会在这里先红。）
    #[test]
    fn fake_loader_rejects_second_write_in_committed_phase() {
        let fixture = Fixture::new();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let mut loader = backend.open_loader("COM36", DEFAULT_BAUD, &UartTiming::default()).expect("打开会话");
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

    // ─── Bootloader 更新：UART 优先，失败降级 FEL ───

    fn authorized_options(control: Option<&str>) -> F101Options {
        F101Options {
            update_bootloader: true,
            ..options(control)
        }
    }

    /// 设备上报的 PARTINFO：默认与包内布局一致。
    fn loader_partitions() -> Vec<(u32, u32, u32)> {
        TEST_PARTITIONS.iter().map(|(_, offset, size)| (*offset, *size, PARTITION_FLAG_READ)).collect()
    }

    /// 设备报旧布局的加载器脚本（kv 在 0xE70000）：用来触发 `LayoutMismatch`。
    fn stale_loader() -> LoaderScript {
        let mut stale = loader_partitions();
        stale[2] = (0xE7_0000, 0x1_0000, PARTITION_FLAG_READ);
        LoaderScript::uart(FULL_CAPABILITIES).with_partitions(stale)
    }

    /// 更新完成、重新握手后设备按包内新布局上报（`partitions: None`）。
    fn updated_loader() -> LoaderScript {
        LoaderScript::uart(FULL_CAPABILITIES)
    }

    #[test]
    fn layout_mismatch_updates_bootloader_over_uart_first() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![stale_loader(), updated_loader()]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("授权后应当先走 UART 维护写");

        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1, "必须先尝试 UART 维护写");
        assert!(state.bootloader_flashes.is_empty(), "UART 成功时不得碰 FEL");
        let update = report.bootloader_update.expect("报告必须记录更新通道");
        assert_eq!(update.channel, BootloaderChannel::Uart);
        assert!(update.readback_verified);
        assert!(update.reason.contains("布局"), "{}", update.reason);
    }

    #[test]
    fn unauthorized_update_fails_before_hardware() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![stale_loader()]);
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
        .expect_err("未授权必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("--update-bootloader"), "{text}");
        let state = backend.log.borrow();
        assert!(state.bootloader_maintenance.is_empty(), "未授权不得写 Bootloader");
        assert!(state.bootloader_flashes.is_empty());
        assert!(state.writes.is_empty(), "未授权不得写任何分区");
    }

    #[test]
    fn uart_failure_falls_back_to_fel_when_device_present() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![stale_loader().fail_bootloader_maintenance(), updated_loader()]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("UART 失败后应当降级 FEL");
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1);
        assert_eq!(state.bootloader_flashes.len(), 1, "必须降级到 FEL 写 Bootloader");
        assert_eq!(report.bootloader_update.unwrap().channel, BootloaderChannel::Fel);
    }

    #[test]
    fn uart_failure_enters_fel_mode_when_no_device_present() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![stale_loader().fail_bootloader_maintenance(), updated_loader()]);
        // 第一次探测没有设备 → 必须进入 FEL 模式；之后控制器轮询与复查都能枚举到。
        backend.log.borrow_mut().probe_default = ProbeOutcome::Present;
        backend.log.borrow_mut().probes = VecDeque::from([ProbeOutcome::Missing, ProbeOutcome::Present, ProbeOutcome::Present, ProbeOutcome::Present]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("没有 FEL 设备时应当进入 FEL 模式");
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_flashes.len(), 1);
        assert!(state.events.iter().any(|event| event == "ctl:4:on"), "必须走控制器进入 FEL：{:?}", state.events);
        // FEL 触点会短路 NOR 片选：写完必须松开，而且必须早于回连时重新打开串口。
        let flash = event_position(&state.events, "fel-flash");
        let tail = &state.events[flash..];
        let release = tail
            .iter()
            .position(|event| event == "ctl:4:off")
            .map(|offset| flash + offset)
            .expect("FEL 写完必须松开 FEL 触点");
        let reopen = tail
            .iter()
            .position(|event| event.starts_with("open@"))
            .map(|offset| flash + offset)
            .expect("FEL 之后必须重新打开串口回连");
        assert!(release > flash, "松开 FEL 必须在写入之后：{:?}", state.events);
        assert!(release < reopen, "松开 FEL 必须在回连打开串口之前：{:?}", state.events);
        assert_eq!(report.bootloader_update.unwrap().channel, BootloaderChannel::Fel);
    }

    #[test]
    fn bootloader_only_prefers_uart_and_skips_fel() {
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
            // 显式 `flash bootloader` 自带授权：不带 --update-bootloader 也必须能走 UART。
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("显式更新应当成功");
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1);
        assert!(state.bootloader_flashes.is_empty(), "UART 成功时不得碰 FEL");
        assert_eq!(report.bootloader_update.unwrap().channel, BootloaderChannel::Uart);
    }

    #[test]
    fn reassess_after_update_still_mismatched_stops_without_second_write() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        // 两个会话都报旧布局：UART 更新后回连仍然不一致。
        let mut backend = FakeBackend::new(vec![stale_loader(), stale_loader()]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("回连后仍不一致必须停下");
        let text = format!("{error:#}");
        assert!(text.contains("不再二次写入"), "{text}");
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1, "只允许写一次");
        assert!(state.bootloader_flashes.is_empty());
    }

    #[test]
    fn s4_uses_the_same_update_path_as_s3() {
        let fixture = Fixture::s4();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![stale_loader(), updated_loader()]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("S4 与 S3 走同一条更新路径");
        assert_eq!(report.bootloader_update.unwrap().channel, BootloaderChannel::Uart);
    }

    /// 两条通道都失败时，错误必须点明设备可能已经无法从 NOR 启动。
    #[test]
    fn both_channels_failing_tells_the_user_to_hold_fel() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![stale_loader().fail_bootloader_maintenance()]);
        backend.log.borrow_mut().fail_fel = true;
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("两条通道都失败必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("设备可能已无法从 NOR 启动"), "{text}");
        assert!(text.contains("按住 FEL 上电"), "{text}");
        assert!(text.contains("UART 维护写与 FEL 均未成功"), "{text}");
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1, "UART 维护写确实尝试过");
        assert!(state.bootloader_flashes.is_empty(), "FEL 写入失败");
        assert!(state.writes.is_empty(), "Bootloader 没更成就不得写其他分区");
    }

    /// UART 维护写成功但回连握手失败：必须降级 FEL 重写一次。
    #[test]
    fn uart_update_then_reconnect_fails_falls_back_to_fel() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        // 第二段脚本完全不应答（回连握手失败），第三段给 FEL 之后的回连。
        let mut backend = FakeBackend::new(vec![stale_loader(), LoaderScript::missing(), updated_loader()]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("回连握手失败后应当降级 FEL");

        let update = report.bootloader_update.expect("报告必须记录更新通道");
        assert_eq!(update.channel, BootloaderChannel::Fel);
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1, "UART 维护写确实成功过一次");
        assert_eq!(state.bootloader_flashes.len(), 1, "回连失败必须用 FEL 重写一次");
    }

    /// 主机侧校验失败：不写任何字节，也不降级 FEL。
    #[test]
    fn host_side_rejection_after_uart_attempt_does_not_fall_back_to_fel() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![stale_loader().reject_bootloader_maintenance()]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("主机侧校验失败必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("主机侧校验失败"), "{text}");
        assert!(text.contains("不降级 FEL"), "{text}");
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1, "维护写尝试过");
        assert!(state.bootloader_flashes.is_empty(), "主机侧拒绝不得降级 FEL");
        assert!(state.writes.is_empty(), "Bootloader 没更成就不得写其他分区");
    }

    /// UART 维护写成功、回连失败、FEL 也失败：措辞必须说「回连失败」而不是「维护写失败」。
    #[test]
    fn both_channels_failing_after_uart_write_success_uses_the_right_wording() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![stale_loader(), LoaderScript::missing()]);
        backend.log.borrow_mut().fail_fel = true;
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("两条通道都没能让设备回来必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("UART 维护写之后回连失败，FEL 也未成功"), "{text}");
        assert!(text.contains("设备可能已无法从 NOR 启动"), "{text}");
        assert!(text.contains("按住 FEL 上电"), "{text}");
    }

    /// FEL 写入成功但回连握手失败：要写「已写入成功」+ NOR 告警，不能说 FEL 也失败。
    #[test]
    fn fel_update_then_reconnect_fails_reports_bootloader_written() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        // 第一段给 UART 维护写，之后两段都应答不上（第二段被队列复用）。
        let mut backend = FakeBackend::new(vec![stale_loader(), LoaderScript::missing()]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("FEL 写完回连失败必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("Bootloader 已写入成功，但设备没有回到串口加载器"), "{text}");
        assert!(text.contains("设备可能已无法从 NOR 启动"), "{text}");
        assert!(text.contains("按住 FEL 上电"), "{text}");
        assert!(!text.contains("FEL 也未成功"), "FEL 已经写成功，不能这么说：{text}");
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1);
        assert_eq!(state.bootloader_flashes.len(), 1, "FEL 确实写过一次");
    }

    /// PARTINFO 读取失败是通信/设备错误：不能当成「分区全丢」去更新 Bootloader。
    #[test]
    fn partinfo_failure_is_not_a_layout_mismatch() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES).fail_partinfo()]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("PARTINFO 读失败必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("PARTINFO 读取失败"), "{text}");
        assert!(!text.contains("布局与固件包不一致"), "读失败不得报成布局不一致：{text}");
        let state = backend.log.borrow();
        assert!(state.bootloader_maintenance.is_empty(), "读失败不得尝试写 Bootloader");
        assert!(state.bootloader_flashes.is_empty(), "读失败不得升级到 FEL");
        assert!(state.writes.is_empty(), "读失败不得写任何分区");
    }

    /// 已授权但没有任何触发：无论如何都不动 Bootloader。
    #[test]
    fn authorized_update_does_not_touch_bootloader_when_layout_matches() {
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
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("布局与能力都一致时 run 应当成功");

        assert!(report.bootloader_update.is_none(), "没有触发就不得记录更新");
        let state = backend.log.borrow();
        assert!(state.bootloader_maintenance.is_empty(), "没有触发时不得尝试 UART 维护写");
        assert!(state.bootloader_flashes.is_empty(), "没有触发时不得访问 FEL");
        assert_eq!(partitions(&state), vec!["app", "script"], "分区写入照常进行");
    }

    /// 用户在 FEL 阶段取消：只说「用户取消」，不得声称设备可能无法从 NOR 启动。
    #[test]
    fn cancel_during_fel_does_not_blame_nor_boot() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![stale_loader().fail_bootloader_maintenance()]);
        // 没有控制器 → 人工等 FEL；探测时置位取消标志，等价于用户此时按了 Ctrl-C。
        backend.log.borrow_mut().probe_default = ProbeOutcome::Missing;
        backend.log.borrow_mut().cancel_on_fel_probe = true;
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(None),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("取消必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("用户取消"), "{text}");
        assert!(!text.contains("设备可能已无法从 NOR 启动"), "取消不是 NOR 故障，不能这么报：{text}");
        assert!(!text.contains("按住 FEL 上电"), "{text}");
        let state = backend.log.borrow();
        assert!(state.bootloader_flashes.is_empty(), "取消时还没有写 NOR");
    }

    /// 板子已经停在 FEL 里：必须提示正在访问 NOR、若失败先松开 FEL 触点。
    #[test]
    fn fel_already_present_warns_about_nor_chip_select() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        // 省略目标串口 → 只走 FEL；`probe_default` 默认就是 Present，等价于板子已停在 FEL 里。
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, log) = progress_log();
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
        .expect("FEL 已在位时可以直接写 Bootloader");

        let messages = messages(&log);
        assert!(
            messages.iter().any(|message| message.contains("松开 FEL")),
            "FEL 已在位也必须提示松开触点（FEL 会短路 NOR 片选）：{messages:?}"
        );
        assert_eq!(backend.log.borrow().bootloader_flashes.len(), 1);
        assert_eq!(report.bootloader_update.unwrap().channel, BootloaderChannel::Fel);
    }

    /// FEL 写入失败：错误里要点明「确认 FEL 触点已松开」，同时保留原有的 NOR 告警。
    #[test]
    fn fel_write_failure_hints_to_release_fel() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        backend.log.borrow_mut().fail_fel = true;
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let options = F101Options {
            port: String::new(),
            ..options(Some("COM15"))
        };
        let error = execute(
            &mut backend,
            F101Request::BootloaderOnly,
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("FEL 写入失败必须报错");

        let text = format!("{error:#}");
        assert!(text.contains("松开 FEL"), "必须提示检查触点：{text}");
        assert!(text.contains("短路 NOR 片选"), "{text}");
        assert!(text.contains("设备可能已无法从 NOR 启动"), "原有的 NOR 告警不能丢：{text}");
    }

    /// FEL 通道的主机侧校验失败：直接报错，不把责任甩给 NOR。
    #[test]
    fn fel_host_side_rejection_does_not_blame_nor_boot() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        backend.log.borrow_mut().reject_fel = true;
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        // 省略目标串口：只能走 FEL，等价于 `flash bootloader` 没给 `--port`。
        let options = F101Options {
            port: String::new(),
            ..authorized_options(Some("COM15"))
        };
        let error = execute(
            &mut backend,
            F101Request::BootloaderOnly,
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("FEL 主机侧校验失败必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("主机侧校验失败"), "{text}");
        assert!(text.contains("未写入任何字节"), "{text}");
        assert!(!text.contains("设备可能已无法从 NOR 启动"), "主机侧问题不能甩给 NOR：{text}");
        assert!(!text.contains("按住 FEL 上电"), "{text}");
        assert!(backend.log.borrow().bootloader_flashes.is_empty(), "主机侧拒绝不得写入 Bootloader");
    }

    /// 根本没有 UART 会话时，不得声称「UART 维护写也失败」。
    #[test]
    fn both_channels_failing_without_uart_session_uses_the_right_wording() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        backend.log.borrow_mut().fail_fel = true;
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let options = F101Options {
            port: String::new(),
            ..authorized_options(Some("COM15"))
        };
        let error = execute(
            &mut backend,
            F101Request::BootloaderOnly,
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("FEL 写入失败必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("没有可用的 UART 会话，FEL 更新未成功"), "{text}");
        assert!(!text.contains("UART 维护写与 FEL 均未成功"), "没有 UART 会话就不能声称维护写失败：{text}");
        assert!(!text.contains("回连失败"), "没有 UART 会话就谈不上回连：{text}");
        assert!(text.contains("设备可能已无法从 NOR 启动"), "{text}");
        assert!(text.contains("按住 FEL 上电"), "{text}");
        assert_eq!(backend.log.borrow().loader_opens, 0, "没有目标串口就不该打开 UART");
    }

    /// 回连握手成功但能力仍缺：报错停下，不得再经 FEL 擦写一次。
    #[test]
    fn reconnect_after_update_with_missing_capabilities_stops_without_second_write() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        // 两个会话都缺分区读写：UART 更新 Bootloader 之后能力不会凭空变出来。
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(CAP_DEVICE_CONTROL), LoaderScript::uart(CAP_DEVICE_CONTROL)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("回连后能力仍缺必须停下");
        let text = format!("{error:#}");
        assert!(text.contains("不再二次写入"), "{text}");
        assert!(text.contains("分区读写"), "错误要保留具体缺什么：{text}");
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1, "只允许写一次");
        assert!(state.bootloader_flashes.is_empty(), "能力仍缺不得触发第二次擦写");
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
            &authorized_options(Some("COM15")),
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
        assert_eq!(partitions(&state), vec!["app", "script"]);
        assert_eq!(state.loader_opens, 3, "FEL 之后重新打开串口握手，app COMMIT 后再重连一次");
        assert_session_order(&state.events, 2, "app");
        assert_session_order(&state.events, 3, "script");
        assert!(!state.events.iter().any(|event| event == "open@4"), "script 之后不得再重连：{:?}", state.events);
        assert!(state.events.iter().any(|event| event == "fel-flash"));
        let fel_flash = state.events.iter().position(|event| event == "fel-flash").expect("FEL 烧录");
        let reconnect = state.events.iter().position(|event| event == "open@2").expect("FEL 之后重连");
        assert!(fel_flash < reconnect, "FEL 完成之后才重新打开串口：{:?}", state.events);

        // 控制器：FEL 设备已在位，不得再执行进入序列；写完由控制器 EN 复位回 UART（触点释放另见
        // uart_failure_enters_fel_mode_when_no_device_present）。
        assert!(!state.events.iter().any(|event| event == "ctl:4:on"), "FEL 已在位时不得再进入 FEL 模式：{:?}", state.events);
        let last_en = state.events.iter().rposition(|event| event == "ctl:3:on").expect("FEL 之后必须 EN 复位回 UART");
        assert!(last_en > fel_flash, "FEL 完成之后才 EN 复位回 UART：{:?}", state.events);
    }

    /// run 的 script 分区可以换成调用方提供的自定义完整镜像，app 仍用包内镜像。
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
        assert_eq!(partitions(&state), vec!["app", "script"], "顺序不变");
        assert_eq!(state.writes[1].bytes, overlay.len());
        assert!(state.writes[1].custom);
        assert!(!state.writes[0].custom, "app 仍用包内镜像");
        assert!(report.writes[1].custom);
        assert_eq!(state.bootloader_flashes.len(), 0, "能力足够时不碰 FEL");
    }

    /// 新 SDK 的 101 包没有 script.bin：run 只写 app，脚本分区保持设备现状。
    #[test]
    fn run_without_package_script_writes_app_only() {
        let fixture = Fixture::modern("f101s4");
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(None),
            &progress,
            cancel,
        )
        .expect("无包内脚本的 run");

        let state = backend.log.borrow();
        assert_eq!(partitions(&state), vec!["app"], "没有脚本来源时不写 script 分区");
        assert_eq!(state.writes[0].bytes, fixture.app.len());
        assert_eq!(report.writes.len(), 1);
        assert!(!report.writes[0].custom);
        assert!(report.boot.expect("run 必须核对启动").ready);
    }

    /// 新 SDK 的 101 包 + `--script`：脚本分区写调用方合成的 LuaDB。
    #[test]
    fn run_with_overlay_on_scriptless_package_writes_script() {
        let fixture = Fixture::modern("f101s4");
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let overlay = vec![0x55u8; 512];
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: Some(&overlay) },
            &fixture.package,
            &mut archive,
            &options(None),
            &progress,
            cancel,
        )
        .expect("无包内脚本的 run + 自定义 LuaDB");

        let state = backend.log.borrow();
        assert_eq!(partitions(&state), vec!["app", "script"]);
        assert!(state.writes[1].custom, "脚本来自 --script 合成镜像");
        assert_eq!(report.writes[1].image_bytes as usize, overlay.len());
    }

    /// `flash script` 既没有包内 script.bin、也没有 `--script` 时，报错必须指出怎么补脚本。
    #[test]
    fn script_without_package_image_asks_for_script_folder() {
        let fixture = Fixture::modern("f101s4");
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Script { overlay: None },
            &fixture.package,
            &mut archive,
            &options(None),
            &progress,
            cancel,
        )
        .expect_err("没有脚本来源应当失败");
        let error = format!("{error:#}");
        assert!(error.contains("--script"), "{error}");
        assert!(error.contains("脚本镜像"), "{error}");
        assert!(backend.log.borrow().writes.is_empty(), "报错前不得写 Flash");
    }

    /// 能力不足（缺分区写）同样触发 Bootloader 更新：先 UART 维护写，回连后能力齐全再写分区。
    #[test]
    fn run_updates_bootloader_when_capabilities_are_missing() {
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
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("缺能力时经 UART 维护写恢复");

        let update = report.bootloader_update.expect("能力不足必须更新 Bootloader");
        assert_eq!(update.channel, BootloaderChannel::Uart);
        assert!(update.reason.contains("分区读写"), "{}", update.reason);
        let before = report.hello_before_fel.expect("更新之前的握手要留下证据");
        assert_eq!(before.capabilities, CAP_DEVICE_CONTROL);
        assert_eq!(report.hello.expect("更新之后重新握手").capabilities, FULL_CAPABILITIES);
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1, "先尝试 UART 维护写");
        assert!(state.bootloader_flashes.is_empty(), "UART 成功时不得碰 FEL");
        assert_eq!(partitions(&state), vec!["app", "script"]);
        assert_eq!(state.loader_opens, 3, "低能力会话 + 维护写后回连 + app COMMIT 后重连");
        // 第一次用旧 Bootloader 的 115200；包内新 Bootloader 声明 6 Mbaud，维护写后的
        // 回连和 app COMMIT 后的重连都必须按新速率打开，不能继续 115200。
        assert_eq!(state.loader_bauds, vec![DEFAULT_BAUD, 6_000_000, 6_000_000]);
    }

    /// 自动探测：包内声明 6 Mbaud，第一个候选不应答时回退 115200，并继续写完 app/script。
    #[test]
    fn auto_probe_falls_back_to_115200() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::missing(), LoaderScript::uart(CAP_PARTITION), LoaderScript::uart(CAP_PARTITION)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &auto_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("回退 115200 后应当完成");

        let state = backend.log.borrow();
        assert_eq!(
            state.loader_bauds,
            vec![6_000_000, DEFAULT_BAUD, DEFAULT_BAUD],
            "先试包内 6 Mbaud，再回退 115200；COMMIT 后沿用已确认的 115200"
        );
        assert_eq!(partitions(&state), vec!["app", "script"]);
        assert_eq!(report.hello.expect("回连后的握手").capabilities, CAP_PARTITION);
        assert!(!report.bootloader_updated, "能力足够时不应更新 Bootloader");
    }

    /// S3/S4 完整 run 一致：只有分区读写也能成功，且完全不碰 FEL。
    #[test]
    fn s3_run_with_only_partition_capability_ignores_res_and_fel() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(CAP_PARTITION)]);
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
        .expect("S3 完整 run 只需分区读写");

        let written: Vec<&str> = report.writes.iter().map(|write| write.partition.as_str()).collect();
        assert_eq!(written, vec!["app", "script"], "res 不参与 run");
        assert!(!report.bootloader_updated, "能力足够时不得经 FEL 更新 Bootloader");
        assert!(report.hello_before_fel.is_none());
        let state = backend.log.borrow();
        assert_eq!(partitions(&state), vec!["app", "script"]);
        assert_eq!(state.loader_opens, 2, "app/script 各一个会话");
        assert_eq!(state.fel_probes, 0, "能力足够时不得访问 FEL");
        assert!(state.bootloader_flashes.is_empty());
    }

    /// 完整 run 与单分区写入都只要分区读写能力。
    #[test]
    fn run_requires_partition_only() {
        assert_eq!(F101Request::Run { script_overlay: None }.required_capabilities(), CAP_PARTITION);
        assert_eq!(F101Request::WritePartition { partition: "app", image: None }.required_capabilities(), CAP_PARTITION);
        assert_eq!(F101Request::Script { overlay: None }.required_capabilities(), CAP_PARTITION);
    }

    // ─── S3/S4 无型号差异：同一份入口策略、更新流程与校验 ───

    /// S4 与 S3 完全一致：握手失败时同样可以经 FEL 恢复 Bootloader。
    #[test]
    fn s4_missing_loader_falls_back_to_fel_like_s3() {
        let fixture = Fixture::s4();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::missing(), LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("S4 握手失败也应当经 FEL 恢复");
        assert_eq!(report.bootloader_update.unwrap().channel, BootloaderChannel::Fel);
        let state = backend.log.borrow();
        assert!(state.bootloader_maintenance.is_empty(), "握手失败时没有 UART 会话可写：{:?}", state.events);
        assert_eq!(state.bootloader_flashes.len(), 1, "只允许经 FEL 写一次 Bootloader");
    }

    /// `flash bootloader` 对 S4 同样可用，且给了目标串口时先走 UART。
    #[test]
    fn s4_bootloader_only_is_supported_and_prefers_uart() {
        let fixture = Fixture::s4();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::BootloaderOnly,
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("S4 的 flash bootloader 应当可用");
        assert_eq!(report.bootloader_update.unwrap().channel, BootloaderChannel::Uart);
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1);
        assert!(state.bootloader_flashes.is_empty(), "UART 成功时不得碰 FEL");
    }

    /// S4 完整 run 只写 app → script，只要求分区读写（不需要 res 维护写）。
    #[test]
    fn s4_run_writes_app_and_script_without_maintenance_capability() {
        let fixture = Fixture::s4();
        assert!(fixture.package.is_s4(), "夹具必须是 S4 包");
        assert_eq!(fixture.package.partitions().len(), 6, "S3/S4 共用同一份六段布局");
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(CAP_PARTITION)]);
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
        .expect("完整 run 只需分区读写能力");

        let written: Vec<&str> = report.writes.iter().map(|write| write.partition.as_str()).collect();
        assert_eq!(written, vec!["app", "script"], "能力足够时只写 app/script，不虚构 res");
        assert!(report.fel.is_none(), "能力足够时不得访问 FEL");
        assert!(!report.bootloader_updated && !report.bootloader_readback_verified, "能力足够时不得虚构 Bootloader 更新");
        let boot = report.boot.expect("run 仍然等待启动标记");
        assert_eq!(boot.source_id, SOURCE_ID);

        let state = backend.log.borrow();
        assert_eq!(partitions(&state), vec!["app", "script"]);
        assert_eq!(state.loader_opens, 2, "app/script 各一个会话");
        assert_eq!(state.fel_probes, 0);
        assert!(state.bootloader_flashes.is_empty());
        assert_eq!(state.bauds, vec![DEFAULT_BAUD; 2]);
    }

    /// 低层 `crate::f101::flash_bootloader` 不再按型号分支：S4 与 S3 走同一条主机侧流程。
    #[test]
    fn s4_low_level_flash_bootloader_matches_s3() {
        let (progress, _log) = progress_log();
        let s4 = Fixture::s4();
        let s3 = Fixture::new();
        // 已置位的取消标志：走到这里说明镜像校验已完成、烧录计划已构建，型号门禁不再拦人。
        let cancelled = || Arc::new(AtomicBool::new(true));
        let s4_error = crate::f101::flash_bootloader(&s4.package, &s4.bootloader, None, &progress, cancelled()).unwrap_err();
        let s3_error = crate::f101::flash_bootloader(&s3.package, &s3.bootloader, None, &progress, cancelled()).unwrap_err();
        let text = format!("{s4_error:#}");
        assert!(text.contains("用户取消"), "S4 必须与 S3 一样进入取消检查：{text}");
        assert!(!text.contains("F101S4"), "不得再按型号拒绝：{text}");
        assert_eq!(text, format!("{s3_error:#}"), "同一份输入下 S3/S4 的低层入口必须完全一致");

        // 坏镜像同样按镜像校验失败报出来，而不是型号拒绝。
        let mut corrupted = s4.bootloader.clone();
        corrupted[0] ^= 0xff;
        let error = crate::f101::flash_bootloader(&s4.package, &corrupted, None, &progress, Arc::new(AtomicBool::new(false))).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("SHA-256"), "S4 的坏镜像必须走同一份校验：{text}");
    }

    /// S4 计划在硬件前读取并校验包内 Bootloader；缺镜像时报统一的 bootloader/app 清单且不碰硬件。
    #[test]
    fn s4_run_requires_bootloader_image_before_hardware() {
        let fixture = Fixture::build(&["app", "script"], Some(SOURCE_ID), "f101s4", true);
        assert!(fixture.package.is_s4());
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(CAP_PARTITION)]);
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
        .expect_err("缺 bootloader 镜像必须在硬件前报错");

        let text = format!("{error:#}");
        assert!(text.contains("bootloader/app"), "S4 的镜像清单不含 res，也不再要求包内脚本：{text}");
        assert!(!text.contains("bootloader/app/script"), "{text}");
        let state = backend.log.borrow();
        assert_eq!(state.controller_opens, 0, "硬件前失败：不得打开控制器");
        assert_eq!(state.loader_opens, 0);
        assert_eq!(state.fel_probes, 0);
        assert!(state.controller_frames.is_empty());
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
            &authorized_options(Some("COM15")),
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
        assert_eq!(partitions(&state), vec!["app"], "script 失败后不得继续写");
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
            &authorized_options(None),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("人工流程可以完成");

        let messages = messages(&log);
        for prompt in [PROMPT_UART_NO_CONTROLLER, PROMPT_FEL_MANUAL_ENTER, PROMPT_FEL_MANUAL_RELEASE, PROMPT_FEL_MANUAL_RESET] {
            assert!(
                messages.iter().any(|message| message == prompt || message.starts_with(prompt)),
                "缺少提示 {prompt}：{messages:?}"
            );
        }
        // 松手提示之后必须说明这几秒在等 NOR 恢复（FEL 会短路 NOR 片选）。
        let release = messages.iter().position(|message| message == PROMPT_FEL_MANUAL_RELEASE).expect("松手提示");
        let waiting = messages
            .iter()
            .position(|message| message.contains("正在等待 NOR 恢复"))
            .expect("松手之后要说明正在等 NOR 恢复");
        assert!(waiting > release, "等待提示必须在松手提示之后：{messages:?}");
        assert_eq!(report.fel.expect("人工进入 FEL").entered_by, "manual");
        assert!(backend.log.borrow().controller_frames.is_empty(), "没有控制器就不得发控制器帧");
        assert_eq!(partitions(&backend.log.borrow()), vec!["app", "script"]);
    }

    /// 省略 `--port` 的人工 FEL：不会再握手，所以不得要求用户复位回 Bootloader UART。
    #[test]
    fn manual_fel_without_port_does_not_ask_to_return_to_uart() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        // 人工：先没设备，按住 FEL 后枚举到（松手前/后各一次复查）。
        backend.log.borrow_mut().probe_default = ProbeOutcome::Missing;
        backend.log.borrow_mut().probes = VecDeque::from([ProbeOutcome::Missing, ProbeOutcome::Present, ProbeOutcome::Present]);
        let (progress, log) = progress_log();
        let cancel = backend.cancel();
        let options = F101Options {
            port: String::new(),
            ..options(None)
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
        .expect("人工 FEL 只刷 Bootloader 应当成功");

        assert!(
            MANUAL_FEL_RELEASE_SETTLE <= Duration::from_millis(10),
            "单元测试不得真等人工松手的 3 秒：{MANUAL_FEL_RELEASE_SETTLE:?}"
        );
        let messages = messages(&log);
        assert!(messages.iter().any(|message| message == PROMPT_FEL_MANUAL_RELEASE), "必须提示松开 FEL 触点：{messages:?}");
        assert!(
            messages.iter().any(|message| message.contains("正在等待 NOR 恢复")),
            "松手后要说明正在等 NOR 恢复：{messages:?}"
        );
        assert!(
            messages.iter().any(|message| message == PROMPT_FEL_NO_TARGET_PORT),
            "没有目标串口时要如实说明不会回连：{messages:?}"
        );
        assert!(
            !messages.iter().any(|message| message.contains("回到 Bootloader UART")),
            "没有目标串口就不能要求复位回 UART：{messages:?}"
        );
        assert!(!messages.iter().any(|message| message == PROMPT_FEL_MANUAL_RESET), "{messages:?}");

        let update = report.bootloader_update.expect("必须记录更新通道");
        assert_eq!(update.channel, BootloaderChannel::Fel);
        assert_eq!(report.fel.expect("FEL 证据").entered_by, "manual");
        assert_eq!(backend.log.borrow().bootloader_flashes.len(), 1);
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
        let mut options = authorized_options(None);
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

    /// 启动日志按固件包声明的 `user.log_br` 监听，不再硬编码 115200。
    #[test]
    fn boot_markers_are_listened_at_the_package_log_baud() {
        let fixture = Fixture::with_log_br(6_000_000);
        assert_eq!(fixture.package.log_baud(), 6_000_000, "夹具包声明 6 Mbps 应用控制台");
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
        .expect("启动证据不能因为速率不对而失败");

        assert_eq!(report.boot.expect("run 必须有启动证据").reset, ResetSource::Device);
        let state = backend.log.borrow();
        assert_eq!(state.console_bauds, vec![6_000_000], "必须用包内声明的控制台速率监听启动日志");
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
        assert_eq!(on_pulses, 3, "每个新会话一次（2）+ 启动复位一次");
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

    /// 配置 RTS 复位后，每个入口都先 pulse RTS 再握手；最后一次 COMMIT 之后的启动复位
    /// 也在同一个 loader 上走 RTS，报告必须写成 RTS 而不是控制器/人工。
    #[test]
    fn rts_reset_precedes_every_hello_and_reports_final_rts() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        // 加载器没有设备 RESET 能力：不配置 RTS 时只能靠控制器或人工。
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(NO_RESET_CAPABILITIES)]);
        backend.log.borrow_mut().rts_mode = true;
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let pulse = Duration::from_millis(100);
        let options = F101Options {
            rts_reset: Some(pulse),
            ..options(None)
        };
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            Arc::clone(&cancel),
        )
        .expect("RTS 复位可以完成 run");

        assert_eq!(report.rts_reset_ms, Some(100), "报告要带实际 RTS 脉宽");
        let json = serde_json::to_value(&report).expect("报告可序列化");
        assert_eq!(json["rts_reset_ms"], serde_json::json!(100), "RTS 报告 JSON 必须带 100 ms: {json}");
        let boot = report.boot.expect("run 必须有启动证据");
        assert_eq!(boot.reset, ResetSource::Rts, "RTS 复位成功就要如实报告");
        assert_eq!(boot.boot_source, SOURCE_ID);
        assert!(boot.ready);

        let state = backend.log.borrow();
        assert_eq!(partitions(&state), vec!["app", "script"], "run 只写 app/script");
        assert_eq!(state.loader_opens, 2, "app/script 各一个会话");
        assert_eq!(state.resets, 0, "没有设备 RESET 能力，不得伪称 RESET");
        assert_eq!(state.rts_pulses, vec![pulse; 3], "两个入口 + 最终启动各 pulse 一次：{:?}", state.events);
        assert!(
            !state.events.iter().any(|event| event.starts_with("manual-reset@")),
            "RTS 模式不得伪造人工复位：{:?}",
            state.events
        );
        for session in 1..=2u64 {
            let open = event_position(&state.events, &format!("open@{session}"));
            let rts = event_position(&state.events, &format!("rts@{session}"));
            let hello = event_position(&state.events, &format!("hello@{session}"));
            assert!(open < rts, "会话 {session}：先打开串口再 pulse RTS：{:?}", state.events);
            assert!(rts < hello, "会话 {session}：RTS 拉低之后才握手：{:?}", state.events);
        }
        let last_rts = state.events.iter().rposition(|event| event == "rts@2").expect("最终启动复位");
        assert!(
            last_rts > event_position(&state.events, "write:script@2"),
            "最后一个分区写完之后才做启动复位：{:?}",
            state.events
        );
        assert!(last_rts < event_position(&state.events, "boot@2"), "启动复位之后才等启动标记：{:?}", state.events);
    }

    /// RTS 复位失败必须当场中止：不握手、不写分区，也不去动 FEL。
    #[test]
    fn rts_reset_failure_aborts_before_hello_and_writes() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(NO_RESET_CAPABILITIES).rts_fails()]);
        backend.log.borrow_mut().rts_mode = true;
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let options = F101Options {
            rts_reset: Some(Duration::from_millis(100)),
            ..options(None)
        };
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("RTS 复位失败必须中止");
        let text = format!("{error:#}");
        assert!(text.contains("RTS"), "错误要点明 RTS 复位失败：{text}");

        let state = backend.log.borrow();
        assert_eq!(state.hello_calls, 0, "RTS 失败后不得继续握手：{:?}", state.events);
        assert!(state.writes.is_empty(), "RTS 失败后不得写任何分区");
        assert!(state.boot_waits.is_empty(), "没有握手就不可能有启动验证");
        assert_eq!(state.fel_probes, 0, "RTS 失败不得触发 FEL");
        assert_eq!(state.loader_opens, 1, "只打开一次串口就停下");
    }

    /// S4 的两个 loader 入口同样先 RTS 复位再握手，仍然只写 app/script、不碰 FEL。
    #[test]
    fn s4_rts_reset_precedes_both_loader_hellos() {
        let fixture = Fixture::s4();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(CAP_PARTITION)]);
        backend.log.borrow_mut().rts_mode = true;
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let pulse = Duration::from_millis(80);
        let options = F101Options {
            rts_reset: Some(pulse),
            ..options(None)
        };
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            Arc::clone(&cancel),
        )
        .expect("S4 可以用 RTS 复位完成 run");
        assert_eq!(report.rts_reset_ms, Some(80), "S4 报告也要带实际 RTS 脉宽");
        assert_eq!(report.boot.expect("S4 run 仍然等待启动标记").reset, ResetSource::Rts);

        let state = backend.log.borrow();
        assert_eq!(partitions(&state), vec!["app", "script"], "S4 只写 app/script");
        assert_eq!(state.loader_opens, 2, "app/script 各一个会话");
        assert_eq!(state.fel_probes, 0, "S4 不得访问 FEL");
        assert!(state.bootloader_flashes.is_empty(), "S4 不得写 SPI NOR");
        assert_eq!(state.rts_pulses, vec![pulse; 3], "两个入口 + 最终启动：{:?}", state.events);
        for session in 1..=2u64 {
            let rts = event_position(&state.events, &format!("rts@{session}"));
            let hello = event_position(&state.events, &format!("hello@{session}"));
            assert!(rts < hello, "会话 {session}：RTS 拉低之后才握手：{:?}", state.events);
        }
    }

    /// RTS 模式下 COMMITTED 只能由 RTS 复位清除：第二会话 RTS 失败必须立刻停下，
    /// 不能写成 script 或靠换会话号蒙混过关。
    #[test]
    fn second_session_rts_failure_stops_before_script() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        // 第一会话正常写 app；第二会话的 RTS→RESET 没接好。
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(NO_RESET_CAPABILITIES), LoaderScript::uart(NO_RESET_CAPABILITIES).rts_fails()]);
        backend.log.borrow_mut().rts_mode = true;
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let options = F101Options {
            rts_reset: Some(Duration::from_millis(100)),
            ..options(None)
        };
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("第二会话 RTS 失败必须中止");
        let text = format!("{error:#}");
        assert!(text.contains("RTS"), "错误要点明 RTS 复位失败：{text}");
        assert!(text.contains("app"), "错误里要点明失败发生在 app 之后：{text}");

        let state = backend.log.borrow();
        assert_eq!(partitions(&state), vec!["app"], "script 零写入");
        assert_eq!(state.hello_calls, 1, "第二会话没有握手：{:?}", state.events);
        assert!(state.events.iter().any(|event| event == "rts@2"), "第二会话确实尝试过 RTS：{:?}", state.events);
        assert!(!state.events.iter().any(|event| event == "hello@2"), "RTS 失败后不得握手：{:?}", state.events);
        assert_eq!(state.fel_probes, 0, "RTS 失败不得走 FEL");
        assert!(state.bootloader_flashes.is_empty());
        assert!(state.boot_waits.is_empty(), "没有走到启动验证");
    }

    /// 经 FEL 修 Bootloader 之后，配置 RTS 时不应再要求人工复位：回连会自动 RTS。
    #[test]
    fn fel_recovery_with_rts_reset_does_not_ask_for_manual_reset() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        // 首个会话缺分区读写且维护写失败 → 走 FEL；之后满能力。
        let mut backend = FakeBackend::new(vec![
            LoaderScript::uart(CAP_DEVICE_CONTROL).fail_bootloader_maintenance(),
            LoaderScript::uart(FULL_CAPABILITIES),
        ]);
        backend.log.borrow_mut().rts_mode = true;
        // FEL 探测默认在线（ProbeOutcome::Present）。
        let (progress, log) = progress_log();
        let cancel = backend.cancel();
        let options = F101Options {
            rts_reset: Some(Duration::from_millis(100)),
            ..authorized_options(None)
        };
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options,
            &progress,
            Arc::clone(&cancel),
        )
        .expect("S3 缺分区读写时经 FEL 恢复，再用 RTS 回连");

        let messages = messages(&log);
        assert!(
            !messages.iter().any(|message| message == PROMPT_FEL_MANUAL_RESET),
            "配置 RTS 时不得要求人工复位：{messages:?}"
        );
        assert!(
            messages.iter().any(|message| message.contains("RTS") && message.contains("FEL")),
            "必须说明 FEL 之后由 RTS 复位回 UART：{messages:?}"
        );
        assert!(
            !messages.iter().any(|message| message == PROMPT_FEL_MANUAL_ENTER),
            "FEL 设备已在位时不必人工进入：{messages:?}"
        );

        let state = backend.log.borrow();
        assert!(report.bootloader_updated, "必须经 FEL 更新 Bootloader");
        assert_eq!(partitions(&state), vec!["app", "script"], "FEL 之后 UART 写 app/script");
        assert_eq!(state.bootloader_flashes.len(), 1, "FEL 只写 Bootloader");
        let rts = event_position(&state.events, "rts@2");
        let hello = event_position(&state.events, "hello@2");
        let flash = event_position(&state.events, "fel-flash");
        assert!(flash < rts, "FEL 完成之后才回连：{:?}", state.events);
        assert!(rts < hello, "FEL 之后的回连必须先 RTS 再握手：{:?}", state.events);
        assert_eq!(report.boot.expect("启动证据").reset, ResetSource::Device, "最终会话有 RESET 能力，仍优先设备 RESET");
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

    /// 自定义镜像只允许 script/littlefs/kv；app 的自定义镜像、101 布局里不存在的 res 都在硬件前拒绝。
    #[test]
    fn custom_image_is_rejected_for_app_and_res_before_hardware() {
        let fixture = Fixture::new();
        for (partition, needle) in [("app", "自定义镜像只允许写"), ("res", "只支持写")] {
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
            .expect_err("app/res 的写入必须被拒绝");
            assert!(format!("{error:#}").contains(needle), "{partition}: {error:#}");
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

    /// 没有目标串口时 `bootloader_only` 只走 FEL，也不写其他分区。
    #[test]
    fn bootloader_only_uses_fel_without_uart() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let options = F101Options {
            port: String::new(),
            ..authorized_options(Some("COM15"))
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

    /// 三个角色镜像齐全的包直接 run：只写 app/script，硬件前不因额外分区报错。
    #[test]
    fn run_accepts_s3_package_without_res_image() {
        let fixture = Fixture::with_images(&["bootloader", "app", "script"]);
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(CAP_PARTITION)]);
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
        .expect("三镜像包可以 run");

        assert_eq!(report.writes.len(), 2, "只写 app/script");
        let state = backend.log.borrow();
        assert_eq!(partitions(&state), vec!["app", "script"]);
        assert_eq!(state.fel_probes, 0);
        assert!(state.bootloader_flashes.is_empty());
    }

    /// 完整 run 仍要求 bootloader/app：缺 app 时任何硬件都不得打开（脚本不再是包内必需项）。
    #[test]
    fn run_requires_run_images_before_touching_hardware() {
        let fixture = Fixture::with_images(&["bootloader", "script"]);
        assert!(fixture.package.image("app").is_none());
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
        .expect_err("缺 app 镜像必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("bootloader/app"), "统一镜像清单要写全：{text}");
        assert!(text.contains("app"), "{text}");
        let state = backend.log.borrow();
        assert_eq!(state.controller_opens, 0, "硬件前失败：不得打开控制器");
        assert_eq!(state.loader_opens, 0);
        assert!(state.controller_frames.is_empty());
        assert_eq!(state.fel_probes, 0);
    }

    /// run 无法核对启动标记时必须拒绝，而不是刷完再猜。
    #[test]
    fn run_requires_source_id_before_hardware() {
        let fixture = Fixture::build(&["bootloader", "app", "script", "res"], None, "f101s3", true);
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
            cancel,
        )
        .expect_err("缺少 source_id 必须报错");
        assert!(format!("{error:#}").contains("source_id"), "{error:#}");
        let state = backend.log.borrow();
        assert_eq!(state.controller_opens, 0, "硬件前失败：不得打开控制器");
        assert_eq!(state.loader_opens, 0, "硬件前失败");
    }

    /// 清理失败必须显式报告，不能悄悄成功。
    #[test]
    fn cleanup_failure_is_reported() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        // 两个分区都写完之后控制器静默：只有最终的通道释放会失败。
        backend.log.borrow_mut().silent_after_writes = Some(2);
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
        assert_eq!(partitions(&backend.log.borrow()), vec!["app", "script"], "写入本身已完成");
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
        let mut options = authorized_options(Some("COM15"));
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
        let mut options = authorized_options(None);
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
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("可重试的探测失败之后必须能继续");

        assert!(report.bootloader_updated, "可重试失败不能把流程判死");
        assert_eq!(report.fel.expect("进入过 FEL").entered_by, "controller");
        let state = backend.log.borrow();
        assert_eq!(state.fel_probes, 3, "可重试失败 → 检到设备 → 复查：{:?}", state.events);
        assert_eq!(partitions(&state), vec!["app", "script"]);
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
            &authorized_options(None),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("可重试的探测失败之后必须能继续");

        assert!(report.bootloader_updated);
        assert_eq!(report.fel.expect("进入过 FEL").entered_by, "manual");
        let state = backend.log.borrow();
        assert_eq!(state.fel_probes, 3, "可重试失败 → 检测到设备 → 复查：{:?}", state.events);
        assert_eq!(partitions(&state), vec!["app", "script"]);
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
        let mut options = authorized_options(Some("COM15"));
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
        let mut options = authorized_options(None);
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

        let mut loader = backend.open_loader("COM36", DEFAULT_BAUD, &UartTiming::default()).expect("打开会话");
        loader.hello().expect("握手");
        loader.write_partition(&fixture.package, "app", &fixture.app, &progress, &cancel).expect("写 app");
        drop(loader);

        let mut reopened = backend.open_loader("COM36", DEFAULT_BAUD, &UartTiming::default()).expect("重新打开会话");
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

    /// RTS 复位：非零脉宽且没有控制器才合法；与控制器互斥，脉宽为 0 必须明确报错。
    #[test]
    fn options_validation_gates_rts_reset() {
        let pulse = Duration::from_millis(100);
        let base = F101Options {
            rts_reset: Some(pulse),
            ..options(None)
        };
        let config = base.validate().expect("非零脉宽、没有控制器：合法");
        assert_eq!(config.rts_reset, Some(pulse));
        assert_eq!(options(None).validate().expect("未启用 RTS 时行为不变").rts_reset, None);

        let with_controller = F101Options {
            control_port: Some("COM15".to_string()),
            ..base
        };
        let text = format!("{:#}", with_controller.validate().unwrap_err());
        assert!(text.contains("RTS"), "{text}");
        assert!(text.contains("控制器"), "{text}");

        let zero = F101Options {
            rts_reset: Some(Duration::ZERO),
            ..options(None)
        };
        let text = format!("{:#}", zero.validate().unwrap_err());
        assert!(text.contains("脉宽必须大于 0ms"), "{text}");
    }
}
