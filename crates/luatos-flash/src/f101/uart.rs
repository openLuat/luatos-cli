//! F101S3/S4 串口加载器协议（DBG_UART，8N1、无流控；旧 Bootloader 115200 握手，
//! 新 SDK Bootloader 6000000，传输档位 1/2/6 Mbps）。
//!
//! 线路帧为 `00 | COBS(version/command/length/session/sequence/payload/CRC32) | 00`：
//! 帧格式版本固定 `1`，多字节整数小端，CRC-32/IEEE 覆盖帧头与载荷（不含 CRC 字段），
//! 应答命令号为请求命令号按位或 `0x80`，应答载荷首字节为状态码。
//!
//! 协议参考 `docs/luatos串口烧录规定/F101串口烧录协议.md` 与参考主机
//! `scripts/auto_flash/flash_uart.py`：本模块只负责分区读写、擦除、复位与启动标记，
//! 不实现 RAMRUN/RAMLOAD/RAMREAD/RAMEXEC/NORREAD，也不发 `F101CTL HASHFW`。
//!
//! 串口本身通过 [`UartLink`] 抽象（读、写、切速、flush），生产路径是 [`SerialLink`]，
//! 测试用内存 fake，避免协议层散落 serialport API。

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, ensure, Context, Result};
use luatos_soc::F101Package;
use sha2::{Digest, Sha256};

use crate::{FlashProgress, ProgressCallback};

// ─── 协议常量 ────────────────────────────────────────────────────────────────

/// 默认（握手与低速）波特率。
pub const DEFAULT_BAUD: u32 = 115200;
/// 1 Mbps 档。
pub const LOW_BAUD: u32 = 1_000_000;
/// 2 Mbps 档。
pub const MID_BAUD: u32 = 2_000_000;
/// 6 Mbps 档。
pub const FAST_BAUD: u32 = 6_000_000;
/// 协议接受的传输档位（115200 只能作为握手/回退速率，不能由 `BAUD` 指定）。
pub const SUPPORTED_BAUDS: [u32; 4] = [DEFAULT_BAUD, LOW_BAUD, MID_BAUD, FAST_BAUD];

/// 帧格式版本（与协议版本无关）。
pub const FRAME_VERSION: u8 = 1;
/// 解码后帧头长度（version/command/length/session/sequence）。
pub const FRAME_HEADER_LEN: usize = 12;
/// 单帧载荷上限（协议规定 4100）。
pub const MAX_PAYLOAD: usize = 4100;
/// 115200 档的 `DATA` 载荷上限。
pub const SLOW_FRAME: usize = 1024;
/// 高速档的 `DATA` 载荷上限。
pub const FAST_FRAME: usize = 4096;
/// 本工具支持的最高协议版本。
pub const MAX_PROTOCOL_VERSION: u32 = 2;

/// 命令号：握手。
pub const CMD_HELLO: u8 = 0x01;
/// 命令号：开始一次镜像传输。
pub const CMD_BEGIN: u8 = 0x02;
/// 命令号：传输一块数据。
pub const CMD_DATA: u8 = 0x03;
/// 命令号：提交并擦写读回。
pub const CMD_COMMIT: u8 = 0x04;
/// 命令号：会话内状态查询（不推进序号）。
pub const CMD_STATUS: u8 = 0x05;
/// 命令号：放弃当前接收。
pub const CMD_ABORT: u8 = 0x06;
/// 命令号：切换波特率。
pub const CMD_BAUD: u8 = 0x07;
/// 命令号：查询分区表。
pub const CMD_PARTINFO: u8 = 0x08;
/// 命令号：独立擦除分区。
pub const CMD_ERASE: u8 = 0x09;
/// 命令号：从 PSRAM 执行（本次未实现）。
pub const CMD_RAMRUN: u8 = 0x0A;
/// 命令号：读取 NOR（本次未实现）。
pub const CMD_NORREAD: u8 = 0x0B;
/// 命令号：读取 RAM（本次未实现）。
pub const CMD_RAMREAD: u8 = 0x0C;
/// 命令号：写入 RAM（本次未实现）。
pub const CMD_RAMLOAD: u8 = 0x0D;
/// 命令号：执行 RAM（本次未实现）。
pub const CMD_RAMEXEC: u8 = 0x0E;
/// 命令号：设备信息（本次未实现）。
pub const CMD_INFO: u8 = 0x0F;
/// 命令号：软件复位。
pub const CMD_RESET: u8 = 0x10;
/// 命令号：维护写授权。
pub const CMD_MAINTAIN: u8 = 0x11;

/// 能力位：明文传输。
pub const CAP_RAW: u32 = 1 << 0;
/// 能力位：deflate（zlib）压缩传输。
pub const CAP_DEFLATE: u32 = 1 << 1;
/// 能力位：分区命令（PARTINFO/ERASE/带分区 ID 的 BEGIN）。
pub const CAP_PARTITION: u32 = 1 << 2;
/// 能力位：RAMRUN。
pub const CAP_RAMRUN: u32 = 1 << 3;
/// 能力位：NORREAD。
pub const CAP_NOR_READ: u32 = 1 << 4;
/// 能力位：RAM 调试命令。
pub const CAP_RAM_DEBUG: u32 = 1 << 5;
/// 能力位：INFO/RESET。
pub const CAP_DEVICE_CONTROL: u32 = 1 << 6;
/// 能力位：维护写（bootloader/res）。
pub const CAP_MAINTENANCE: u32 = 1 << 7;
/// 能力字里 `DATA` 载荷上限的移位。
pub const CAP_DATA_LIMIT_SHIFT: u32 = 16;

/// 分区 ID：app。
pub const PARTITION_APP: u32 = 0;
/// 分区 ID：script。
pub const PARTITION_SCRIPT: u32 = 1;
/// 分区 ID：kv。
pub const PARTITION_KV: u32 = 2;
/// 分区 ID：littlefs。
pub const PARTITION_LITTLEFS: u32 = 3;
/// 分区 ID：bootloader（普通写拒绝，只能走 `write_bootloader_maintenance` 的维护写）。
pub const PARTITION_BOOTLOADER: u32 = 4;
/// 分区 ID：upgrade（只读，本工具不通过 UART 写入）。
pub const PARTITION_UPGRADE: u32 = 5;
/// 分区 ID：res（协议层的单次维护写；现行六段 101 布局没有对应分区条目，只有旧包才有，CLI 不写）。
pub const PARTITION_RES: u32 = 6;

/// PARTINFO flags bit0：允许普通 BEGIN/COMMIT 写入。
pub const PARTITION_FLAG_WRITE: u32 = 1;
/// PARTINFO flags bit1：允许独立 ERASE。
pub const PARTITION_FLAG_ERASE: u32 = 1 << 1;
/// PARTINFO flags bit2：app 的 FARD/UFW1/UOK1 语义。
pub const PARTITION_FLAG_APP_IMAGE: u32 = 1 << 2;
/// PARTINFO flags bit3：允许 NORREAD。
pub const PARTITION_FLAG_READ: u32 = 1 << 3;
/// PARTINFO flags bit4：允许维护写。
pub const PARTITION_FLAG_MAINTENANCE: u32 = 1 << 4;
/// PARTINFO flags bit5：bootloader 的 eGON 校验语义。
pub const PARTITION_FLAG_BOOT_IMAGE: u32 = 1 << 5;

/// STATUS 阶段：空闲。
pub const PHASE_IDLE: u32 = 0;
/// STATUS 阶段：接收中。
pub const PHASE_RECEIVING: u32 = 1;
/// STATUS 阶段：擦写中。
pub const PHASE_WRITING: u32 = 2;
/// STATUS 阶段：已提交。
pub const PHASE_COMMITTED: u32 = 3;
/// STATUS 阶段：失败。
pub const PHASE_FAILED: u32 = 4;

/// 启动日志里的构建标记（旧 S3 固件）。
pub const BOOT_MARKER: &[u8] = b"F101_BOOT";
/// 应用就绪标记（旧 S3 固件）。
pub const READY_MARKER: &[u8] = b"F101_UART_READY";
/// 启动日志里的构建标记（当前 SDK 应用）。
pub const CSDK_BOOT_MARKER: &[u8] = b"F101_CSDK_BOOT";
/// 应用就绪标记（当前 SDK 应用）。
pub const CSDK_READY_MARKER: &[u8] = b"F101_CSDK_READY";
/// LuatOS 主流程版本行（`I/main LuatOS@F101S4 base 26.04 bsp V1001 64bit`）。
///
/// 标准 `luat_main()` 启动时先打印这一行，再挂载文件系统、运行 `/main.lua`。用户烧了自定义
/// 脚本（不含 `F101_CSDK_READY`）时，这一行是「新固件确实跑起来了」的唯一通用证据。
pub const MAIN_BANNER: &[u8] = b"LuatOS@";

/// 就绪证据的文本说明（错误信息与报告共用同一份措辞）。
pub const READY_EVIDENCE: &str = "F101_CSDK_READY/F101_UART_READY 或 LuatOS@ 版本行";

/// 两代启动标记：当前 SDK 的 `F101_CSDK_BOOT` 与旧 S3 固件的 `F101_BOOT`。
///
/// 两者互不为前缀，`find_last` 取其中最靠后的一条，因此日志里混有两代标记时以最新行为准。
const BOOT_MARKERS: [&[u8]; 2] = [CSDK_BOOT_MARKER, BOOT_MARKER];
/// 两代就绪标记：当前 SDK 的 `F101_CSDK_READY` 与旧 S3 固件的 `F101_UART_READY`。
const READY_MARKERS: [&[u8]; 2] = [CSDK_READY_MARKER, READY_MARKER];

/// 普通命令（含 DATA）的同序号同内容重发上限（含首次发送）。
const NORMAL_ATTEMPTS: usize = 5;
/// COMMIT/ERASE/RESET 不自动重发。
const ONCE_ONLY: usize = 1;
/// 未分帧的待解数据上限，超过即视为噪声丢弃。
const MAX_PENDING: usize = 16384;
/// 控制台文本保留上限（滚动保留最近的字节）。
const CONSOLE_LIMIT: usize = 64 * 1024;
/// 启动标记扫描的回看窗口，覆盖标记本身与 `source=` 整行。
const MARKER_OVERLAP: usize = 512;
/// 单次串口读取的缓冲区。
const READ_CHUNK: usize = 4096;

// ─── 状态码 ──────────────────────────────────────────────────────────────────

/// 应答载荷首字节的状态码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoaderStatus {
    /// 0 OK：命令成功。
    Ok,
    /// 1 BAD_FRAME：帧已通过外层校验，但载荷或当前状态不符合要求。
    BadFrame,
    /// 2 BAD_SEQUENCE：命令序号或数据块偏移不匹配。
    BadSequence,
    /// 3 BAD_IMAGE：镜像长度、头记录或 CRC 不符。
    BadImage,
    /// 4 BUSY：COMMIT/ERASE 正在擦写和读回。
    Busy,
    /// 5 FLASH_ERROR：Flash 几何、读写、擦除或等待失败。
    FlashError,
    /// 6 VERIFY_FAILED：Flash 读回与待写入数据不一致。
    VerifyFailed,
    /// 7 UNSUPPORTED：codec、分区 ID 或参数不受支持。
    Unsupported,
    /// 协议未定义的其它状态码。
    Unknown(u8),
}

impl LoaderStatus {
    /// 由原始状态码解析。
    pub fn from_code(code: u8) -> Self {
        match code {
            0 => Self::Ok,
            1 => Self::BadFrame,
            2 => Self::BadSequence,
            3 => Self::BadImage,
            4 => Self::Busy,
            5 => Self::FlashError,
            6 => Self::VerifyFailed,
            7 => Self::Unsupported,
            other => Self::Unknown(other),
        }
    }

    /// 原始状态码。
    pub fn code(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::BadFrame => 1,
            Self::BadSequence => 2,
            Self::BadImage => 3,
            Self::Busy => 4,
            Self::FlashError => 5,
            Self::VerifyFailed => 6,
            Self::Unsupported => 7,
            Self::Unknown(code) => code,
        }
    }

    /// 协议名称。
    pub fn name(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::BadFrame => "BAD_FRAME",
            Self::BadSequence => "BAD_SEQUENCE",
            Self::BadImage => "BAD_IMAGE",
            Self::Busy => "BUSY",
            Self::FlashError => "FLASH_ERROR",
            Self::VerifyFailed => "VERIFY_FAILED",
            Self::Unsupported => "UNSUPPORTED",
            Self::Unknown(_) => "UNKNOWN",
        }
    }

    /// 中文含义，用于错误信息。
    fn description(self) -> &'static str {
        match self {
            Self::Ok => "命令成功",
            Self::BadFrame => "命令载荷或当前状态不符合要求",
            Self::BadSequence => "命令序号或数据块偏移不匹配",
            Self::BadImage => "镜像长度、头记录或 CRC 不符",
            Self::Busy => "设备仍在擦写",
            Self::FlashError => "Flash 几何、读写或擦除失败",
            Self::VerifyFailed => "Flash 读回与待写入数据不一致",
            Self::Unsupported => "codec、分区 ID 或参数不受支持",
            Self::Unknown(_) => "协议未定义的状态码",
        }
    }
}

/// 命令号到名称（只用于错误信息）。
fn command_name(command: u8) -> &'static str {
    match command {
        CMD_HELLO => "HELLO",
        CMD_BEGIN => "BEGIN",
        CMD_DATA => "DATA",
        CMD_COMMIT => "COMMIT",
        CMD_STATUS => "STATUS",
        CMD_ABORT => "ABORT",
        CMD_BAUD => "BAUD",
        CMD_PARTINFO => "PARTINFO",
        CMD_ERASE => "ERASE",
        CMD_RAMRUN => "RAMRUN",
        CMD_NORREAD => "NORREAD",
        CMD_RAMREAD => "RAMREAD",
        CMD_RAMLOAD => "RAMLOAD",
        CMD_RAMEXEC => "RAMEXEC",
        CMD_INFO => "INFO",
        CMD_RESET => "RESET",
        CMD_MAINTAIN => "MAINTAIN",
        _ => "UNKNOWN",
    }
}

fn status_error(command: u8, status: LoaderStatus) -> anyhow::Error {
    anyhow::anyhow!(
        "F101 加载器拒绝命令 {}（0x{command:02X}）：{}({})，{}",
        command_name(command),
        status.name(),
        status.code(),
        status.description()
    )
}

// ─── COBS 与帧编解码 ─────────────────────────────────────────────────────────

/// COBS 编码（Consistent Overhead Byte Stuffing），不附加前后 `00` 分隔符。
pub fn cobs_encode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 254 + 2);
    out.push(0);
    let mut code_index = 0usize;
    let mut code = 1u8;
    for &byte in data {
        if byte == 0 {
            out[code_index] = code;
            code_index = out.len();
            out.push(0);
            code = 1;
            continue;
        }
        out.push(byte);
        code += 1;
        if code == 255 {
            out[code_index] = code;
            code_index = out.len();
            out.push(0);
            code = 1;
        }
    }
    out[code_index] = code;
    out
}

/// COBS 解码；码字为 0 或长度不足时视为坏帧。
pub fn cobs_decode(wire: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(wire.len());
    let mut index = 0usize;
    while index < wire.len() {
        let code = wire[index] as usize;
        ensure!(code != 0, "COBS 帧出现 0 码字");
        let end = index + code;
        ensure!(end <= wire.len(), "COBS 帧长度不足：码字 {code} 越界");
        out.extend_from_slice(&wire[index + 1..end]);
        index = end;
        if code != 255 && index < wire.len() {
            out.push(0);
        }
    }
    Ok(out)
}

/// 一帧解析结果（请求或应答）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// 命令号；应答为请求命令号按位或 `0x80`。
    pub command: u8,
    /// 会话号。
    pub session: u32,
    /// 命令序号。
    pub sequence: u32,
    /// 载荷（应答首字节是状态码）。
    pub payload: Vec<u8>,
}

/// 编码一帧完整线路字节：`00 | COBS(头+载荷+CRC32) | 00`。
pub fn encode_frame(command: u8, session: u32, sequence: u32, payload: &[u8]) -> Result<Vec<u8>> {
    ensure!(payload.len() <= MAX_PAYLOAD, "F101 帧载荷 {} 字节超过协议上限 {MAX_PAYLOAD}", payload.len());
    let mut body = Vec::with_capacity(FRAME_HEADER_LEN + payload.len() + 4);
    body.push(FRAME_VERSION);
    body.push(command);
    body.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    body.extend_from_slice(&session.to_le_bytes());
    body.extend_from_slice(&sequence.to_le_bytes());
    body.extend_from_slice(payload);
    let crc = crc32fast::hash(&body);
    body.extend_from_slice(&crc.to_le_bytes());
    let mut wire = Vec::with_capacity(body.len() + 4);
    wire.push(0);
    wire.extend_from_slice(&cobs_encode(&body));
    wire.push(0);
    Ok(wire)
}

/// 解码一帧；接受带前后 `00` 分隔符或已被分隔符切开的 COBS 数据。
/// COBS、版本、长度或 CRC 校验失败都会报错（调用方按噪声丢弃）。
pub fn decode_frame(wire: &[u8]) -> Result<Frame> {
    let mut block = wire;
    while let Some((&first, rest)) = block.split_first() {
        if first != 0 {
            break;
        }
        block = rest;
    }
    while let Some((&last, rest)) = block.split_last() {
        if last != 0 {
            break;
        }
        block = rest;
    }
    ensure!(!block.is_empty(), "F101 空帧");
    let data = cobs_decode(block)?;
    ensure!(data.len() >= FRAME_HEADER_LEN + 4, "F101 帧长度 {} 小于最小帧", data.len());
    ensure!(data[0] == FRAME_VERSION, "F101 帧格式版本 {} 不是 {FRAME_VERSION}", data[0]);
    let length = usize::from(u16::from_le_bytes([data[2], data[3]]));
    ensure!(length <= MAX_PAYLOAD, "F101 帧载荷长度 {length} 超过协议上限 {MAX_PAYLOAD}");
    ensure!(data.len() == FRAME_HEADER_LEN + length + 4, "F101 帧长度字段 {length} 与实收 {} 字节不一致", data.len());
    let expected = u32::from_le_bytes([data[data.len() - 4], data[data.len() - 3], data[data.len() - 2], data[data.len() - 1]]);
    let actual = crc32fast::hash(&data[..data.len() - 4]);
    ensure!(expected == actual, "F101 帧 CRC32 校验失败：帧内 0x{expected:08X}，实算 0x{actual:08X}");
    Ok(Frame {
        command: data[1],
        session: u32::from_le_bytes([data[4], data[5], data[6], data[7]]),
        sequence: u32::from_le_bytes([data[8], data[9], data[10], data[11]]),
        payload: data[FRAME_HEADER_LEN..data.len() - 4].to_vec(),
    })
}

fn read_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([data[offset], data[offset + 1], data[offset + 2], data[offset + 3]])
}

// ─── 传输层 ──────────────────────────────────────────────────────────────────

/// 串口最小能力集合：写、读、切速、flush，以及可选的 RTS 复位脉冲。
///
/// `read` 不应长时间阻塞：没有数据时返回 `Ok(0)`，由调用方按轮询间隔重试。
pub trait UartLink {
    /// 写出全部字节。
    fn write_all(&mut self, data: &[u8]) -> Result<()>;
    /// 读取最多 `buf.len()` 字节；没有数据时返回 `Ok(0)`。
    fn read(&mut self, buf: &mut [u8]) -> Result<usize>;
    /// 修改波特率。
    fn set_baud(&mut self, baud: u32) -> Result<()>;
    /// 把待发数据推给硬件。
    fn flush(&mut self) -> Result<()>;
    /// 在同一条串口上做 RTS→RESET 复位：RTS 拉高 `pulse` 后拉低。
    ///
    /// 默认实现直接报错：不操作用户手工接线 RTS 的链路（以及测试里的内存 fake）
    /// 不必被迫实现一个它做不到的能力。
    fn rts_reset(&mut self, _pulse: Duration) -> Result<()> {
        bail!("当前 F101 UART 链路不支持 RTS 复位")
    }
}

/// 生产用串口适配：8N1、无流控；DTR 恒为低，RTS 默认低、只在配置 RTS 复位时脉冲。
pub struct SerialLink {
    port: Box<dyn serialport::SerialPort>,
}

impl SerialLink {
    /// 打开串口并设置协议要求的 8N1、无流控、DTR/RTS=false（RTS 只用于可选的复位脉冲）。
    pub fn open(port_name: &str, baud: u32) -> Result<Self> {
        let mut port = serialport::new(port_name, baud)
            .data_bits(serialport::DataBits::Eight)
            .parity(serialport::Parity::None)
            .stop_bits(serialport::StopBits::One)
            .flow_control(serialport::FlowControl::None)
            .timeout(Duration::from_millis(20))
            .open()
            .with_context(|| format!("打开 F101 串口 {port_name} 失败"))?;
        // DTR/RTS 拉低：部分 USB 串口适配器的电平会干扰目标板复位电路。
        // DTR 全程保持低且不参与复位；RTS 只在需要 RTS 复位时由 [`UartLoader::rts_reset`] 脉冲。
        port.write_data_terminal_ready(false).with_context(|| format!("设置 {port_name} DTR 失败"))?;
        port.write_request_to_send(false).with_context(|| format!("设置 {port_name} RTS 失败"))?;
        Ok(Self { port })
    }
}

impl UartLink for SerialLink {
    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        self.port.write_all(data).context("写 F101 串口失败")
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        match std::io::Read::read(&mut self.port, buf) {
            Ok(count) => Ok(count),
            // serialport 以 TimedOut 表示本轮没有数据。
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => Ok(0),
            Err(error) => Err(error).context("读 F101 串口失败"),
        }
    }

    fn set_baud(&mut self, baud: u32) -> Result<()> {
        self.port.set_baud_rate(baud).with_context(|| format!("切换 F101 串口到 {baud} 失败"))
    }

    fn flush(&mut self) -> Result<()> {
        self.port.flush().context("flush F101 串口失败")
    }

    /// 同一个串口上：RTS 拉高触发 RESET → 保持 `pulse` → 拉低释放。不重开串口。
    ///
    /// 拉低失败最危险：目标可能仍被按在复位里，所以错误里必须直接说明现场状态，
    /// 由调用方中止流程（不得继续 `HELLO`）。
    fn rts_reset(&mut self, pulse: Duration) -> Result<()> {
        self.port.write_request_to_send(true).context("拉高 F101 目标串口 RTS 触发 RESET 失败")?;
        std::thread::sleep(pulse);
        self.port
            .write_request_to_send(false)
            .context("拉低 F101 目标串口 RTS 释放 RESET 失败：目标可能仍处于 RESET，请检查串口接线或重新上电")
    }
}

// ─── 超时与轮询节奏 ──────────────────────────────────────────────────────────

/// 主机侧超时与轮询节奏，默认值取自参考主机（`flash_uart.py`）。
#[derive(Debug, Clone)]
pub struct UartTiming {
    /// 普通命令应答超时（参考主机 0.5 秒）。
    pub response: Duration,
    /// 握手窗口（参考主机 15 秒）。
    pub hello_window: Duration,
    /// 握手重发间隔（参考主机 50 毫秒）。
    pub hello_interval: Duration,
    /// COMMIT/ERASE 每次应答的等待时间，收到 BUSY 后重新计时（参考主机 25 秒）。
    pub commit: Duration,
    /// 串口无数据时的轮询间隔。
    pub poll: Duration,
}

impl Default for UartTiming {
    fn default() -> Self {
        Self {
            response: Duration::from_millis(500),
            hello_window: Duration::from_secs(15),
            hello_interval: Duration::from_millis(50),
            commit: Duration::from_secs(25),
            poll: Duration::from_millis(2),
        }
    }
}

// ─── 握手结果 ────────────────────────────────────────────────────────────────

/// HELLO 应答：协议版本、应用上限、已安装大小和能力字。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelloInfo {
    /// 协议版本（1 或 2）。
    pub protocol_version: u32,
    /// 应用分区允许的最大字节数（含 4 KiB 应用头）。
    pub app_limit: u32,
    /// 已安装镜像的字节数。
    pub installed_size: u32,
    /// 能力字；版本 1 加载器没有这个字段，按 0 处理。
    pub capabilities: u32,
}

impl HelloInfo {
    /// 能力位是否全部置位（掩码语义）。
    pub fn supports(&self, capability: u32) -> bool {
        self.capabilities & capability == capability
    }

    /// 能力门槛：缺少时给出明确错误，不把可选增强误判为「版本过低」。
    pub fn require_capability(&self, capability: u32, feature: &str) -> Result<()> {
        ensure!(
            self.supports(capability),
            "F101 加载器不支持{feature}（需要能力位 0x{capability:08X}，设备能力字 0x{:08X}）",
            self.capabilities
        );
        Ok(())
    }

    /// 设备接受的最大 `DATA` 载荷：能力字高 16 位，未声明时按 1024 兜底，且不超过 4096。
    pub fn data_limit(&self) -> usize {
        let declared = (self.capabilities >> CAP_DATA_LIMIT_SHIFT) as usize;
        if declared == 0 {
            SLOW_FRAME
        } else {
            declared.min(FAST_FRAME)
        }
    }
}

/// PARTINFO 的一项：数组下标即分区 ID。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartitionInfo {
    /// 分区 ID。
    pub id: u32,
    /// 分区在 NOR 里的偏移。
    pub offset: u32,
    /// 分区容量。
    pub size: u32,
    /// 权限标志，见 `PARTITION_FLAG_*`。
    pub flags: u32,
}

impl PartitionInfo {
    /// 权限位是否置位。
    pub fn allows(&self, flag: u32) -> bool {
        self.flags & flag == flag
    }
}

/// STATUS 查询结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoaderState {
    /// 阶段，见 `PHASE_*`。
    pub phase: u32,
    /// 当前累计接收字节数。
    pub received: u32,
    /// 上一条命令的状态码。
    pub last_status: u32,
    /// 已安装镜像大小。
    pub installed_size: u32,
    /// 已安装应用头记录的载荷 CRC32。
    pub installed_payload_crc32: u32,
}

/// 镜像传输编码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// 明文。
    Raw,
    /// 标准 zlib（RFC 1950）deflate 流。
    Deflate,
}

impl Codec {
    /// `BEGIN` 里的 codec 字段。
    pub fn code(self) -> u32 {
        match self {
            Self::Raw => 0,
            Self::Deflate => 1,
        }
    }

    /// 便于进度/日志的名称。
    pub fn name(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Deflate => "deflate",
        }
    }
}

/// 分区写入结果（全部字段来自设备应答与本机发送统计）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteReport {
    /// 分区名。
    pub partition: String,
    /// 分区 ID。
    pub partition_id: u32,
    /// 镜像字节数（解压后，也是 `BEGIN` 声明的长度）。
    pub image_size: u32,
    /// 镜像 CRC32。
    pub image_crc32: u32,
    /// 实际传输编码。
    pub codec: Codec,
    /// 实际传输字节数。
    pub packed_size: u32,
    /// 每帧 `DATA` 载荷字节数。
    pub frame_bytes: usize,
    /// 设备 COMMIT 成功后才为 true：整区擦除、页编程并读回核对。
    pub nor_readback_verified: bool,
}

/// 分区擦除结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EraseReport {
    /// 分区名。
    pub partition: String,
    /// 分区 ID。
    pub partition_id: u32,
    /// 设备报告的擦除字节数，必须等于分区容量。
    pub erased_bytes: u32,
    /// 设备擦除后读回首扇区确认全 `0xFF`。
    pub first_sector_readback_verified: bool,
}

/// 启动标记：`F101_BOOT`/`F101_CSDK_BOOT source=<build>` 与 `F101_UART_READY`/`F101_CSDK_READY`。
///
/// 两代标记都接受，报告不区分来源型号：`boot_source` 始终是设备实际输出的 `source=` 值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootMarkers {
    /// 启动行（`F101_BOOT` 或 `F101_CSDK_BOOT`）里 `source=` 的值，已与期望构建比对。
    pub boot_source: String,
    /// 已捕获就绪标记（`F101_UART_READY` 或 `F101_CSDK_READY`）。
    pub ready: bool,
}

// ─── 加载器 ──────────────────────────────────────────────────────────────────

/// 主机侧前置校验失败：包或镜像本身有问题，调用方不得降级到 FEL 重试。
#[derive(Debug)]
pub struct HostRejected(pub String);

impl std::fmt::Display for HostRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "主机侧校验失败：{}", self.0)
    }
}

impl std::error::Error for HostRejected {}

fn host_reject(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(HostRejected(message.into()))
}

/// F101 串口加载器会话。
pub struct UartLoader<L: UartLink = SerialLink> {
    link: L,
    session: u32,
    sequence: u32,
    /// 当前主机侧波特率（握手后可能切到传输档位或应用控制台速率）。
    baud: u32,
    /// 加载器复位后回到的握手波特率：旧 Bootloader 115200，新 Bootloader 6000000。
    base_baud: u32,
    timing: UartTiming,
    hello: Option<HelloInfo>,
    /// 已收到但未切分的字节。
    pending: Vec<u8>,
    /// 同一条 UART 上的全部文本/二进制输出，用于启动标记。
    console: Vec<u8>,
}

impl UartLoader<SerialLink> {
    /// 以 115200（旧 Bootloader）打开串口。
    pub fn open(port_name: &str) -> Result<Self> {
        Self::open_with_baud(port_name, DEFAULT_BAUD)
    }

    /// 以指定握手速率打开串口（8N1、无流控、DTR/RTS=false；RTS 只在 RTS 复位时脉冲）。
    ///
    /// 新 SDK 的 Bootloader 以 6 Mbaud 握手/打印，旧 Bootloader 固定 115200；
    /// 速率必须按**设备上实际安装的** Bootloader 选择。
    pub fn open_with_baud(port_name: &str, baud: u32) -> Result<Self> {
        let link = SerialLink::open(port_name, baud)?;
        Ok(Self::with_link_baud(link, baud))
    }
}

impl<L: UartLink> UartLoader<L> {
    /// 在任意 [`UartLink`] 上建立会话（默认超时，115200 握手）；会话号随机生成且非零。
    pub fn with_link(link: L) -> Self {
        Self::with_link_baud(link, DEFAULT_BAUD)
    }

    /// 在任意 [`UartLink`] 上以指定握手速率建立会话。
    pub fn with_link_baud(link: L, baud: u32) -> Self {
        Self::with_timing_baud(link, baud, UartTiming::default())
    }

    /// 在任意 [`UartLink`] 上建立会话并指定超时节奏（115200 握手）。
    pub fn with_timing(link: L, timing: UartTiming) -> Self {
        Self::with_timing_baud(link, DEFAULT_BAUD, timing)
    }

    /// 在任意 [`UartLink`] 上以指定握手速率建立会话并指定超时节奏。
    pub fn with_timing_baud(link: L, baud: u32, timing: UartTiming) -> Self {
        Self {
            link,
            session: new_session(),
            sequence: 0,
            baud,
            base_baud: baud,
            timing,
            hello: None,
            pending: Vec::new(),
            console: Vec::new(),
        }
    }

    /// 当前主机侧波特率。
    pub fn current_baud(&self) -> u32 {
        self.baud
    }

    /// 握手结果（未握手时为 `None`）。
    pub fn hello_info(&self) -> Option<HelloInfo> {
        self.hello
    }

    /// 同一条 UART 上收集到的原始输出（含文本日志）。
    pub fn console(&self) -> &[u8] {
        &self.console
    }

    /// 取走已收集的控制台输出。
    pub fn take_console(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.console)
    }

    /// 底层链路（只读）。
    pub fn link(&self) -> &L {
        &self.link
    }

    /// 握手并按需切速，供连通性探测使用。
    pub fn probe(&mut self, baud: u32) -> Result<HelloInfo> {
        let info = self.hello()?;
        self.select_baud(baud)?;
        Ok(info)
    }

    /// 在默认窗口内约每 50 毫秒重发 `HELLO`（固定序号 0）。
    pub fn hello(&mut self) -> Result<HelloInfo> {
        self.hello_with_window(self.timing.hello_window)
    }

    /// 在指定窗口内约每 50 毫秒重发 `HELLO`。
    ///
    /// 返回协议版本、应用上限、已安装大小和能力字；协议版本高于 2 时明确报错，
    /// 提示升级工具而不是继续猜字段。自动探测握手速率时用短窗口快速判断。
    pub fn hello_with_window(&mut self, window: Duration) -> Result<HelloInfo> {
        let packet = encode_frame(CMD_HELLO, self.session, 0, &[])?;
        let deadline = Instant::now() + window;
        loop {
            self.link.write_all(&packet)?;
            self.link.flush()?;
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait = self.timing.hello_interval.min(deadline.saturating_duration_since(now));
            if let Some((status, body)) = self.read_reply(CMD_HELLO, 0, now + wait)? {
                if status == LoaderStatus::Ok {
                    if let Some(info) = parse_hello(&body)? {
                        self.hello = Some(info);
                        return Ok(info);
                    }
                }
            }
        }
        bail!(
            "{} 秒内未收到 F101 串口加载器的 HELLO 应答（会话 0x{:08X}，序号 0）：请确认目标串口接线与设备已进入 Bootloader；旧 Bootloader 握手为 115200，新 Bootloader 为 6000000（当前按 {} 8N1 握手）",
            window.as_secs_f32(),
            self.session,
            self.base_baud
        )
    }

    /// 切换传输档位：先在主机侧预检目标速率，再发 BAUD，应答在原速率收到后主机才改速率，
    /// 并用 STATUS 确认会话。
    ///
    /// 预检（`set_baud(baud)` 后立刻切回当前握手速率）是必要的：如果驱动/适配器不支持
    /// 目标速率，失败必须发生在**发 BAUD 之前**——否则设备已经切速，主机还停在旧速率，
    /// 整条链路就失联了，只能复位重来。
    pub fn select_baud(&mut self, baud: u32) -> Result<()> {
        ensure!(SUPPORTED_BAUDS.contains(&baud), "不支持的 F101 串口速率 {baud}（仅支持 115200、1000000、2000000、6000000）");
        // 115200 只能出现在复位后的握手上，协议不允许用 BAUD 切回。
        if baud == DEFAULT_BAUD {
            ensure!(
                self.baud == DEFAULT_BAUD,
                "设备不接受用 BAUD 命令切回 115200：请复位后重新握手（wait_for_boot 会先切到固件包声明的控制台速率）"
            );
            return Ok(());
        }
        // 新 Bootloader 的握手速率是 6 Mbaud：当前已经在 6 Mbaud 时不用再发 BAUD。
        if baud == self.base_baud {
            ensure!(
                self.baud == self.base_baud,
                "设备不接受用 BAUD 命令切回握手速率 {}：请复位后重新握手（wait_for_boot 会先切到固件包声明的控制台速率）",
                self.base_baud
            );
            return Ok(());
        }
        if baud == self.baud {
            return Ok(());
        }
        // 预检：能切过去再切回来，才允许发 BAUD。
        let base = self.base_baud;
        self.link.set_baud(baud).with_context(|| format!("主机串口不支持 {baud}：速率预检失败，未发送 BAUD 命令"))?;
        self.link.set_baud(base).with_context(|| format!("{baud} 速率预检后切回 {base} 失败：未发送 BAUD 命令"))?;
        let payload = baud.to_le_bytes();
        let body = self.exchange(CMD_BAUD, &payload, self.timing.response, NORMAL_ATTEMPTS, None)?;
        ensure!(body.len() == payload.len() && body == payload, "F101 加载器未接受 {baud} 速率（应答载荷 {:02X?}）", body);
        self.link.set_baud(baud).with_context(|| format!("串口切换到 {baud} 失败"))?;
        self.baud = baud;
        // 旧速率下的残留字节在新速率上没有意义。
        self.pending.clear();
        self.status().context("切速后确认会话失败（请复位后从握手速率重新握手）")?;
        Ok(())
    }

    /// 把主机侧速率切回加载器复位后的握手速率；设备复位/提交完成后本来就回到该速率。
    pub fn restore_default_baud(&mut self) -> Result<()> {
        if self.baud == self.base_baud {
            return Ok(());
        }
        let base = self.base_baud;
        self.link.set_baud(base).with_context(|| format!("切换回握手速率 {base} 失败"))?;
        self.baud = base;
        self.pending.clear();
        Ok(())
    }

    /// 把主机侧切到固件包声明的控制台速率，准备监听启动日志。
    ///
    /// loader 复位后自己回到握手速率（旧 Bootloader 115200、新 Bootloader 6000000），但
    /// **应用**的控制台按 `info.json` 的 `user.log_br` 打印
    /// 启动行与就绪证据：只有切到那个速率才看得懂日志，用 115200 只会收到乱码。
    fn switch_console_baud(&mut self, console_baud: u32) -> Result<()> {
        if self.baud == console_baud {
            return Ok(());
        }
        self.link
            .set_baud(console_baud)
            .with_context(|| format!("切换控制台速率到 {console_baud} 失败（固件包 info.json 的 user.log_br）"))?;
        self.baud = console_baud;
        self.pending.clear();
        Ok(())
    }

    /// 同一条 UART 上的 RTS→RESET 复位（不重开串口、不发 `RESET` 帧）。
    ///
    /// 先把主机侧切回握手速率：loader 复位后就在这个速率上，协议命令必须用它。
    /// 但**应用**的控制台按固件包的 `user.log_br` 输出日志（新 SDK 的 101 包是 6000000），
    /// 所以监听启动日志前还要再切到那个速率，见 [`Self::wait_for_boot`]。
    /// 物理复位让会话缓存（[`Self::hello_info`]）失效：pulse 之后若要再发协议命令，必须重新
    /// `HELLO`；`wait_for_boot` 只读控制台日志，因此启动验证不需要重新握手。
    /// 随后只 pulse 一次 RTS——复位是物理动作，重试反而会把设备按在复位里。
    pub fn rts_reset(&mut self, pulse: Duration) -> Result<()> {
        self.restore_default_baud().context("RTS 复位前切回握手速率失败")?;
        // 复位后旧会话、旧速率下的残留字节都不再可信；baud 已是握手速率时 restore 不做清理。
        self.pending.clear();
        self.hello = None;
        self.link.rts_reset(pulse).context("目标串口 RTS 复位失败")
    }

    /// STATUS 查询（会话内查询，不推进命令序号）。
    pub fn status(&mut self) -> Result<LoaderState> {
        let body = self.exchange(CMD_STATUS, &[], self.timing.response, NORMAL_ATTEMPTS, None)?;
        ensure!(body.len() == 20, "STATUS 应答长度应为 20 字节，实际 {}", body.len());
        Ok(LoaderState {
            phase: read_u32(&body, 0),
            received: read_u32(&body, 4),
            last_status: read_u32(&body, 8),
            installed_size: read_u32(&body, 12),
            installed_payload_crc32: read_u32(&body, 16),
        })
    }

    /// 查询 PARTINFO 并与固件包的分区几何核对，返回该分区信息。
    ///
    /// 分区 ID 顺序来自协议（app/script/kv/littlefs/bootloader/upgrade/res），
    /// 偏移和容量以设备的 PARTINFO 为准，必须与 [`F101Package`] 一致。
    pub fn checked_partinfo(&mut self, package: &F101Package, partition: &str) -> Result<PartitionInfo> {
        self.ensure_capability(CAP_PARTITION, "分区读写")?;
        let id = partition_id(partition).with_context(|| format!("未知的 F101 分区名 {partition}"))?;
        let expected = package.partition(partition).with_context(|| format!("F101 SOC 缺少分区 {partition}"))?;
        let entries = self.partinfo()?;
        let info = entries
            .get(id as usize)
            .with_context(|| format!("加载器 PARTINFO 没有分区 {partition}（第 {id} 项，共 {} 项）", entries.len()))?;
        ensure!(
            info.offset == expected.offset && info.size == expected.size,
            "加载器 {partition} 分区几何 0x{:X}+0x{:X} 与固件包 0x{:X}+0x{:X} 不一致",
            info.offset,
            info.size,
            expected.offset,
            expected.size
        );
        Ok(*info)
    }

    /// 写入分区镜像并等待设备 COMMIT 读回。
    ///
    /// 只允许 app/script/kv/littlefs/res：
    /// - app 沿用参考主机的 8/16 字节 `BEGIN`；script/kv/littlefs 走 20 字节分区形式；
    /// - `res` 先发一次 `MAINTAIN`，再走 20 字节分区形式；
    /// - `bootloader`/`upgrade` 一律拒绝（bootloader 走 [`Self::write_bootloader_maintenance`] 的维护写）；
    /// - 写前校验镜像非空、不超分区容量、与固件包声明的字节数/SHA-256 一致；
    /// - app 还要求不超过握手返回的 `app_limit`。
    ///
    /// COMMIT 不自动重发，只有设备返回 OK（整区读回核对完成）才返回成功。
    pub fn write_partition(&mut self, package: &F101Package, partition: &str, image: &[u8], on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<WriteReport> {
        self.write_partition_inner(package, partition, image, true, on_progress, cancel)
    }

    /// 写入用户提供的自定义完整镜像，只允许 script/kv/littlefs。
    ///
    /// 与 [`Self::write_partition`] 的唯一差别是不再核对固件包声明的字节数/SHA-256
    /// （自定义镜像本来就不在包里）。分区容量、PARTINFO 几何、能力位等检查完全相同；
    /// app/res 仍必须走 `write_partition`，那里的包内校验不会被削弱。
    pub fn write_custom_partition(&mut self, package: &F101Package, partition: &str, image: &[u8], on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<WriteReport> {
        ensure!(
            matches!(partition, "script" | "kv" | "littlefs"),
            "自定义镜像只允许写 script/kv/littlefs，{partition} 必须使用固件包内镜像（保留包内 SHA-256 校验）"
        );
        self.write_partition_inner(package, partition, image, false, on_progress, cancel)
    }

    /// 通过 UART 维护写更新 Bootloader：`MAINTAIN(4)` → 20 字节 `BEGIN` → `DATA` → `COMMIT`。
    ///
    /// 主机侧前置校验（包内字节数/SHA-256、分区容量、eGON 结构）失败时，返回的错误链里带
    /// [`HostRejected`]；判据是 `err.chain().any(|cause| cause.downcast_ref::<HostRejected>().is_some())`，
    /// 而不是顶层 `downcast_ref`——若调用方套了 `context`，只有逐级 downcast 才找得到它。
    /// 上层据此判定「不该降级到 FEL」；设备侧与通信失败是普通错误，调用方降级 FEL。
    ///
    /// 注意：这里**故意不做**分区几何比对（对比 [`Self::checked_partinfo`]）。几何不符正是本次维护写要
    /// 修复的状态，若要求 bootloader 分区几何与包一致，就再也进不到维护写，修复路径会被堵死。
    /// 因此这里只要求条目存在且带 [`PARTITION_FLAG_MAINTENANCE`]。
    ///
    /// 发帧顺序与 [`Self::write_partition`] 相同：`PARTINFO` → `MAINTAIN(4)` → `BEGIN` → `DATA`… → `COMMIT`，
    /// 后三步共用 `transfer_and_commit`。
    pub fn write_bootloader_maintenance(&mut self, package: &F101Package, image: &[u8], on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<WriteReport> {
        let meta = package.partition("bootloader").ok_or_else(|| host_reject("F101 固件包缺少 bootloader 分区"))?;
        if image.is_empty() {
            return Err(host_reject("F101 bootloader 镜像为空"));
        }
        if let Err(error) = verify_package_image(package, "bootloader", image) {
            return Err(host_reject(format!("{error:#}")));
        }
        let image_size = u32::try_from(image.len()).map_err(|_| host_reject("F101 bootloader 镜像长度超出 32 位"))?;
        if image_size > meta.size {
            return Err(host_reject(format!("F101 bootloader 镜像 {image_size} 字节超出分区容量 {} 字节", meta.size)));
        }
        if let Err(error) = super::egon_image_valid(image, meta.size) {
            return Err(host_reject(format!("{error:#}")));
        }

        check_cancel(cancel)?;
        let hello = self.negotiated()?;
        hello.require_capability(CAP_MAINTENANCE, "bootloader 维护写入")?;
        let entries = self.partinfo()?;
        let info = entries
            .get(PARTITION_BOOTLOADER as usize)
            .with_context(|| format!("加载器 PARTINFO 没有 bootloader 分区（第 {} 项，共 {} 项）", PARTITION_BOOTLOADER, entries.len()))?;
        ensure!(
            info.allows(PARTITION_FLAG_MAINTENANCE),
            "加载器不允许维护写 bootloader（PARTINFO flags 0x{:02X} 缺少 0x{:02X}）",
            info.flags,
            PARTITION_FLAG_MAINTENANCE
        );
        self.maintain(PARTITION_BOOTLOADER).context("申请 bootloader 维护写授权失败")?;
        self.transfer_and_commit("bootloader", PARTITION_BOOTLOADER, image, on_progress, cancel)
    }

    /// `verify_package` 为 false 时跳过包内字节数/SHA-256 核对（仅自定义镜像路径）。
    fn write_partition_inner(
        &mut self,
        package: &F101Package,
        partition: &str,
        image: &[u8],
        verify_package: bool,
        on_progress: &ProgressCallback,
        cancel: &AtomicBool,
    ) -> Result<WriteReport> {
        check_cancel(cancel)?;
        let id = writable_partition_id(partition)?;
        let meta = package.partition(partition).with_context(|| format!("F101 SOC 缺少分区 {partition}"))?;
        ensure!(!image.is_empty(), "F101 {partition} 镜像为空");
        let image_size = u32::try_from(image.len()).with_context(|| format!("F101 {partition} 镜像长度超出 32 位"))?;
        ensure!(image_size <= meta.size, "F101 {partition} 镜像 {image_size} 字节超出分区容量 {} 字节", meta.size);
        if verify_package {
            verify_package_image(package, partition, image)?;
        }

        let hello = self.negotiated()?;
        hello.require_capability(CAP_PARTITION, "分区写入")?;
        if id == PARTITION_RES {
            hello.require_capability(CAP_MAINTENANCE, "res 维护写入")?;
        }
        if id == PARTITION_APP {
            ensure!(
                image_size <= hello.app_limit,
                "F101 应用镜像 {image_size} 字节超出加载器 app_limit {} 字节",
                hello.app_limit
            );
        }

        let info = self.checked_partinfo(package, partition)?;
        let required_flag = if id == PARTITION_RES { PARTITION_FLAG_MAINTENANCE } else { PARTITION_FLAG_WRITE };
        ensure!(
            info.allows(required_flag),
            "加载器不允许向分区 {partition} 写入（PARTINFO flags 0x{:02X} 缺少 0x{required_flag:02X}）",
            info.flags
        );
        check_cancel(cancel)?;
        if id == PARTITION_RES {
            self.maintain(id).context("申请 res 维护写授权失败")?;
        }
        self.transfer_and_commit(partition, id, image, on_progress, cancel)
    }

    /// 独立擦除分区，只允许 kv/littlefs；成功应答的字节数必须等于分区容量。
    ///
    /// ERASE 不自动重发，收到 BUSY 时按 `progress` 重新开始等待。
    pub fn erase_partition(&mut self, package: &F101Package, partition: &str, on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<EraseReport> {
        check_cancel(cancel)?;
        ensure!(
            partition == "kv" || partition == "littlefs",
            "独立擦除只允许 kv/littlefs，不能擦除 {partition}（app/script 由写流程整区擦写，bootloader/upgrade/res 不提供独立擦除）"
        );
        let id = partition_id(partition).with_context(|| format!("未知的 F101 分区名 {partition}"))?;
        let info = self.checked_partinfo(package, partition)?;
        ensure!(
            info.allows(PARTITION_FLAG_ERASE),
            "加载器不允许独立擦除 {partition}（PARTINFO flags 0x{:02X} 缺少 0x{PARTITION_FLAG_ERASE:02X}）",
            info.flags
        );
        check_cancel(cancel)?;
        report(on_progress, partition, 0.0, &format!("擦除 {partition}（{} 字节）", info.size));
        let mut erase_progress = |progress: u32| {
            let ratio = if info.size == 0 { 1.0 } else { (f64::from(progress) / f64::from(info.size)).min(1.0) };
            report(on_progress, partition, (ratio * 99.0) as f32, &format!("擦除 {partition} {progress}/{} 字节", info.size));
        };
        let payload = id.to_le_bytes();
        let body = self.exchange(CMD_ERASE, &payload, self.timing.commit, ONCE_ONLY, Some(&mut erase_progress))?;
        ensure!(body.len() == 4, "ERASE 应答长度应为 4 字节，实际 {}", body.len());
        let erased = read_u32(&body, 0);
        ensure!(erased == info.size, "加载器报告的 {partition} 擦除长度 {erased} 与分区容量 {} 不一致", info.size);
        report(on_progress, partition, 100.0, &format!("{partition} 已擦除（首扇区读回全 0xFF）"));
        Ok(EraseReport {
            partition: partition.to_string(),
            partition_id: id,
            erased_bytes: erased,
            first_sector_readback_verified: true,
        })
    }

    /// 软件复位（watchdog），不操作 PD5；应答只证明设备接受复位。
    pub fn software_reset(&mut self) -> Result<()> {
        self.ensure_capability(CAP_DEVICE_CONTROL, "软件复位")?;
        // RESET 不自动重发；应答后设备回到 Bootloader 的握手速率重启。
        self.exchange(CMD_RESET, &[], self.timing.response, ONCE_ONLY, None)?;
        self.restore_default_baud()
    }

    /// 软件复位并在同一条 UART 上等待启动标记（`console_baud` 见 [`Self::wait_for_boot`]）。
    pub fn reset_and_wait_boot(&mut self, expected_source: &str, console_baud: u32, timeout: Duration, cancel: &AtomicBool) -> Result<BootMarkers> {
        self.software_reset()?;
        self.wait_for_boot(expected_source, console_baud, timeout, cancel)
    }

    /// 等待启动行 `F101_BOOT`/`F101_CSDK_BOOT source=<expected_source>` 与就绪证据：
    /// 显式标记 `F101_UART_READY`/`F101_CSDK_READY`，或 LuatOS 主流程版本行 `LuatOS@<型号>`。
    ///
    /// 先把主机侧速率切到固件包声明的控制台速率 `console_baud`（`info.json` 的 `user.log_br`；
    /// loader 复位后回到 115200，但应用按这个速率输出日志），
    /// 再在同一条 UART 上收集文本；`source=` 与期望构建不一致时立即报错，
    /// 不把「加载器接受跳转」当成「应用已经运行」。就绪证据必须出现在启动行之后。
    pub fn wait_for_boot(&mut self, expected_source: &str, console_baud: u32, timeout: Duration, cancel: &AtomicBool) -> Result<BootMarkers> {
        self.switch_console_baud(console_baud)?;
        let deadline = Instant::now() + timeout;
        let mut scan_from = 0usize;
        let mut boot: Option<(String, usize)> = None;
        let mut ready_at: Option<usize> = None;
        loop {
            let scan = self.scan_markers(scan_from);
            scan_from = scan.next;
            if let Some((source, source_end)) = scan.boot {
                ensure!(source == expected_source, "F101 启动日志的构建 source 不匹配：期望 {expected_source}，实际 {source}");
                // 只保留最新一条启动行：更靠后的行出现后，之前的就绪标记不再算本次证据。
                boot = Some((source, source_end));
            }
            if let Some(position) = scan.ready {
                ready_at = Some(ready_at.map_or(position, |previous| previous.max(position)));
            }
            if let Some((source, source_end)) = &boot {
                if ready_at.is_some_and(|position| position >= *source_end) {
                    return Ok(BootMarkers {
                        boot_source: source.clone(),
                        ready: true,
                    });
                }
            }
            check_cancel(cancel)?;
            if Instant::now() >= deadline {
                let captured = match (&boot, ready_at) {
                    (Some((source, _)), _) => format!("已捕获启动行 source={source}（F101_CSDK_BOOT/F101_BOOT），缺少就绪证据（{READY_EVIDENCE}）"),
                    (None, Some(_)) => format!("已捕获就绪证据（{READY_EVIDENCE}），缺少带 source= 的启动行"),
                    (None, None) => "未捕获任何启动标记".to_string(),
                };
                bail!("等待 F101 应用启动标记超时（{} 秒）：{captured}", timeout.as_secs_f32());
            }
            if self.pump()? == 0 {
                std::thread::sleep(self.timing.poll);
            }
        }
    }

    // ─── 内部实现 ───

    fn negotiated(&self) -> Result<HelloInfo> {
        self.hello.context("尚未与 F101 串口加载器握手（先调用 hello）")
    }

    fn ensure_capability(&self, capability: u32, feature: &str) -> Result<()> {
        self.negotiated()?.require_capability(capability, feature)
    }

    /// 每帧 `DATA` 载荷：115200 用 1024，高速档用 4096，且不超过设备声明的上限。
    fn frame_bytes(&self, hello: &HelloInfo) -> usize {
        let base = if self.baud == DEFAULT_BAUD { SLOW_FRAME } else { FAST_FRAME };
        base.min(hello.data_limit())
    }

    /// 查询 `PARTINFO`（条目顺序即协议分区 ID）。
    pub fn partinfo(&mut self) -> Result<Vec<PartitionInfo>> {
        self.ensure_capability(CAP_PARTITION, "分区读写")?;
        let body = self.exchange(CMD_PARTINFO, &[], self.timing.response, NORMAL_ATTEMPTS, None)?;
        ensure!(body.len() >= 4, "PARTINFO 应答长度 {} 小于 4 字节", body.len());
        let count = read_u32(&body, 0) as usize;
        ensure!(body.len() == 4 + count * 12, "PARTINFO 应答长度 {} 与分区数 {count} 不匹配", body.len());
        let mut entries = Vec::with_capacity(count);
        for index in 0..count {
            let base = 4 + index * 12;
            entries.push(PartitionInfo {
                id: index as u32,
                offset: read_u32(&body, base),
                size: read_u32(&body, base + 4),
                flags: read_u32(&body, base + 8),
            });
        }
        Ok(entries)
    }

    fn maintain(&mut self, id: u32) -> Result<()> {
        self.ensure_capability(CAP_MAINTENANCE, "维护写入")?;
        ensure!(id == PARTITION_BOOTLOADER || id == PARTITION_RES, "维护写只允许 bootloader/res，不能用于分区 ID {id}");
        let payload = id.to_le_bytes();
        let body = self.exchange(CMD_MAINTAIN, &payload, self.timing.response, NORMAL_ATTEMPTS, None)?;
        ensure!(body == payload, "加载器未接受维护目标 {id}（应答载荷 {:02X?}）", body);
        Ok(())
    }

    /// 编码选择 → `BEGIN` → `DATA` → `COMMIT`，返回写入证据。
    ///
    /// 调用方负责此前的全部校验与（维护写场景的）`MAINTAIN` 授权。
    fn transfer_and_commit(&mut self, partition: &str, id: u32, image: &[u8], on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<WriteReport> {
        check_cancel(cancel)?;
        let hello = self.negotiated()?;
        let (codec, packed) = choose_payload(image, &hello)?;
        let packed_size = u32::try_from(packed.len()).context("F101 传输长度超出 32 位")?;
        let frame_bytes = self.frame_bytes(&hello);
        let image_size = u32::try_from(image.len()).context("F101 镜像长度超出 32 位")?;
        let image_crc32 = crc32fast::hash(image);
        report(
            on_progress,
            partition,
            0.0,
            &format!(
                "串口写入 {partition} {image_size} 字节（{codec}，传输 {packed_size} 字节，{frame_bytes} 字节帧）",
                codec = codec.name()
            ),
        );

        let mut begin = Vec::with_capacity(20);
        begin.extend_from_slice(&image_size.to_le_bytes());
        begin.extend_from_slice(&image_crc32.to_le_bytes());
        if id != PARTITION_APP || codec == Codec::Deflate {
            begin.extend_from_slice(&packed_size.to_le_bytes());
            begin.extend_from_slice(&codec.code().to_le_bytes());
        }
        if id != PARTITION_APP {
            begin.extend_from_slice(&id.to_le_bytes());
        }
        let body = self.exchange(CMD_BEGIN, &begin, self.timing.response, NORMAL_ATTEMPTS, None)?;
        ensure!(body.len() == 4, "BEGIN 应答长度应为 4 字节，实际 {}", body.len());
        ensure!(read_u32(&body, 0) == 0, "BEGIN 应答的已接收字节数不为 0（{:02X?}）", body);

        let mut offset = 0usize;
        while offset < packed.len() {
            check_cancel(cancel)?;
            let end = (offset + frame_bytes).min(packed.len());
            let chunk = &packed[offset..end];
            let mut request = Vec::with_capacity(4 + chunk.len());
            request.extend_from_slice(&(offset as u32).to_le_bytes());
            request.extend_from_slice(chunk);
            let timeout = self.timing.response + Duration::from_secs_f64(10.0 * chunk.len() as f64 / f64::from(self.baud));
            let body = self.exchange(CMD_DATA, &request, timeout, NORMAL_ATTEMPTS, None)?;
            ensure!(body.len() == 4, "DATA 应答长度应为 4 字节，实际 {}", body.len());
            let received = read_u32(&body, 0) as usize;
            ensure!(received == end, "DATA 应答的已接收字节数 {received} 与本机已发送 {end} 不一致");
            offset = end;
            report(
                on_progress,
                partition,
                percent(offset, packed.len()) * 0.9,
                &format!("传输 {partition} {offset}/{} 字节", packed.len()),
            );
        }

        check_cancel(cancel)?;
        let mut commit_progress = |progress: u32| {
            let ratio = if image_size == 0 { 1.0 } else { (f64::from(progress) / f64::from(image_size)).min(1.0) };
            report(
                on_progress,
                partition,
                (90.0 + ratio * 9.5) as f32,
                &format!("设备擦写并读回 {partition} {progress}/{image_size} 字节"),
            );
        };
        // COMMIT 不自动重发：擦写已经开始，重发只会打扰设备的单次提交。
        let _commit = self.exchange(CMD_COMMIT, &[], self.timing.commit, ONCE_ONLY, Some(&mut commit_progress))?;
        report(on_progress, partition, 100.0, &format!("{partition} 已写入并整区读回核对"));
        Ok(WriteReport {
            partition: partition.to_string(),
            partition_id: id,
            image_size,
            image_crc32,
            codec,
            packed_size,
            frame_bytes,
            nor_readback_verified: true,
        })
    }

    /// 发一条命令并收应答；`busy` 只对 COMMIT/ERASE 的 BUSY 帧回调，并重置等待窗口。
    fn exchange(&mut self, command: u8, payload: &[u8], timeout: Duration, attempts: usize, mut busy: Option<&mut dyn FnMut(u32)>) -> Result<Vec<u8>> {
        if command != CMD_STATUS {
            self.sequence = self.sequence.wrapping_add(1);
            ensure!(self.sequence != 0, "F101 命令序号回绕到 0");
        }
        let packet = encode_frame(command, self.session, self.sequence, payload)?;
        for _ in 0..attempts {
            // 重发必须逐字节相同：同序号、同内容，设备据此返回上一结果而不重复推进。
            self.link.write_all(&packet)?;
            self.link.flush()?;
            let mut deadline = Instant::now() + timeout;
            loop {
                match self.read_reply(command, self.sequence, deadline)? {
                    None => break,
                    Some((LoaderStatus::Busy, body)) if matches!(command, CMD_COMMIT | CMD_ERASE) => {
                        if let Some(callback) = busy.as_deref_mut() {
                            callback(body.get(..4).map(|data| read_u32(data, 0)).unwrap_or(0));
                        }
                        deadline = Instant::now() + timeout;
                    }
                    Some((LoaderStatus::Ok, body)) => return Ok(body),
                    Some((status, _)) => return Err(status_error(command, status)),
                }
            }
        }
        bail!(
            "等待 F101 加载器应答超时：命令 {}（0x{command:02X}）序号 {}，已发送 {attempts} 次",
            command_name(command),
            self.sequence
        )
    }

    /// 从待解数据里切出下一条已被 `00` 分隔的 COBS 数据。
    fn take_segment(&mut self) -> Option<Vec<u8>> {
        let end = self.pending.iter().position(|&byte| byte == 0)?;
        let segment: Vec<u8> = self.pending.drain(..end).collect();
        self.pending.remove(0);
        Some(segment)
    }

    /// 读一次串口并把字节同时记入待解数据与控制台。
    fn pump(&mut self) -> Result<usize> {
        let mut buffer = [0u8; READ_CHUNK];
        let count = self.link.read(&mut buffer)?;
        if count == 0 {
            return Ok(0);
        }
        let data = &buffer[..count];
        self.pending.extend_from_slice(data);
        if self.pending.len() > MAX_PENDING && !self.pending.contains(&0) {
            // 长时间没有分隔符：握手前的文本日志或噪声，丢弃后继续找帧。
            self.pending.clear();
        }
        self.console.extend_from_slice(data);
        if self.console.len() > CONSOLE_LIMIT {
            let drop = self.console.len() - CONSOLE_LIMIT;
            self.console.drain(..drop);
        }
        Ok(count)
    }

    /// 在截止时间前等待指定命令/序号的应答；放弃前返回 `None`。
    /// 文本噪声、坏帧、其它会话或其它序号的帧全部丢弃。
    fn read_reply(&mut self, command: u8, sequence: u32, deadline: Instant) -> Result<Option<(LoaderStatus, Vec<u8>)>> {
        loop {
            while let Some(segment) = self.take_segment() {
                if segment.is_empty() {
                    continue;
                }
                let frame = match decode_frame(&segment) {
                    Ok(frame) => frame,
                    Err(_) => continue,
                };
                if frame.command != command | 0x80 || frame.session != self.session || frame.sequence != sequence {
                    continue;
                }
                ensure!(!frame.payload.is_empty(), "F101 加载器应答缺少状态字节（命令 0x{command:02X}）");
                let status = LoaderStatus::from_code(frame.payload[0]);
                return Ok(Some((status, frame.payload[1..].to_vec())));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            if self.pump()? == 0 {
                std::thread::sleep(self.timing.poll);
            }
        }
    }

    /// 扫描控制台里新增的启动标记。
    fn scan_markers(&self, from: usize) -> MarkerScan {
        // 标记（以及 source= 的值）可能跨读取块，回看一段重叠区域；
        // 只认最近一条启动行（`F101_CSDK_BOOT` 或 `F101_BOOT`）本行内的 `source=`。
        let start = from.saturating_sub(MARKER_OVERLAP).min(self.console.len());
        let text = &self.console[start..];
        let boot = find_last_boot_source(text).map(|(source, end)| (source, start + end));
        // 就绪标记必须是前后边界完整的独立标记，位置用来核对它在启动行之后。
        let ready = find_ready(text).map(|position| start + position);
        MarkerScan {
            boot,
            ready,
            next: self.console.len(),
        }
    }
}

// ─── 辅助函数 ────────────────────────────────────────────────────────────────

/// 启动标记扫描结果（位置都是控制台内的绝对偏移）。
struct MarkerScan {
    /// 最新启动行的 `source=` 值，以及该值结束处的偏移。
    boot: Option<(String, usize)>,
    /// 边界完整的就绪标记偏移。
    ready: Option<usize>,
    /// 下一次扫描的起点（已收到的位置）。
    next: usize,
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn find_last(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).rposition(|window| window == needle)
}

/// 从启动标记之后的文本里解析**同一行**的 `source=` 值（到空白或行尾）。
///
/// 只认标记所在行：`source=` 出现在后续行（HELLO/COMMIT 等日志）时返回 `None`，不能借用。
/// 行还没收全（没有 CR/LF，值又一直到缓冲末尾）时同样返回 `None`，等下一轮再扫。
/// 返回值第二项是值结束处在这段文本里的相对偏移。
fn parse_boot_source(rest: &[u8]) -> Option<(String, usize)> {
    let line_end = rest.iter().position(|&byte| byte == b'\r' || byte == b'\n').unwrap_or(rest.len());
    let line = &rest[..line_end];
    let position = find(line, b"source=")?;
    let value_start = position + b"source=".len();
    let value = &line[value_start..];
    let end = match value.iter().position(|&byte| !byte.is_ascii_graphic()) {
        Some(end) => end,
        // 值一直到行尾：只有整行已收到 CR/LF 才算收全。
        None if line_end < rest.len() => value.len(),
        None => return None,
    };
    if end == 0 {
        return None;
    }
    Some((String::from_utf8_lossy(&value[..end]).to_string(), value_start + end))
}

/// 最新一条启动标记所在行的 `source=` 值与值结束位置；该行没收全时不回退到更早的行。
fn find_last_boot_source(text: &[u8]) -> Option<(String, usize)> {
    let (position, length) = BOOT_MARKERS
        .iter()
        .filter_map(|marker| find_last(text, marker).map(|position| (position, marker.len())))
        .max_by_key(|(position, _)| *position)?;
    let (source, end) = parse_boot_source(&text[position + length..])?;
    Some((source, position + length + end))
}

fn is_marker_boundary(byte: u8) -> bool {
    !byte.is_ascii_alphanumeric() && byte != b'_'
}

/// 最早一处就绪证据的偏移：显式就绪标记（`F101_CSDK_READY`/`F101_UART_READY`）或 LuatOS
/// 主流程版本行（`LuatOS@<型号> …`）。
///
/// 显式标记前后都不能是 ASCII 字母/数字/下划线，避免 `F101_CSDK_READY_FAIL`、
/// `MY_F101_CSDK_READY` 这类形似 token 被当成 ready。版本行的 `@` 后面紧跟型号
/// （`LuatOS@F101S4`），因此只检查前缀边界。
fn find_ready(text: &[u8]) -> Option<usize> {
    let explicit = READY_MARKERS.iter().filter_map(|marker| {
        let mut from = 0;
        while let Some(offset) = find(&text[from..], marker) {
            let position = from + offset;
            let after = position + marker.len();
            let before_ok = position == 0 || is_marker_boundary(text[position - 1]);
            let after_ok = after == text.len() || is_marker_boundary(text[after]);
            if before_ok && after_ok {
                return Some(position);
            }
            from = position + 1;
        }
        None
    });
    let banner = std::iter::once(MAIN_BANNER).filter_map(|marker| {
        let mut from = 0;
        while let Some(offset) = find(&text[from..], marker) {
            let position = from + offset;
            if position == 0 || is_marker_boundary(text[position - 1]) {
                return Some(position);
            }
            from = position + 1;
        }
        None
    });
    explicit.chain(banner).min()
}

/// 分区名到协议分区 ID。
pub fn partition_id(name: &str) -> Option<u32> {
    match name {
        "app" => Some(PARTITION_APP),
        "script" => Some(PARTITION_SCRIPT),
        "kv" => Some(PARTITION_KV),
        "littlefs" => Some(PARTITION_LITTLEFS),
        "bootloader" => Some(PARTITION_BOOTLOADER),
        "upgrade" => Some(PARTITION_UPGRADE),
        "res" => Some(PARTITION_RES),
        _ => None,
    }
}

/// 本工具通过普通写入口允许写入的分区 ID（bootloader 只走维护写，upgrade 只读）。
///
/// 白名单语义（默认拒绝）：以后 `partition_id` 新增分区时，必须先显式加进允许集合才能写。
fn writable_partition_id(partition: &str) -> Result<u32> {
    let id = partition_id(partition).with_context(|| format!("未知的 F101 分区名 {partition}"))?;
    match id {
        PARTITION_APP | PARTITION_SCRIPT | PARTITION_KV | PARTITION_LITTLEFS | PARTITION_RES => Ok(id),
        PARTITION_BOOTLOADER => bail!("分区 bootloader 只能走维护写入口 write_bootloader_maintenance（MAINTAIN(4) 授权 + 主机侧 eGON 校验），普通写入口不写它"),
        PARTITION_UPGRADE => bail!("分区 upgrade 是升级/只读区，本工具不写它"),
        _ => bail!("本工具不通过普通写入口写分区 {partition}：仅支持 app/script/kv/littlefs（普通写）与 res（单次 MAINTAIN）"),
    }
}

/// 若固件包为该分区声明了镜像，则再次核对字节数与 SHA-256（防止写错文件）。
fn verify_package_image(package: &F101Package, partition: &str, image: &[u8]) -> Result<()> {
    let Some(spec) = package.image(partition) else {
        return Ok(());
    };
    ensure!(
        image.len() as u64 == u64::from(spec.bytes),
        "F101 {partition} 镜像大小 {} 与固件包元数据的 bytes {} 不一致",
        image.len(),
        spec.bytes
    );
    let digest = format!("{:x}", Sha256::digest(image));
    ensure!(
        digest.eq_ignore_ascii_case(&spec.sha256),
        "F101 {partition} 镜像 SHA-256 校验失败（期望 {}，实际 {digest}）",
        spec.sha256
    );
    Ok(())
}

/// 选择传输编码：只有设备支持 deflate 且确实更小时才压缩。
fn choose_payload(image: &[u8], hello: &HelloInfo) -> Result<(Codec, Vec<u8>)> {
    if hello.supports(CAP_DEFLATE) {
        let packed = zlib_compress(image)?;
        if packed.len() < image.len() {
            return Ok((Codec::Deflate, packed));
        }
    }
    Ok((Codec::Raw, image.to_vec()))
}

/// 标准 zlib（RFC 1950）压缩，级别 9，与参考主机的 `zlib.compress(data, 9)` 一致。
fn zlib_compress(data: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(data).context("deflate 压缩镜像失败")?;
    encoder.finish().context("deflate 压缩收尾失败")
}

fn new_session() -> u32 {
    // 不引入随机数依赖：纳秒时间 + 进程号 + 栈地址做 CRC32 散列，并避开 0。
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_nanos() as u64).unwrap_or(0);
    let pid = u64::from(std::process::id());
    let stack = &nanos as *const u64 as usize as u64;
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&nanos.to_le_bytes());
    hasher.update(&pid.to_le_bytes());
    hasher.update(&stack.to_le_bytes());
    let session = hasher.finalize();
    if session == 0 {
        1
    } else {
        session
    }
}

/// HELLO 应答的协议版本不受支持（0，或高于 [`MAX_PROTOCOL_VERSION`]）。
///
/// 上层据此把「设备没有 Bootloader」与「协议不兼容」分开：后者属于配置/兼容错误，
/// 不得触发 FEL 自动更新 Bootloader。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolVersionError {
    /// 设备上报的协议版本。
    pub version: u32,
}

impl std::fmt::Display for ProtocolVersionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.version == 0 {
            write!(f, "F101 加载器 HELLO 应答的协议版本为 0，无法识别（不会按旧字段猜测应答）")
        } else {
            write!(
                f,
                "F101 加载器协议版本 {} 高于本工具支持的版本 {MAX_PROTOCOL_VERSION}，请升级 luatos-cli（不会按旧字段猜测应答）",
                self.version
            )
        }
    }
}

impl std::error::Error for ProtocolVersionError {}

/// 握手应答解析：12 字节是版本 1（没有能力字），16 字节是版本 2。
/// 长度不认识时返回 `Ok(None)`（按噪声继续重发），协议版本过高则明确报错。
fn parse_hello(body: &[u8]) -> Result<Option<HelloInfo>> {
    let (version, app_limit, installed_size, capabilities) = match body.len() {
        12 => (read_u32(body, 0), read_u32(body, 4), read_u32(body, 8), 0),
        16 => (read_u32(body, 0), read_u32(body, 4), read_u32(body, 8), read_u32(body, 12)),
        _ => return Ok(None),
    };
    if version == 0 || version > MAX_PROTOCOL_VERSION {
        return Err(ProtocolVersionError { version }.into());
    }
    Ok(Some(HelloInfo {
        protocol_version: version,
        app_limit,
        installed_size,
        capabilities,
    }))
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("用户取消");
    }
    Ok(())
}

fn percent(done: usize, total: usize) -> f32 {
    if total == 0 {
        0.0
    } else {
        (done as f64 * 100.0 / total as f64).min(100.0) as f32
    }
}

fn report(on_progress: &ProgressCallback, partition: &str, percent: f32, message: &str) {
    on_progress(&FlashProgress::info("F101", percent, message).with_region(partition));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use luatos_soc::SocArchive;

    /// 测试分区表：顺序即协议分区 ID，几何与 101 布局一致（16 MiB NOR，6 个分区连成整片）。
    const TEST_PARTITIONS: [(&str, u32, u32, u32); 6] = [
        ("app", 0x020000, 0x380000, PARTITION_FLAG_WRITE | PARTITION_FLAG_APP_IMAGE | PARTITION_FLAG_READ),
        ("script", 0x3A0000, 0x380000, PARTITION_FLAG_WRITE | PARTITION_FLAG_READ),
        ("kv", 0xFF0000, 0x010000, PARTITION_FLAG_WRITE | PARTITION_FLAG_ERASE | PARTITION_FLAG_READ),
        ("littlefs", 0xC20000, 0x3D0000, PARTITION_FLAG_WRITE | PARTITION_FLAG_ERASE | PARTITION_FLAG_READ),
        (
            "bootloader",
            0x000000,
            0x020000,
            PARTITION_FLAG_READ | PARTITION_FLAG_MAINTENANCE | PARTITION_FLAG_BOOT_IMAGE,
        ),
        ("upgrade", 0x720000, 0x500000, PARTITION_FLAG_READ),
    ];
    const FLASH_SIZE: u64 = 0x100_0000;
    const APP_LIMIT: u32 = 0x38_0000;
    /// 假设备的默认能力字：明文 + deflate + 分区 + NORREAD + INFO/RESET + 维护写，DATA 上限 4096。
    const FULL_CAPABILITIES: u32 = CAP_RAW | CAP_DEFLATE | CAP_PARTITION | CAP_NOR_READ | CAP_DEVICE_CONTROL | CAP_MAINTENANCE | (4096 << CAP_DATA_LIMIT_SHIFT);

    fn test_timing() -> UartTiming {
        UartTiming {
            response: Duration::from_millis(5),
            hello_window: Duration::from_millis(200),
            hello_interval: Duration::from_millis(2),
            commit: Duration::from_millis(20),
            poll: Duration::from_millis(1),
        }
    }

    /// 高压缩率数据（应用头 + 大量重复字节的近似）。
    fn compressible(len: usize) -> Vec<u8> {
        (0..len).map(|index| b"F101-app-image-"[index % 15]).collect()
    }

    /// 近似不可压缩的数据（LCG 全字节熵）。
    fn incompressible(len: usize) -> Vec<u8> {
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (state >> 33) as u8
            })
            .collect()
    }

    /// 标准 info.json：只有角色字段，镜像字节数与 SHA-256 由加载时按归档内容现算。
    fn standard_info() -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "chip": {"type": "f101s3"},
            "rom": {"file": "app.img"},
            "script": {"file": "script.bin", "lua": "5.3", "bitw": 64},
            "download": {"bl_addr": "0", "app_addr": "20000", "script_addr": "3A0000"},
            "user": {"log_br": "115200", "type": "soc"},
        })
    }

    /// 最小 ZIP .soc：标准 info.json + partitions.json + 三个角色镜像。
    struct Fixture {
        _file: tempfile::NamedTempFile,
        package: F101Package,
        app: Vec<u8>,
        script: Vec<u8>,
        res: Vec<u8>,
        bootloader: Vec<u8>,
    }

    impl Fixture {
        fn with_app(app: Vec<u8>) -> Self {
            let script = b"script-image-for-f101-uart-test".to_vec();
            let res = b"res-font-image".to_vec();
            let bootloader = b"bootloader-image".to_vec();
            let partitions: serde_json::Map<String, serde_json::Value> = TEST_PARTITIONS
                .iter()
                .map(|(name, offset, size, _)| (name.to_string(), serde_json::json!({"offset": format!("0x{offset:X}"), "size": format!("0x{size:X}")})))
                .collect();
            let layout = serde_json::json!({
                "firmware_type": 101,
                "flash_size": format!("0x{FLASH_SIZE:X}"),
                "erase_size": "0x1000",
                "partitions": partitions,
            });

            let file = tempfile::NamedTempFile::new().unwrap();
            let mut writer = zip::ZipWriter::new(file.reopen().unwrap());
            let options = zip::write::SimpleFileOptions::default();
            for (name, data) in [
                ("info.json", serde_json::to_vec(&standard_info()).unwrap()),
                (luatos_soc::F101_PARTITIONS_FILE, serde_json::to_vec(&layout).unwrap()),
                ("bootloader.bin", bootloader.clone()),
                ("app.img", app.clone()),
                ("script.bin", script.clone()),
            ] {
                writer.start_file(name, options).unwrap();
                writer.write_all(&data).unwrap();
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

        fn with_bootloader(bootloader: Vec<u8>) -> Self {
            let app = compressible(8192);
            let script = b"script-image-for-f101-uart-test".to_vec();
            let res = b"res-font-image".to_vec();
            let partitions: serde_json::Map<String, serde_json::Value> = TEST_PARTITIONS
                .iter()
                .map(|(name, offset, size, _)| (name.to_string(), serde_json::json!({"offset": format!("0x{offset:X}"), "size": format!("0x{size:X}")})))
                .collect();
            let layout = serde_json::json!({
                "firmware_type": 101,
                "flash_size": format!("0x{FLASH_SIZE:X}"),
                "erase_size": "0x1000",
                "partitions": partitions,
            });

            let file = tempfile::NamedTempFile::new().unwrap();
            let mut writer = zip::ZipWriter::new(file.reopen().unwrap());
            let options = zip::write::SimpleFileOptions::default();
            for (name, data) in [
                ("info.json", serde_json::to_vec(&standard_info()).unwrap()),
                (luatos_soc::F101_PARTITIONS_FILE, serde_json::to_vec(&layout).unwrap()),
                ("bootloader.bin", bootloader.clone()),
                ("app.img", app.clone()),
                ("script.bin", script.clone()),
            ] {
                writer.start_file(name, options).unwrap();
                writer.write_all(&data).unwrap();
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

        fn new() -> Self {
            Self::with_app(compressible(8192))
        }
    }

    /// 假加载器：按协议解析请求并生成应答，可注入丢包、BUSY 进度和文本日志。
    struct FakeLoader {
        version: u32,
        app_limit: u32,
        installed_size: u32,
        capabilities: u32,
        partitions: Vec<(u32, u32, u32)>,
        /// 记录每次写入的完整线路字节。
        writes: Vec<Vec<u8>>,
        /// 解码后的请求：(命令, 序号, 载荷)。
        requests: Vec<(u8, u32, Vec<u8>)>,
        inbound: VecDeque<u8>,
        read_chunk: usize,
        baud: u32,
        set_baud_calls: Vec<u32>,
        drop_hello: usize,
        drop_data: usize,
        drop_commit: bool,
        drop_erase: bool,
        drop_reset: bool,
        commit_busy: Vec<u32>,
        erase_busy: Vec<u32>,
        erase_bytes: Option<u32>,
        /// 收到的镜像/压缩流。
        transfer: Vec<u8>,
        /// 最近一次 BEGIN 的 (image_size, crc, packed_size, codec, partition_id)。
        begin: Option<(u32, u32, u32, u32, u32)>,
        /// 主机侧拒绝这个速率（模拟不支持的目标波特率）。
        reject_baud: Option<u32>,
        committed: usize,
        maintained: Vec<u32>,
        resets: usize,
        /// RTS 复位脉冲的脉宽记录（与设备 `RESET` 的 `resets` 分开计数）。
        rts_pulses: Vec<Duration>,
        /// 每次 RTS pulse 时主机侧所处的速率（验证「先恢复 115200 再 pulse」）。
        rts_bauds: Vec<u32>,
    }

    impl FakeLoader {
        fn new() -> Self {
            Self {
                version: 2,
                app_limit: APP_LIMIT,
                installed_size: 0,
                capabilities: FULL_CAPABILITIES,
                partitions: TEST_PARTITIONS.iter().map(|(_, offset, size, flags)| (*offset, *size, *flags)).collect(),
                writes: Vec::new(),
                requests: Vec::new(),
                inbound: VecDeque::new(),
                read_chunk: 4096,
                baud: DEFAULT_BAUD,
                set_baud_calls: Vec::new(),
                drop_hello: 0,
                drop_data: 0,
                drop_commit: false,
                drop_erase: false,
                drop_reset: false,
                commit_busy: Vec::new(),
                erase_busy: Vec::new(),
                erase_bytes: None,
                transfer: Vec::new(),
                begin: None,
                reject_baud: None,
                committed: 0,
                maintained: Vec::new(),
                resets: 0,
                rts_pulses: Vec::new(),
                rts_bauds: Vec::new(),
            }
        }

        fn requests_of(&self, command: u8) -> impl Iterator<Item = &(u8, u32, Vec<u8>)> {
            self.requests.iter().filter(move |(received, ..)| *received == command)
        }

        fn count(&self, command: u8) -> usize {
            self.requests_of(command).count()
        }

        fn inject(&mut self, bytes: &[u8]) {
            self.inbound.extend(bytes.iter().copied());
        }

        fn reply(&mut self, command: u8, session: u32, sequence: u32, payload: &[u8]) {
            let wire = encode_frame(command | 0x80, session, sequence, payload).unwrap();
            self.inject(&wire);
        }

        fn reply_status(&mut self, command: u8, session: u32, sequence: u32, status: LoaderStatus) {
            self.reply(command, session, sequence, &[status.code()]);
        }

        fn handle(&mut self, frame: Frame) {
            let Frame {
                command,
                session,
                sequence,
                payload,
            } = frame;
            self.requests.push((command, sequence, payload.clone()));
            match command {
                CMD_HELLO => {
                    if self.drop_hello > 0 {
                        self.drop_hello -= 1;
                        return;
                    }
                    let mut body = vec![LoaderStatus::Ok.code()];
                    body.extend_from_slice(&self.version.to_le_bytes());
                    body.extend_from_slice(&self.app_limit.to_le_bytes());
                    body.extend_from_slice(&self.installed_size.to_le_bytes());
                    if self.version >= 2 {
                        body.extend_from_slice(&self.capabilities.to_le_bytes());
                    }
                    self.reply(CMD_HELLO, session, sequence, &body);
                }
                CMD_BAUD => {
                    self.baud = read_u32(&payload, 0);
                    let mut body = vec![LoaderStatus::Ok.code()];
                    body.extend_from_slice(&payload);
                    self.reply(CMD_BAUD, session, sequence, &body);
                }
                CMD_STATUS => {
                    let mut body = vec![LoaderStatus::Ok.code()];
                    body.extend_from_slice(&[0u8; 20]);
                    self.reply(CMD_STATUS, session, sequence, &body);
                }
                CMD_PARTINFO => {
                    let mut body = vec![LoaderStatus::Ok.code()];
                    body.extend_from_slice(&(self.partitions.len() as u32).to_le_bytes());
                    for (offset, size, flags) in &self.partitions {
                        body.extend_from_slice(&offset.to_le_bytes());
                        body.extend_from_slice(&size.to_le_bytes());
                        body.extend_from_slice(&flags.to_le_bytes());
                    }
                    self.reply(CMD_PARTINFO, session, sequence, &body);
                }
                CMD_MAINTAIN => {
                    self.maintained.push(read_u32(&payload, 0));
                    let mut body = vec![LoaderStatus::Ok.code()];
                    body.extend_from_slice(&payload);
                    self.reply(CMD_MAINTAIN, session, sequence, &body);
                }
                CMD_BEGIN => {
                    self.transfer.clear();
                    // 三种 BEGIN：8 字节 app 明文、16 字节 app deflate（多 packed/codec）、
                    // 20 字节分区形式（再多分区 ID）。缺省字段按「未压缩、app」补齐。
                    let (packed_size, codec, partition_id) = match payload.len() {
                        8 => (read_u32(&payload, 0), Codec::Raw.code(), PARTITION_APP),
                        16 => (read_u32(&payload, 8), read_u32(&payload, 12), PARTITION_APP),
                        20 => (read_u32(&payload, 8), read_u32(&payload, 12), read_u32(&payload, 16)),
                        other => panic!("BEGIN 载荷长度 {other} 不是 8/16/20 字节"),
                    };
                    self.begin = Some((read_u32(&payload, 0), read_u32(&payload, 4), packed_size, codec, partition_id));
                    let mut body = vec![LoaderStatus::Ok.code()];
                    body.extend_from_slice(&0u32.to_le_bytes());
                    self.reply(CMD_BEGIN, session, sequence, &body);
                }
                CMD_DATA => {
                    if self.drop_data > 0 {
                        self.drop_data -= 1;
                        return;
                    }
                    let offset = read_u32(&payload, 0) as usize;
                    let chunk = &payload[4..];
                    let expected = self.transfer.len();
                    if offset == expected {
                        self.transfer.extend_from_slice(chunk);
                    } else if offset + chunk.len() == expected && &self.transfer[offset..] == chunk {
                        // 同序号同内容的重复帧：返回上一结果，不重复推进。
                    } else {
                        self.reply_status(CMD_DATA, session, sequence, LoaderStatus::BadSequence);
                        return;
                    }
                    let mut body = vec![LoaderStatus::Ok.code()];
                    body.extend_from_slice(&(self.transfer.len() as u32).to_le_bytes());
                    self.reply(CMD_DATA, session, sequence, &body);
                }
                CMD_COMMIT => {
                    self.committed += 1;
                    if self.drop_commit {
                        return;
                    }
                    for progress in std::mem::take(&mut self.commit_busy) {
                        let mut body = vec![LoaderStatus::Busy.code()];
                        body.extend_from_slice(&progress.to_le_bytes());
                        self.reply(CMD_COMMIT, session, sequence, &body);
                    }
                    let mut body = vec![LoaderStatus::Ok.code()];
                    body.extend_from_slice(&(self.transfer.len() as u32).to_le_bytes());
                    self.reply(CMD_COMMIT, session, sequence, &body);
                }
                CMD_ERASE => {
                    if self.drop_erase {
                        return;
                    }
                    let id = read_u32(&payload, 0) as usize;
                    for progress in std::mem::take(&mut self.erase_busy) {
                        let mut body = vec![LoaderStatus::Busy.code()];
                        body.extend_from_slice(&progress.to_le_bytes());
                        self.reply(CMD_ERASE, session, sequence, &body);
                    }
                    let size = self.erase_bytes.unwrap_or(self.partitions[id].1);
                    let mut body = vec![LoaderStatus::Ok.code()];
                    body.extend_from_slice(&size.to_le_bytes());
                    self.reply(CMD_ERASE, session, sequence, &body);
                }
                CMD_RESET => {
                    self.resets += 1;
                    if self.drop_reset {
                        return;
                    }
                    self.reply_status(CMD_RESET, session, sequence, LoaderStatus::Ok);
                }
                _ => self.reply_status(command, session, sequence, LoaderStatus::Unsupported),
            }
        }
    }

    impl UartLink for FakeLoader {
        fn write_all(&mut self, data: &[u8]) -> Result<()> {
            self.writes.push(data.to_vec());
            let frame = decode_frame(data).expect("主机发出的帧必须合法");
            self.handle(frame);
            Ok(())
        }

        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            let count = self.read_chunk.min(buf.len()).min(self.inbound.len());
            for slot in buf.iter_mut().take(count) {
                *slot = self.inbound.pop_front().unwrap();
            }
            Ok(count)
        }

        fn set_baud(&mut self, baud: u32) -> Result<()> {
            self.set_baud_calls.push(baud);
            if self.reject_baud == Some(baud) {
                bail!("模拟：主机串口不支持 {baud}");
            }
            self.baud = baud;
            Ok(())
        }

        fn flush(&mut self) -> Result<()> {
            Ok(())
        }

        fn rts_reset(&mut self, pulse: Duration) -> Result<()> {
            self.rts_pulses.push(pulse);
            self.rts_bauds.push(self.baud);
            Ok(())
        }
    }

    fn loader_with(fake: FakeLoader) -> UartLoader<FakeLoader> {
        UartLoader::with_timing(fake, test_timing())
    }

    fn loader_with_baud(fake: FakeLoader, baud: u32) -> UartLoader<FakeLoader> {
        UartLoader::with_timing_baud(fake, baud, test_timing())
    }

    fn collect_progress() -> (ProgressCallback, Arc<Mutex<Vec<FlashProgress>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        (Box::new(move |progress: &FlashProgress| sink.lock().unwrap().push(progress.clone())), log)
    }

    fn no_cancel() -> AtomicBool {
        AtomicBool::new(false)
    }

    // ─── 固定向量与帧格式 ───

    /// SDK 文档的 HELLO 固定向量（会话 0x12345678，序号 0），逐字节一致。
    #[test]
    fn hello_frame_matches_sdk_vector() {
        let wire = encode_frame(CMD_HELLO, 0x1234_5678, 0, &[]).unwrap();
        assert_eq!(
            wire,
            [0x00, 0x03, 0x01, 0x01, 0x01, 0x05, 0x78, 0x56, 0x34, 0x12, 0x01, 0x01, 0x01, 0x05, 0x31, 0x82, 0x85, 0x9B, 0x00]
        );
        assert_eq!(
            decode_frame(&wire).unwrap(),
            Frame {
                command: CMD_HELLO,
                session: 0x1234_5678,
                sequence: 0,
                payload: Vec::new(),
            }
        );
    }

    /// SDK 文档的 BAUD 2000000 固定向量（会话 0x12345678，序号 1）。
    #[test]
    fn baud_frame_matches_sdk_vector() {
        let wire = encode_frame(CMD_BAUD, 0x1234_5678, 1, &2_000_000u32.to_le_bytes()).unwrap();
        assert_eq!(
            wire,
            [0x00, 0x04, 0x01, 0x07, 0x04, 0x06, 0x78, 0x56, 0x34, 0x12, 0x01, 0x01, 0x01, 0x04, 0x80, 0x84, 0x1E, 0x05, 0x3B, 0xC8, 0x93, 0x82, 0x00]
        );
        assert_eq!(decode_frame(&wire).unwrap().payload, 2_000_000u32.to_le_bytes().to_vec());
    }

    #[test]
    fn cobs_round_trips_zero_and_255_byte_blocks() {
        let cases = [
            Vec::new(),
            vec![0u8],
            vec![0u8, 0, 0],
            (0..=255u8).collect::<Vec<_>>(),
            vec![7u8; 254],
            vec![7u8; 255],
            vec![7u8; 509],
            vec![0u8; 600],
            (0..600).map(|index| (index % 256) as u8).collect::<Vec<_>>(),
        ];
        for data in cases {
            let wire = cobs_encode(&data);
            assert!(!wire.contains(&0), "COBS 输出不能含 0 字节: {:?}", &data[..data.len().min(8)]);
            assert_eq!(cobs_decode(&wire).unwrap(), data);
        }
        assert_eq!(cobs_encode(&[0u8]), vec![1u8, 1]);
        assert_eq!(cobs_encode(&[0u8, 1, 0]), vec![1u8, 2, 1, 1]);
    }

    #[test]
    fn cobs_decode_rejects_invalid_frames() {
        assert!(cobs_decode(&[0]).unwrap_err().to_string().contains("0 码字"));
        assert!(cobs_decode(&[5, 1]).unwrap_err().to_string().contains("长度不足"));
    }

    #[test]
    fn frame_rejects_bad_crc_bad_length_and_text_noise() {
        let mut wire = encode_frame(CMD_HELLO, 0x1234_5678, 0, &[]).unwrap();
        // 篡改最后一个 CRC 字节。
        let last = wire.len() - 2;
        wire[last] ^= 0xff;
        let err = decode_frame(&wire).unwrap_err().to_string();
        assert!(err.contains("CRC32"), "{err}");

        // 长度字段声明 8 字节载荷，实际没有。
        let mut body = vec![FRAME_VERSION, CMD_HELLO];
        body.extend_from_slice(&8u16.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        let mut wire = vec![0u8];
        wire.extend_from_slice(&cobs_encode(&body));
        wire.push(0);
        assert!(decode_frame(&wire).unwrap_err().to_string().contains("长度"));

        // 文本噪声不是合法帧。
        let err = decode_frame(b"F101 loader boot\r\n").unwrap_err().to_string();
        assert!(!err.is_empty());

        // 空帧。
        assert!(decode_frame(&[0, 0, 0]).unwrap_err().to_string().contains("空帧"));
    }

    #[test]
    fn frame_rejects_wrong_version_and_oversized_payload() {
        let body = vec![2u8, CMD_HELLO, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let crc = crc32fast::hash(&body);
        let mut data = body.clone();
        data.extend_from_slice(&crc.to_le_bytes());
        let mut wire = vec![0u8];
        wire.extend_from_slice(&cobs_encode(&data));
        wire.push(0);
        assert!(decode_frame(&wire).unwrap_err().to_string().contains("帧格式版本"));
        assert!(encode_frame(CMD_DATA, 1, 1, &vec![0u8; MAX_PAYLOAD + 1]).unwrap_err().to_string().contains("超过协议上限"));
    }

    fn large_reply_wire(session: u32, sequence: u32, payload: &[u8]) -> Vec<u8> {
        encode_frame(CMD_ERASE | 0x80, session, sequence, payload).unwrap()
    }

    /// 4096 字节应答在 17 字节一次的读取下也能完整拼装。
    #[test]
    fn large_reply_is_assembled_across_small_reads() {
        let session = 0x00AB_CDEF;
        let payload = {
            let mut body = vec![LoaderStatus::Ok.code()];
            body.extend((0..4096).map(|index| (index % 251) as u8));
            body
        };
        let mut fake = FakeLoader::new();
        fake.read_chunk = 17;
        fake.inject(&large_reply_wire(session, 3, &payload));
        let mut loader = loader_with(fake);
        loader.session = session;
        let reply = loader.read_reply(CMD_ERASE, 3, Instant::now() + Duration::from_millis(300)).unwrap().expect("应读到应答");
        assert_eq!(reply.0, LoaderStatus::Ok);
        assert_eq!(reply.1.len(), 4096);
        assert_eq!(reply.1, payload[1..]);
    }

    // ─── 握手与切速 ───

    #[test]
    fn hello_reports_capabilities_and_skips_noise() {
        let mut fake = FakeLoader::new();
        fake.inject(b"F101 loader booting...\r\n");
        // 其它会话的应答必须被忽略。
        fake.reply(CMD_HELLO, 0x1111_2222, 0, &[0u8; 16]);
        fake.installed_size = 0x20_0000;
        let mut loader = loader_with(fake);
        let info = loader.hello().expect("握手成功");
        assert_eq!(
            info,
            HelloInfo {
                protocol_version: 2,
                app_limit: APP_LIMIT,
                installed_size: 0x20_0000,
                capabilities: FULL_CAPABILITIES,
            }
        );
        assert_eq!(info.data_limit(), 4096);
        assert!(info.supports(CAP_DEFLATE));
        assert_eq!(loader.hello_info(), Some(info));
        assert!(String::from_utf8_lossy(loader.console()).contains("F101 loader booting"));
    }

    #[test]
    fn hello_accepts_version_1_without_capabilities() {
        let mut fake = FakeLoader::new();
        fake.version = 1;
        fake.capabilities = 0;
        let mut loader = loader_with(fake);
        let info = loader.hello().unwrap();
        assert_eq!(info.protocol_version, 1);
        assert_eq!(info.capabilities, 0);
        assert_eq!(info.data_limit(), SLOW_FRAME);
    }

    #[test]
    fn hello_rejects_newer_protocol_version() {
        let mut fake = FakeLoader::new();
        fake.version = 3;
        let mut loader = loader_with(fake);
        let err = loader.hello().unwrap_err();
        // 上层靠这个类型把「协议不兼容」与「没有 Bootloader」分开，不得退化成文本匹配。
        assert!(
            err.downcast_ref::<ProtocolVersionError>().is_some_and(|error| error.version == 3),
            "必须是可分类的协议版本错误: {err:#}"
        );
        let err = format!("{err:#}");
        assert!(err.contains("高于本工具支持的版本 2"), "{err}");
    }

    /// 握手丢包时按同一序号、同一内容重发，直到窗口关闭。
    #[test]
    fn hello_retries_identical_frames() {
        let mut fake = FakeLoader::new();
        fake.drop_hello = 3;
        let mut loader = loader_with(fake);
        loader.hello().expect("第四次握手应当成功");
        assert_eq!(loader.link().count(CMD_HELLO), 4);
        let writes = &loader.link().writes;
        assert!(writes.len() >= 4);
        assert!(writes[..4].windows(2).all(|pair| pair[0] == pair[1]), "重发必须逐字节相同");
        assert!(loader.link().requests_of(CMD_HELLO).all(|(_, sequence, _)| *sequence == 0));
    }

    #[test]
    fn hello_times_out_without_loader() {
        let mut fake = FakeLoader::new();
        fake.drop_hello = usize::MAX;
        let mut loader = loader_with(fake);
        let err = format!("{:#}", loader.hello().unwrap_err());
        assert!(err.contains("未收到 F101 串口加载器的 HELLO 应答"), "{err}");
    }

    #[test]
    fn select_baud_switches_link_and_confirms_status() {
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        loader.select_baud(MID_BAUD).expect("切速成功");
        assert_eq!(loader.current_baud(), MID_BAUD);
        // 预检（切过去再切回）之后才真正切速。
        assert_eq!(loader.link().set_baud_calls, vec![MID_BAUD, DEFAULT_BAUD, MID_BAUD]);
        let baud = loader.link().requests_of(CMD_BAUD).next().expect("必须发送 BAUD");
        assert_eq!(baud.1, 1, "HELLO 之后第一条普通命令序号为 1");
        assert_eq!(baud.2, MID_BAUD.to_le_bytes().to_vec());
        let status = loader.link().requests_of(CMD_STATUS).next().expect("切速后必须 STATUS 确认");
        assert_eq!(status.1, 1, "STATUS 不推进序号");

        let err = format!("{:#}", loader.select_baud(DEFAULT_BAUD).unwrap_err());
        assert!(err.contains("不接受用 BAUD 命令切回 115200"), "{err}");
        let err = format!("{:#}", loader.select_baud(9600).unwrap_err());
        assert!(err.contains("不支持的 F101 串口速率"), "{err}");

        loader.restore_default_baud().expect("切回 115200");
        assert_eq!(loader.current_baud(), DEFAULT_BAUD);
        assert_eq!(loader.link().set_baud_calls, vec![MID_BAUD, DEFAULT_BAUD, MID_BAUD, DEFAULT_BAUD]);
    }

    /// 新 Bootloader 以 6 Mbaud 握手：预检切回的是 6 Mbaud，复位后也回到 6 Mbaud，
    /// 而且不能再把 BAUD 切回 115200。
    #[test]
    fn select_baud_uses_the_configured_handshake_baud_as_base() {
        let mut loader = loader_with_baud(FakeLoader::new(), FAST_BAUD);
        loader.hello().unwrap();
        loader.select_baud(MID_BAUD).expect("从 6M 切到 2M");
        assert_eq!(loader.current_baud(), MID_BAUD);
        assert_eq!(loader.link().set_baud_calls, vec![MID_BAUD, FAST_BAUD, MID_BAUD]);

        let err = format!("{:#}", loader.select_baud(DEFAULT_BAUD).unwrap_err());
        assert!(err.contains("不接受用 BAUD 命令切回 115200"), "{err}");

        loader.restore_default_baud().expect("切回握手速率");
        assert_eq!(loader.current_baud(), FAST_BAUD);
        assert_eq!(loader.link().set_baud_calls, vec![MID_BAUD, FAST_BAUD, MID_BAUD, FAST_BAUD]);
    }

    /// 主机不支持目标速率时必须在发 BAUD 之前失败：设备不能先切速。
    #[test]
    fn select_baud_precheck_failure_sends_no_baud_frame() {
        let mut fake = FakeLoader::new();
        fake.reject_baud = Some(FAST_BAUD);
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let err = format!("{:#}", loader.select_baud(FAST_BAUD).unwrap_err());
        assert!(err.contains("预检"), "{err}");
        assert!(err.contains("6000000"), "{err}");
        assert_eq!(loader.current_baud(), DEFAULT_BAUD, "失败后主机仍停在 115200");
        assert_eq!(loader.link().count(CMD_BAUD), 0, "预检失败时不得发送 BAUD 帧");
        assert_eq!(loader.link().set_baud_calls, vec![FAST_BAUD], "只尝试了预检");
        assert_eq!(loader.link().count(CMD_STATUS), 0, "没有切速就不该有 STATUS 确认");
    }

    #[test]
    fn probe_handshakes_and_selects_baud() {
        let mut loader = loader_with(FakeLoader::new());
        let info = loader.probe(LOW_BAUD).unwrap();
        assert_eq!(info.protocol_version, 2);
        assert_eq!(loader.current_baud(), LOW_BAUD);
    }

    // ─── 分区写 ───

    #[test]
    fn write_app_transfers_commits_and_reports() {
        // 明文镜像（不可压缩），便于逐帧核对偏移与帧长。
        let fixture = Fixture::with_app(incompressible(8192));
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let (on_progress, log) = collect_progress();
        let report = loader
            .write_partition(&fixture.package, "app", &fixture.app, &on_progress, &no_cancel())
            .expect("写 app 成功");

        assert_eq!(report.partition, "app");
        assert_eq!(report.partition_id, PARTITION_APP);
        assert_eq!(report.image_size, fixture.app.len() as u32);
        assert_eq!(report.image_crc32, crc32fast::hash(&fixture.app));
        assert_eq!(report.codec, Codec::Raw);
        assert_eq!(report.frame_bytes, SLOW_FRAME);
        assert!(report.nor_readback_verified);

        let (size, crc, packed, codec, id) = loader.link().begin.expect("必须发送 BEGIN");
        assert_eq!(
            (size, crc, packed, codec, id),
            (fixture.app.len() as u32, report.image_crc32, packed, Codec::Raw.code(), PARTITION_APP)
        );
        assert_eq!(loader.link().transfer, fixture.app);
        let begin = loader.link().requests_of(CMD_BEGIN).next().expect("必须发送 BEGIN");
        assert_eq!(begin.2.len(), 8, "app 明文 BEGIN 必须与参考主机一致，仅含长度和 CRC");
        assert_eq!(loader.link().committed, 1, "COMMIT 只发一次");

        let data: Vec<&(u8, u32, Vec<u8>)> = loader.link().requests_of(CMD_DATA).collect();
        assert_eq!(data.len(), 8, "8192 字节按 1024 字节帧分 8 块");
        assert!(data.iter().all(|(_, _, payload)| payload.len() == 4 + SLOW_FRAME));
        let offsets: Vec<u32> = data.iter().map(|(_, _, payload)| read_u32(payload, 0)).collect();
        assert_eq!(offsets, vec![0, 1024, 2048, 3072, 4096, 5120, 6144, 7168]);

        let progress = log.lock().unwrap();
        assert!(progress.iter().all(|entry| entry.region.as_deref() == Some("app")));
        assert!(progress.windows(2).all(|pair| pair[0].percent <= pair[1].percent), "进度必须单调");
        assert_eq!(progress.last().unwrap().percent, 100.0);
        assert!(progress.iter().any(|entry| entry.message.contains("整区读回核对")));
    }

    /// 丢一个 DATA 应答：重发同序号同内容的一帧，接收偏移只前进一次。
    #[test]
    fn data_reply_loss_resends_same_frame_without_advancing() {
        // 明文镜像：8192 字节按 1024 字节帧正好 8 块，便于核对偏移。
        let fixture = Fixture::with_app(incompressible(8192));
        let mut fake = FakeLoader::new();
        fake.drop_data = 1;
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        loader
            .write_partition(&fixture.package, "app", &fixture.app, &on_progress, &no_cancel())
            .expect("丢一帧后重发应当成功");

        let data: Vec<&(u8, u32, Vec<u8>)> = loader.link().requests_of(CMD_DATA).collect();
        assert_eq!(data.len(), 9, "8 帧 + 1 次重发");
        assert_eq!(data[0], data[1], "重发必须同序号同内容");
        assert_eq!(read_u32(&data[1].2, 0), 0);
        assert_eq!(read_u32(&data[2].2, 0), 1024, "重发不推进偏移");
        assert_eq!(loader.link().transfer, fixture.app);
    }

    /// COMMIT 不自动重发：应答丢失后直接报超时，设备只收到一次 COMMIT。
    #[test]
    fn commit_is_not_retransmitted() {
        let fixture = Fixture::new();
        let mut fake = FakeLoader::new();
        fake.drop_commit = true;
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        let err = format!(
            "{:#}",
            loader.write_partition(&fixture.package, "app", &fixture.app, &on_progress, &no_cancel()).unwrap_err()
        );
        assert!(err.contains("COMMIT"), "{err}");
        assert!(err.contains("超时"), "{err}");
        assert_eq!(loader.link().committed, 1, "COMMIT 不得自动重发");
    }

    /// COMMIT 的 BUSY 帧重置等待窗口并报告进度，成功后才返回。
    #[test]
    fn commit_busy_resets_wait_and_reports_progress() {
        let fixture = Fixture::new();
        let mut fake = FakeLoader::new();
        fake.commit_busy = vec![0, 2048, 4096, 8192];
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let (on_progress, log) = collect_progress();
        loader
            .write_partition(&fixture.package, "app", &fixture.app, &on_progress, &no_cancel())
            .expect("BUSY 后应当继续等待");
        assert_eq!(loader.link().committed, 1);
        let progress = log.lock().unwrap();
        assert!(progress.iter().any(|entry| entry.message.contains("擦写并读回 app 4096/8192")), "应报告设备进度");
        assert_eq!(progress.last().unwrap().percent, 100.0);
    }

    #[test]
    fn write_script_uses_partition_id_and_fast_frames() {
        let fixture = Fixture::new();
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        loader.select_baud(MID_BAUD).unwrap();
        let (on_progress, _log) = collect_progress();
        let report = loader
            .write_partition(&fixture.package, "script", &fixture.script, &on_progress, &no_cancel())
            .expect("写 script 成功");
        assert_eq!(report.partition_id, PARTITION_SCRIPT);
        assert_eq!(report.frame_bytes, FAST_FRAME);
        assert_eq!(loader.link().begin.unwrap().4, PARTITION_SCRIPT);
        assert_eq!(loader.link().transfer, fixture.script);
    }

    #[test]
    fn write_rejects_forbidden_partitions_before_any_frame() {
        let fixture = Fixture::new();
        // 按分区核对各自的稳定片段：文案串到另一个分区（例如写 upgrade 却提示 bootloader 入口）要能被发现。
        for (partition, expected) in [("bootloader", "write_bootloader_maintenance"), ("upgrade", "只读")] {
            let other = if partition == "bootloader" { "只读" } else { "write_bootloader_maintenance" };
            let image = if partition == "bootloader" { fixture.bootloader.clone() } else { vec![0u8; 16] };
            let mut loader = loader_with(FakeLoader::new());
            loader.hello().unwrap();
            let (on_progress, _log) = collect_progress();
            let before = loader.link().requests.len();
            let err = format!("{:#}", loader.write_partition(&fixture.package, partition, &image, &on_progress, &no_cancel()).unwrap_err());
            assert!(err.contains(expected), "{partition} 必须给出专属提示：{err}");
            assert!(!err.contains(other), "{partition} 的提示不得串到另一个分区：{err}");
            assert_eq!(loader.link().requests.len(), before, "{partition} 被拒绝时不得再发命令");
        }
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        assert!(format!(
            "{:#}",
            loader.write_partition(&fixture.package, "font", &fixture.res, &on_progress, &no_cancel()).unwrap_err()
        )
        .contains("未知的 F101 分区名"));
    }

    #[test]
    fn write_requires_partition_capability() {
        let fixture = Fixture::new();
        // 缺少 bit2：普通分区写直接失败，不发任何命令。
        let mut fake = FakeLoader::new();
        fake.capabilities = CAP_RAW | CAP_DEFLATE;
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        let err = format!(
            "{:#}",
            loader.write_partition(&fixture.package, "script", &fixture.script, &on_progress, &no_cancel()).unwrap_err()
        );
        assert!(err.contains("不支持分区写入"), "{err}");
        assert_eq!(loader.link().count(CMD_PARTINFO), 0, "能力不足时不得访问分区表");

        // 有 bit2 但缺 deflate/NORREAD：普通分区写仍可进行。
        let mut fake = FakeLoader::new();
        fake.capabilities = CAP_RAW | CAP_PARTITION | (4096 << CAP_DATA_LIMIT_SHIFT);
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        loader
            .write_partition(&fixture.package, "script", &fixture.script, &on_progress, &no_cancel())
            .expect("缺少 deflate/NORREAD 不应阻止普通分区写");
    }

    #[test]
    fn write_rejects_partinfo_geometry_mismatch() {
        let fixture = Fixture::new();
        let mut fake = FakeLoader::new();
        fake.partitions[PARTITION_APP as usize] = (0x020000, 0x30_0000, PARTITION_FLAG_WRITE);
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        let err = format!(
            "{:#}",
            loader.write_partition(&fixture.package, "app", &fixture.app, &on_progress, &no_cancel()).unwrap_err()
        );
        assert!(err.contains("与固件包"), "{err}");
        assert!(err.contains("不一致"), "{err}");
        assert_eq!(loader.link().count(CMD_BEGIN), 0, "几何不一致时不得开始传输");
    }

    #[test]
    fn write_rejects_invalid_images() {
        let fixture = Fixture::new();
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();

        let mut corrupted = fixture.app.clone();
        corrupted[9] ^= 0xff;
        let err = format!("{:#}", loader.write_partition(&fixture.package, "app", &corrupted, &on_progress, &no_cancel()).unwrap_err());
        assert!(err.contains("SHA-256"), "{err}");

        let err = format!("{:#}", loader.write_partition(&fixture.package, "app", &[], &on_progress, &no_cancel()).unwrap_err());
        assert!(err.contains("为空"), "{err}");

        let oversized = vec![0u8; APP_LIMIT as usize + 1];
        let err = format!("{:#}", loader.write_partition(&fixture.package, "app", &oversized, &on_progress, &no_cancel()).unwrap_err());
        assert!(err.contains("超出分区"), "{err}");
        assert_eq!(loader.link().count(CMD_BEGIN), 0);
    }

    #[test]
    fn write_enforces_app_limit() {
        let fixture = Fixture::new();
        let mut fake = FakeLoader::new();
        fake.app_limit = 4096;
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        let err = format!(
            "{:#}",
            loader.write_partition(&fixture.package, "app", &fixture.app, &on_progress, &no_cancel()).unwrap_err()
        );
        assert!(err.contains("app_limit"), "{err}");
        assert_eq!(loader.link().count(CMD_BEGIN), 0);
    }

    #[test]
    fn data_frame_size_follows_baud_and_device_limit() {
        // 115200 固定 1024，即使设备声明 4096；用明文镜像保证每块都是满帧。
        let fixture = Fixture::with_app(incompressible(8192));
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        loader.write_partition(&fixture.package, "app", &fixture.app, &on_progress, &no_cancel()).unwrap();
        let sizes: Vec<usize> = loader.link().requests_of(CMD_DATA).map(|(_, _, payload)| payload.len() - 4).collect();
        assert_eq!(sizes, vec![SLOW_FRAME; 8]);

        // 高速档取 min(4096, 设备上限)：设备上限 2048 时用 2048。
        let mut fake = FakeLoader::new();
        fake.capabilities = (FULL_CAPABILITIES & !(0xffff << CAP_DATA_LIMIT_SHIFT)) | (2048 << CAP_DATA_LIMIT_SHIFT);
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        loader.select_baud(MID_BAUD).unwrap();
        loader.write_partition(&fixture.package, "app", &fixture.app, &on_progress, &no_cancel()).unwrap();
        let sizes: Vec<usize> = loader.link().requests_of(CMD_DATA).map(|(_, _, payload)| payload.len() - 4).collect();
        assert_eq!(sizes, vec![2048; 4]);

        // 高速档 + 设备上限 4096：4096 字节帧。
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        loader.select_baud(MID_BAUD).unwrap();
        loader.write_partition(&fixture.package, "app", &fixture.app, &on_progress, &no_cancel()).unwrap();
        let sizes: Vec<usize> = loader.link().requests_of(CMD_DATA).map(|(_, _, payload)| payload.len() - 4).collect();
        assert_eq!(sizes, vec![FAST_FRAME, FAST_FRAME]);

        // 设备没有声明上限（高 16 位为 0）时按 1024 兜底。
        let mut fake = FakeLoader::new();
        fake.capabilities = FULL_CAPABILITIES & !(0xffff << CAP_DATA_LIMIT_SHIFT);
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        loader.select_baud(MID_BAUD).unwrap();
        loader.write_partition(&fixture.package, "app", &fixture.app, &on_progress, &no_cancel()).unwrap();
        assert!(loader.link().requests_of(CMD_DATA).all(|(_, _, payload)| payload.len() == 4 + SLOW_FRAME));
    }

    /// 自定义镜像只允许 script/kv/littlefs：不核对包内 SHA-256，但仍然受分区容量约束。
    #[test]
    fn write_custom_partition_skips_package_hash_but_rejects_other_partitions() {
        let fixture = Fixture::new();
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();

        // 与包内 script 镜像等长但内容不同的自定义镜像：包内路径按 SHA-256 拒绝。
        let mut custom = fixture.script.clone();
        custom[0] ^= 0xff;
        let err = format!("{:#}", loader.write_partition(&fixture.package, "script", &custom, &on_progress, &no_cancel()).unwrap_err());
        assert!(err.contains("SHA-256"), "包内镜像路径仍要核对哈希：{err}");
        let report = loader
            .write_custom_partition(&fixture.package, "script", &custom, &on_progress, &no_cancel())
            .expect("自定义 script");
        assert_eq!(report.image_size, custom.len() as u32);
        assert_eq!(loader.link().transfer, custom);
        assert_eq!(loader.link().begin.unwrap().4, PARTITION_SCRIPT);

        // littlefs 与 kv 允许自定义完整镜像。
        assert!(loader.write_custom_partition(&fixture.package, "littlefs", &custom, &on_progress, &no_cancel()).is_ok());
        assert!(loader.write_custom_partition(&fixture.package, "kv", &custom, &on_progress, &no_cancel()).is_ok());

        // app/res 的自定义镜像一律拒绝，且不发出任何帧。
        let begins = loader.link().count(CMD_BEGIN);
        for partition in ["app", "res"] {
            let err = format!(
                "{:#}",
                loader.write_custom_partition(&fixture.package, partition, &custom, &on_progress, &no_cancel()).unwrap_err()
            );
            assert!(err.contains("自定义镜像只允许写"), "{err}");
        }
        assert_eq!(loader.link().count(CMD_BEGIN), begins, "拒绝时不得发 BEGIN");

        // 自定义镜像仍然受分区容量约束（这里 littlefs 是 0x3D0000）。
        let oversized = vec![0u8; 0x3D_0001];
        let err = format!(
            "{:#}",
            loader
                .write_custom_partition(&fixture.package, "littlefs", &oversized, &on_progress, &no_cancel())
                .unwrap_err()
        );
        assert!(err.contains("超出分区容量"), "{err}");
    }

    #[test]
    fn deflate_is_used_only_when_supported_and_smaller() {
        // 支持 deflate + 高压缩率镜像：压缩传输，且是标准 zlib 流。
        let fixture = Fixture::new();
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        let report = loader.write_partition(&fixture.package, "app", &fixture.app, &on_progress, &no_cancel()).unwrap();
        assert_eq!(report.codec, Codec::Deflate);
        assert!(report.packed_size < report.image_size);
        let begin = loader.link().begin.unwrap();
        assert_eq!((begin.3, begin.2), (Codec::Deflate.code(), report.packed_size));
        let mut decoded = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::ZlibDecoder::new(loader.link().transfer.as_slice()), &mut decoded).unwrap();
        assert_eq!(decoded, fixture.app, "压缩流必须是标准 zlib");

        // 不支持 deflate：即使能压缩也走明文。
        let mut fake = FakeLoader::new();
        fake.capabilities = FULL_CAPABILITIES & !CAP_DEFLATE;
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let report = loader.write_partition(&fixture.package, "app", &fixture.app, &on_progress, &no_cancel()).unwrap();
        assert_eq!(report.codec, Codec::Raw);

        // 支持 deflate 但压缩后没有更小：仍走明文。
        let fixture = Fixture::with_app(incompressible(8192));
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let report = loader.write_partition(&fixture.package, "app", &fixture.app, &on_progress, &no_cancel()).unwrap();
        assert_eq!(report.codec, Codec::Raw);
        assert_eq!(report.packed_size, report.image_size);
    }

    #[test]
    fn cancel_stops_before_any_frame_and_mid_transfer() {
        let fixture = Fixture::new();
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        let cancel = AtomicBool::new(true);
        let err = format!("{:#}", loader.write_partition(&fixture.package, "app", &fixture.app, &on_progress, &cancel).unwrap_err());
        assert!(err.contains("用户取消"), "{err}");
        assert_eq!(loader.link().requests.len(), 1, "取消后除 HELLO 外不得发命令");

        // 传输到一半取消：进度回调里置位，后续帧和 COMMIT 都不再发送。
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let callback: ProgressCallback = Box::new(move |progress: &FlashProgress| {
            if progress.percent > 10.0 {
                flag.store(true, Ordering::Relaxed);
            }
        });
        let err = format!("{:#}", loader.write_partition(&fixture.package, "app", &fixture.app, &callback, &cancel).unwrap_err());
        assert!(err.contains("用户取消"), "{err}");
        assert_eq!(loader.link().committed, 0, "取消后不得 COMMIT");
        assert!(loader.link().transfer.len() < fixture.app.len());
    }

    // ─── Bootloader 维护写 ───

    /// eGON 引导镜像（8192 字节，`jal x0, 0x40`），能通过主机侧与设备侧校验。
    fn egon_bootloader() -> Vec<u8> {
        const SIZE: usize = 8192;
        let mut image = vec![0u8; SIZE];
        let offset = 0x40u32;
        let instruction = 0x6f | (((offset >> 12) & 0xff) << 12) | (((offset >> 11) & 1) << 20) | (((offset >> 1) & 0x3ff) << 21) | (((offset >> 20) & 1) << 31);
        image[..4].copy_from_slice(&instruction.to_le_bytes());
        image[4..12].copy_from_slice(b"eGON.BT0");
        image[16..20].copy_from_slice(&(SIZE as u32).to_le_bytes());
        let mut sum = 0u32;
        for (index, chunk) in image.as_chunks::<4>().0.iter().enumerate() {
            let word = if index == 3 { 0x5f0a_6c39 } else { u32::from_le_bytes(*chunk) };
            sum = sum.wrapping_add(word);
        }
        image[12..16].copy_from_slice(&sum.to_le_bytes());
        image
    }

    /// 带 eGON bootloader 镜像的夹具（包内 `bootloader.bin` 就是这份镜像）。
    fn bootloader_fixture() -> (Fixture, Vec<u8>) {
        let image = egon_bootloader();
        (Fixture::with_bootloader(image.clone()), image)
    }

    #[test]
    fn write_bootloader_requires_single_maintain_before_begin() {
        let (fixture, image) = bootloader_fixture();
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        let report = loader
            .write_bootloader_maintenance(&fixture.package, &image, &on_progress, &no_cancel())
            .expect("维护写 bootloader 成功");
        assert_eq!(report.partition_id, PARTITION_BOOTLOADER);
        assert!(report.nor_readback_verified);
        assert_eq!(loader.link().maintained, vec![PARTITION_BOOTLOADER]);
        let maintain = loader.link().requests.iter().position(|(command, ..)| *command == CMD_MAINTAIN).unwrap();
        let begin = loader.link().requests.iter().position(|(command, ..)| *command == CMD_BEGIN).unwrap();
        assert!(maintain < begin, "MAINTAIN 必须在 BEGIN 之前");
        assert_eq!(loader.link().count(CMD_MAINTAIN), 1, "一次写入只授权一次");
        assert_eq!(loader.link().begin.unwrap().4, PARTITION_BOOTLOADER, "BEGIN 必须带分区 ID 4");
        assert_eq!((report.image_size, report.image_crc32), (image.len() as u32, crc32fast::hash(&image)));
        assert_eq!(received_image(&loader, report.codec), image, "设备收到的字节必须还原成这份 eGON 镜像");
    }

    /// 设备实际收到的镜像字节：`transfer` 是线路载荷，deflate 时先解压。
    fn received_image(loader: &UartLoader<FakeLoader>, codec: Codec) -> Vec<u8> {
        match codec {
            Codec::Raw => loader.link().transfer.clone(),
            Codec::Deflate => {
                let mut decoded = Vec::new();
                std::io::Read::read_to_end(&mut flate2::read::ZlibDecoder::new(loader.link().transfer.as_slice()), &mut decoded).unwrap();
                decoded
            }
        }
    }

    #[test]
    fn write_bootloader_requires_maintenance_capability() {
        let (fixture, image) = bootloader_fixture();
        let mut fake = FakeLoader::new();
        fake.capabilities = CAP_RAW | CAP_PARTITION | (4096 << CAP_DATA_LIMIT_SHIFT);
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        let err = loader.write_bootloader_maintenance(&fixture.package, &image, &on_progress, &no_cancel()).unwrap_err();
        // 设备侧失败：不得被分类成主机侧拒绝。
        assert!(!host_rejected_typed(&err), "缺能力是设备侧问题：{err:#}");
        let err = format!("{err:#}");
        assert!(err.contains("bootloader 维护写入"), "{err}");
        assert_eq!(loader.link().count(CMD_MAINTAIN), 0);
        assert_eq!(loader.link().count(CMD_BEGIN), 0);
        assert!(!classify_host_rejected(&err), "缺能力是设备侧问题");
    }

    #[test]
    fn write_bootloader_rejects_host_side_problems_without_any_frame() {
        let (fixture, image) = bootloader_fixture();
        let (on_progress, _log) = collect_progress();

        // eGON 结构非法：主机侧拒绝，一帧都不发。
        // 包内装的正是这份坏镜像，字节数/SHA-256 都对得上，只有 eGON 校验能挡住它。
        let mut broken = image.clone();
        broken[4..12].copy_from_slice(b"NOT-EGON");
        let broken_package = Fixture::with_bootloader(broken.clone());
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let before = loader.link().requests.len();
        let err = loader
            .write_bootloader_maintenance(&broken_package.package, &broken, &on_progress, &no_cancel())
            .unwrap_err();
        assert!(host_rejected_typed(&err), "必须是主机侧拒绝类型：{err:#}");
        let text = format!("{err:#}");
        assert!(text.contains("eGON"), "{text}");
        assert!(classify_host_rejected(&text), "必须是主机侧拒绝：{text}");
        assert_eq!(loader.link().requests.len(), before, "主机侧拒绝时不得发命令");

        // 包内 SHA-256 不符：同样是主机侧拒绝。
        let mut tampered = image.clone();
        tampered[100] ^= 0xff;
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let before = loader.link().requests.len();
        let err = loader.write_bootloader_maintenance(&fixture.package, &tampered, &on_progress, &no_cancel()).unwrap_err();
        assert!(host_rejected_typed(&err), "必须是主机侧拒绝类型：{err:#}");
        let text = format!("{err:#}");
        assert!(text.contains("SHA-256"), "{text}");
        assert!(classify_host_rejected(&text));
        assert_eq!(loader.link().requests.len(), before);

        // 空镜像。
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let before = loader.link().requests.len();
        let err = loader.write_bootloader_maintenance(&fixture.package, &[], &on_progress, &no_cancel()).unwrap_err();
        assert!(host_rejected_typed(&err), "空镜像是主机侧拒绝：{err:#}");
        assert!(classify_host_rejected(&format!("{err:#}")));
        assert_eq!(loader.link().requests.len(), before, "主机侧拒绝时不得发命令");
    }

    /// 上层降级判据：错误链里带 `HostRejected`（`error.chain().any(downcast_ref)`）。
    fn host_rejected_typed(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| cause.downcast_ref::<HostRejected>().is_some())
    }

    /// 错误文本探针：`HostRejected` 的 `Display` 会带上「主机侧校验失败」。
    ///
    /// 真正的判据是 [`host_rejected_typed`]（上层 `bootloader::classify` 走类型 downcast），
    /// 这里同时核对文本，保证用户看到的报错也说明了责任方。
    fn classify_host_rejected(text: &str) -> bool {
        text.contains("主机侧")
    }

    /// 设备侧失败（缺 PARTINFO 项、缺标志）必须是普通错误：上层据此降级 FEL。
    #[test]
    fn write_bootloader_device_side_problems_stay_plain_errors() {
        let (fixture, image) = bootloader_fixture();
        let (on_progress, _log) = collect_progress();

        // 设备分区表没有 bootloader：设备侧问题。
        let mut fake = FakeLoader::new();
        fake.partitions.truncate(PARTITION_BOOTLOADER as usize);
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let err = loader.write_bootloader_maintenance(&fixture.package, &image, &on_progress, &no_cancel()).unwrap_err();
        assert!(!host_rejected_typed(&err), "{err:#}");
        let text = format!("{err:#}");
        assert!(text.contains("没有 bootloader 分区"), "{text}");
        assert_eq!(loader.link().count(CMD_MAINTAIN), 0, "没有分区项时不得授权");
        assert_eq!(loader.link().count(CMD_BEGIN), 0);

        // bootloader 分区缺维护写标志：同样在授权前拒绝。
        let mut fake = FakeLoader::new();
        fake.partitions[PARTITION_BOOTLOADER as usize].2 = PARTITION_FLAG_READ | PARTITION_FLAG_BOOT_IMAGE;
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let err = loader.write_bootloader_maintenance(&fixture.package, &image, &on_progress, &no_cancel()).unwrap_err();
        assert!(!host_rejected_typed(&err), "{err:#}");
        let text = format!("{err:#}");
        assert!(text.contains("不允许维护写 bootloader"), "{text}");
        assert_eq!(loader.link().count(CMD_MAINTAIN), 0);
        assert_eq!(loader.link().count(CMD_BEGIN), 0);
    }

    // ─── 擦除 ───

    #[test]
    fn erase_returns_partition_capacity() {
        let fixture = Fixture::new();
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let (on_progress, log) = collect_progress();
        let report = loader.erase_partition(&fixture.package, "kv", &on_progress, &no_cancel()).unwrap();
        assert_eq!(report.erased_bytes, 0x1_0000);
        assert_eq!(report.partition_id, PARTITION_KV);
        assert!(report.first_sector_readback_verified);
        let erase = loader.link().requests_of(CMD_ERASE).next().unwrap();
        assert_eq!(erase.2, PARTITION_KV.to_le_bytes().to_vec());
        assert_eq!(loader.link().count(CMD_ERASE), 1);
        let progress = log.lock().unwrap();
        assert!(progress.iter().any(|entry| entry.region.as_deref() == Some("kv")));
    }

    #[test]
    fn erase_rejects_other_partitions_and_wrong_length() {
        let fixture = Fixture::new();
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        for partition in ["app", "script", "res", "bootloader", "upgrade"] {
            let err = format!("{:#}", loader.erase_partition(&fixture.package, partition, &on_progress, &no_cancel()).unwrap_err());
            assert!(err.contains("只允许 kv/littlefs"), "{partition}: {err}");
        }
        assert_eq!(loader.link().count(CMD_ERASE), 0);

        let mut fake = FakeLoader::new();
        fake.erase_bytes = Some(4096);
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let err = format!("{:#}", loader.erase_partition(&fixture.package, "littlefs", &on_progress, &no_cancel()).unwrap_err());
        assert!(err.contains("擦除长度 4096"), "{err}");
        assert_eq!(loader.link().count(CMD_ERASE), 1);
    }

    /// ERASE 不自动重发。
    #[test]
    fn erase_is_not_retransmitted() {
        let fixture = Fixture::new();
        let mut fake = FakeLoader::new();
        fake.drop_erase = true;
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        let err = format!("{:#}", loader.erase_partition(&fixture.package, "kv", &on_progress, &no_cancel()).unwrap_err());
        assert!(err.contains("ERASE"), "{err}");
        assert!(err.contains("超时"), "{err}");
        assert_eq!(loader.link().count(CMD_ERASE), 1, "ERASE 不得自动重发");
    }

    /// ERASE 的 BUSY 帧重置等待并报告进度。
    #[test]
    fn erase_busy_frames_reset_wait() {
        let fixture = Fixture::new();
        let mut fake = FakeLoader::new();
        fake.erase_busy = vec![0, 0x8000, 0x10000];
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let (on_progress, log) = collect_progress();
        let report = loader.erase_partition(&fixture.package, "kv", &on_progress, &no_cancel()).unwrap();
        assert_eq!(report.erased_bytes, 0x1_0000);
        assert_eq!(loader.link().count(CMD_ERASE), 1);
        let progress = log.lock().unwrap();
        assert!(progress.iter().any(|entry| entry.message.contains("擦除 kv 65536/65536")));
        assert_eq!(progress.last().unwrap().percent, 100.0);
    }

    // ─── 复位与启动标记 ───

    #[test]
    fn software_reset_restores_default_baud_and_is_single_attempt() {
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        loader.select_baud(MID_BAUD).unwrap();
        loader.software_reset().expect("复位成功");
        assert_eq!(loader.link().resets, 1);
        assert_eq!(loader.current_baud(), DEFAULT_BAUD);
        assert_eq!(loader.link().set_baud_calls.last().copied(), Some(DEFAULT_BAUD));
        assert_eq!(loader.link().count(CMD_RESET), 1);
    }

    #[test]
    fn software_reset_is_not_retransmitted() {
        let mut fake = FakeLoader::new();
        fake.drop_reset = true;
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let err = format!("{:#}", loader.software_reset().unwrap_err());
        assert!(err.contains("RESET"), "{err}");
        assert_eq!(loader.link().count(CMD_RESET), 1);
    }

    #[test]
    fn software_reset_requires_device_control_capability() {
        let mut fake = FakeLoader::new();
        fake.capabilities = FULL_CAPABILITIES & !CAP_DEVICE_CONTROL;
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let err = format!("{:#}", loader.software_reset().unwrap_err());
        assert!(err.contains("软件复位"), "{err}");
        assert_eq!(loader.link().count(CMD_RESET), 0);
    }

    /// RTS 复位不依赖设备能力：必须先切回 115200（loader 复位后就在这个速率上）再 pulse 一次，
    /// 且复位会让会话缓存失效——不是设备 `RESET`，两者不能混计。
    #[test]
    fn rts_reset_restores_default_baud_and_pulses_once() {
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        loader.select_baud(MID_BAUD).unwrap();
        loader.rts_reset(Duration::from_millis(100)).expect("RTS 复位成功");
        assert_eq!(loader.current_baud(), DEFAULT_BAUD, "复位后日志固定在 115200");
        assert_eq!(loader.link().set_baud_calls.last().copied(), Some(DEFAULT_BAUD));
        assert_eq!(loader.link().rts_pulses, vec![Duration::from_millis(100)], "只 pulse 一次");
        assert_eq!(loader.link().rts_bauds, vec![DEFAULT_BAUD], "必须先把主机侧切回 115200 再 pulse");
        assert!(loader.hello_info().is_none(), "物理复位后握手缓存必须失效");
        assert_eq!(loader.link().resets, 0, "RTS 复位不是设备 RESET");
        assert_eq!(loader.link().count(CMD_RESET), 0, "RTS 复位不发 RESET 帧");
    }

    #[test]
    fn wait_for_boot_captures_source_and_ready() {
        let mut fake = FakeLoader::new();
        fake.inject(b"\r\nF101_BOOT profile=101 source=f101-build-42 uptime=3\r\nloading...\r\nF101_UART_READY\r\n");
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        loader.select_baud(MID_BAUD).unwrap();
        let markers = loader.wait_for_boot("f101-build-42", DEFAULT_BAUD, Duration::from_millis(200), &no_cancel()).unwrap();
        assert_eq!(
            markers,
            BootMarkers {
                boot_source: "f101-build-42".to_string(),
                ready: true
            }
        );
        assert_eq!(loader.current_baud(), DEFAULT_BAUD, "监听启动日志前切到传入的控制台速率");
        assert_eq!(loader.link().set_baud_calls.last().copied(), Some(DEFAULT_BAUD), "必须真的切到传入速率");
    }

    /// 监听启动日志必须切到固件包声明的控制台速率（新 SDK 的 101 包是 6000000）。
    #[test]
    fn wait_for_boot_switches_to_the_console_baud() {
        let mut fake = FakeLoader::new();
        fake.inject(
            b"
F101_CSDK_BOOT board=air8609 model=F101S4 source=log-baud-build
I/main LuatOS@air8609 base 26.04 bsp V1001 64bit
",
        );
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        loader.select_baud(MID_BAUD).unwrap();
        let markers = loader.wait_for_boot("log-baud-build", FAST_BAUD, Duration::from_millis(200), &no_cancel()).unwrap();
        assert_eq!(markers.boot_source, "log-baud-build");
        assert!(markers.ready, "版本行就是就绪证据");
        assert_eq!(loader.current_baud(), FAST_BAUD, "必须切到包内声明的控制台速率");
        assert_eq!(loader.link().set_baud_calls.last().copied(), Some(FAST_BAUD));
    }

    #[test]
    fn wait_for_boot_rejects_other_source() {
        let mut fake = FakeLoader::new();
        fake.inject(b"F101_BOOT profile=101 source=older-build\r\nF101_UART_READY\r\n");
        let mut loader = loader_with(fake);
        let err = format!(
            "{:#}",
            loader.wait_for_boot("expected-build", DEFAULT_BAUD, Duration::from_millis(200), &no_cancel()).unwrap_err()
        );
        assert!(err.contains("source 不匹配"), "{err}");
        assert!(err.contains("older-build"), "{err}");
    }

    #[test]
    fn wait_for_boot_times_out_and_honours_cancel() {
        let mut loader = loader_with(FakeLoader::new());
        let err = format!("{:#}", loader.wait_for_boot("build", DEFAULT_BAUD, Duration::from_millis(30), &no_cancel()).unwrap_err());
        assert!(err.contains("等待 F101 应用启动标记超时"), "{err}");

        let cancel = AtomicBool::new(true);
        let err = format!("{:#}", loader.wait_for_boot("build", DEFAULT_BAUD, Duration::from_millis(30), &cancel).unwrap_err());
        assert!(err.contains("用户取消"), "{err}");
    }

    /// 分块到达时启动标记也能跨块识别。
    #[test]
    fn boot_markers_survive_chunk_boundaries() {
        let mut fake = FakeLoader::new();
        fake.read_chunk = 7;
        fake.inject(b"F101_BOOT profile=101 source=cross-chunk");
        fake.inject(b" F101_UART_READY");
        let mut loader = loader_with(fake);
        let markers = loader.wait_for_boot("cross-chunk", DEFAULT_BAUD, Duration::from_millis(200), &no_cancel()).unwrap();
        assert_eq!(markers.boot_source, "cross-chunk");
        assert!(markers.ready);
    }

    /// 当前 SDK 应用输出 `F101_CSDK_BOOT board=.. model=.. source=..` 与 `F101_CSDK_READY`。
    #[test]
    fn wait_for_boot_accepts_current_csdk_markers() {
        let mut fake = FakeLoader::new();
        fake.inject(b"\r\nF101_CSDK_BOOT board=air101 model=f101s3 source=csdk-build-7\r\nlua ok\r\nF101_CSDK_READY\r\n");
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        loader.select_baud(MID_BAUD).unwrap();
        let markers = loader.wait_for_boot("csdk-build-7", DEFAULT_BAUD, Duration::from_millis(200), &no_cancel()).unwrap();
        assert_eq!(
            markers,
            BootMarkers {
                boot_source: "csdk-build-7".to_string(),
                ready: true
            }
        );
        assert_eq!(loader.current_baud(), DEFAULT_BAUD, "监听启动日志前切到传入的控制台速率");
    }

    /// 新一代标记被多次 read 拆开（包括标记名本身）时仍要拼出 source 与 ready。
    #[test]
    fn csdk_markers_survive_chunk_boundaries() {
        let mut fake = FakeLoader::new();
        fake.read_chunk = 4;
        fake.inject(b"F101_CSDK_BOOT board=air101 model=f101s3 source=split-build\r\n");
        fake.inject(b"lua ok\r\nF101_CSDK_READY\r\n");
        let mut loader = loader_with(fake);
        let markers = loader.wait_for_boot("split-build", DEFAULT_BAUD, Duration::from_millis(500), &no_cancel()).unwrap();
        assert_eq!(markers.boot_source, "split-build");
        assert!(markers.ready);
    }

    /// 标准 `luat_main()` 的版本行就是就绪证据：用户烧了不含 `F101_CSDK_READY` 的自定义脚本时，
    /// 启动核对仍然成立（真机行形如 `I/main LuatOS@F101S4 base 26.04 bsp V1001 64bit`）。
    #[test]
    fn main_banner_is_ready_evidence_without_csdk_marker() {
        let mut fake = FakeLoader::new();
        fake.inject(b"F101_CSDK_BOOT board=air8607 model=F101S4 source=banner-build\r\nI/main LuatOS@F101S4 base 26.04 bsp V1001 64bit\r\n");
        let mut loader = loader_with(fake);
        let markers = loader.wait_for_boot("banner-build", DEFAULT_BAUD, Duration::from_millis(200), &no_cancel()).unwrap();
        assert_eq!(markers.boot_source, "banner-build");
        assert!(markers.ready, "LuatOS@ 版本行必须算就绪证据");
    }

    /// 版本行的前缀边界同样要检查：`xLuatOS@` 这类形似 token 不算就绪。
    #[test]
    fn main_banner_needs_prefix_boundary() {
        let mut fake = FakeLoader::new();
        fake.inject(b"F101_CSDK_BOOT board=air8607 model=F101S4 source=banner-build\r\nxLuatOS@F101S4 base 26.04\r\n");
        let mut loader = loader_with(fake);
        let err = format!(
            "{:#}",
            loader.wait_for_boot("banner-build", DEFAULT_BAUD, Duration::from_millis(50), &no_cancel()).unwrap_err()
        );
        assert!(err.contains("缺少就绪证据"), "{err}");
    }

    /// 版本行出现在启动行之前不算本次启动的证据（与显式就绪标记同一条规则）。
    #[test]
    fn main_banner_before_boot_line_is_not_evidence() {
        let mut fake = FakeLoader::new();
        fake.inject(b"I/main LuatOS@F101S4 base 26.04\r\nF101_CSDK_BOOT board=air8607 model=F101S4 source=banner-build\r\n");
        let mut loader = loader_with(fake);
        let err = format!(
            "{:#}",
            loader.wait_for_boot("banner-build", DEFAULT_BAUD, Duration::from_millis(50), &no_cancel()).unwrap_err()
        );
        assert!(err.contains("缺少就绪证据"), "boot 前的版本行不能当本次证据：{err}");
    }

    /// 当前标记同样必须与包内 `source_id` 完全一致，不能只看到任意 source= 就放行。
    #[test]
    fn wait_for_boot_rejects_other_csdk_source() {
        let mut fake = FakeLoader::new();
        fake.inject(b"F101_CSDK_BOOT board=air101 model=f101s3 source=older-csdk-build\r\nF101_CSDK_READY\r\n");
        let mut loader = loader_with(fake);
        let err = format!(
            "{:#}",
            loader.wait_for_boot("expected-build", DEFAULT_BAUD, Duration::from_millis(200), &no_cancel()).unwrap_err()
        );
        assert!(err.contains("source 不匹配"), "{err}");
        assert!(err.contains("older-csdk-build"), "{err}");
    }

    /// `F101_CSDK_BOOT` 只是启动行，不是就绪标记：没有 `F101_CSDK_READY` 就必须超时。
    #[test]
    fn csdk_boot_marker_alone_is_not_ready() {
        let mut fake = FakeLoader::new();
        fake.inject(b"F101_CSDK_BOOT board=air101 model=f101s3 source=only-boot\r\nlua starting at 0x20000\r\n");
        let mut loader = loader_with(fake);
        let err = format!(
            "{:#}",
            loader.wait_for_boot("only-boot", DEFAULT_BAUD, Duration::from_millis(50), &no_cancel()).unwrap_err()
        );
        assert!(err.contains("等待 F101 应用启动标记超时"), "{err}");
        assert!(err.contains("only-boot"), "{err}");
        assert!(err.contains("就绪"), "必须说明缺少就绪标记而不是启动行：{err}");
    }

    /// 只有就绪标记、没有启动行时同样不算启动证据。
    #[test]
    fn csdk_ready_alone_is_not_boot_evidence() {
        let mut fake = FakeLoader::new();
        fake.inject(b"F101_CSDK_READY\r\n");
        let mut loader = loader_with(fake);
        let err = format!("{:#}", loader.wait_for_boot("build", DEFAULT_BAUD, Duration::from_millis(50), &no_cancel()).unwrap_err());
        assert!(err.contains("等待 F101 应用启动标记超时"), "{err}");
        assert!(err.contains("已捕获就绪证据"), "错误里应说明只看到就绪证据：{err}");
        assert!(err.contains("缺少带 source="), "错误里应说明缺少启动行：{err}");
    }

    /// 其它日志里的 `source=`（HELLO/COMMIT/starting at）不能顶替启动行。
    #[test]
    fn non_boot_logs_do_not_supply_boot_source() {
        let mut fake = FakeLoader::new();
        fake.inject(b"HELLO source=expected-build\r\nCOMMIT source=expected-build\r\nstarting at 0x20000 source=expected-build\r\nF101_CSDK_READY\r\n");
        let mut loader = loader_with(fake);
        let err = format!(
            "{:#}",
            loader.wait_for_boot("expected-build", DEFAULT_BAUD, Duration::from_millis(50), &no_cancel()).unwrap_err()
        );
        assert!(err.contains("等待 F101 应用启动标记超时"), "{err}");
    }

    /// M1：`source=` 只认启动标记所在行，后续行（HELLO/COMMIT）里的 source= 不能顶替。
    #[test]
    fn csdk_boot_line_without_source_does_not_borrow_later_lines() {
        let mut fake = FakeLoader::new();
        fake.inject(b"F101_CSDK_BOOT board=air101\r\nHELLO source=expected-build\r\nF101_CSDK_READY\r\n");
        let mut loader = loader_with(fake);
        let err = format!(
            "{:#}",
            loader.wait_for_boot("expected-build", DEFAULT_BAUD, Duration::from_millis(50), &no_cancel()).unwrap_err()
        );
        assert!(err.contains("等待 F101 应用启动标记超时"), "{err}");
        assert!(!err.contains("已捕获启动行"), "不得把后续行的 source= 当启动行：{err}");
    }

    /// M1（legacy）：`F101_BOOT` 同理只认本行，不借用后一行。
    #[test]
    fn legacy_boot_line_without_source_does_not_borrow_later_lines() {
        let mut fake = FakeLoader::new();
        fake.inject(b"F101_BOOT profile=101\r\nCOMMIT source=expected-build\r\nF101_UART_READY\r\n");
        let mut loader = loader_with(fake);
        let err = format!(
            "{:#}",
            loader.wait_for_boot("expected-build", DEFAULT_BAUD, Duration::from_millis(50), &no_cancel()).unwrap_err()
        );
        assert!(err.contains("等待 F101 应用启动标记超时"), "{err}");
        assert!(!err.contains("已捕获启动行"), "不得把后续行的 source= 当启动行：{err}");
    }

    /// L1：就绪标记必须前后都不是 ASCII 字母/数字/下划线。
    #[test]
    fn ready_marker_requires_word_boundaries() {
        let mut fake = FakeLoader::new();
        fake.inject(b"F101_CSDK_BOOT board=air101 model=f101s3 source=expected-build\r\nF101_CSDK_READY_FAIL\r\nMY_F101_CSDK_READY\r\nXF101_UART_READY\r\n");
        let mut loader = loader_with(fake);
        let err = format!(
            "{:#}",
            loader.wait_for_boot("expected-build", DEFAULT_BAUD, Duration::from_millis(50), &no_cancel()).unwrap_err()
        );
        assert!(err.contains("等待 F101 应用启动标记超时"), "形似就绪标记的 token 不能算 ready：{err}");
    }

    /// L2：ready 出现在启动行之前不算本次证据。
    #[test]
    fn ready_before_boot_line_is_not_evidence() {
        let mut fake = FakeLoader::new();
        fake.inject(b"F101_CSDK_READY\r\nF101_CSDK_BOOT board=air101 model=f101s3 source=expected-build\r\n");
        let mut loader = loader_with(fake);
        let err = format!(
            "{:#}",
            loader.wait_for_boot("expected-build", DEFAULT_BAUD, Duration::from_millis(50), &no_cancel()).unwrap_err()
        );
        assert!(err.contains("等待 F101 应用启动标记超时"), "boot 前的 ready 不能当本次证据：{err}");
        assert!(err.contains("缺少就绪证据"), "错误里应指出缺少本次的就绪证据：{err}");
    }

    /// L3：最新启动行还没收全时不得回退到更早的启动行/旧 source。
    #[test]
    fn incomplete_latest_boot_line_does_not_fall_back_to_earlier_source() {
        let head = b"F101_BOOT profile=101 source=old-build\r\nF101_CSDK_BOOT board=air101";
        let tail = b" model=f101s3 source=new-build\r\nF101_CSDK_READY\r\n";
        let mut fake = FakeLoader::new();
        fake.read_chunk = head.len();
        fake.inject(head);
        fake.inject(tail);
        let mut loader = loader_with(fake);
        loader.pump().unwrap();
        let scan = loader.scan_markers(0);
        assert!(scan.boot.is_none(), "最新启动行未收全时不得回退到旧 source：{:?}", scan.boot);
        loader.pump().unwrap();
        let markers = loader.wait_for_boot("new-build", DEFAULT_BAUD, Duration::from_millis(200), &no_cancel()).unwrap();
        assert_eq!(markers.boot_source, "new-build");
        assert!(markers.ready);
    }

    /// 两代标记可以混用：工具按标记本身判断，不按型号/固件代次。
    #[test]
    fn mixed_generation_markers_are_accepted() {
        let mut fake = FakeLoader::new();
        fake.inject(b"F101_CSDK_BOOT board=air101 model=f101s3 source=mixed-build\r\nlua ok\r\nF101_UART_READY\r\n");
        let mut loader = loader_with(fake);
        let markers = loader.wait_for_boot("mixed-build", DEFAULT_BAUD, Duration::from_millis(200), &no_cancel()).unwrap();
        assert_eq!(markers.boot_source, "mixed-build");
        assert!(markers.ready);
    }

    #[test]
    fn reset_and_wait_boot_combines_reset_and_markers() {
        let mut fake = FakeLoader::new();
        fake.inject(b"F101_BOOT profile=101 source=after-reset\r\nF101_UART_READY\r\n");
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let markers = loader.reset_and_wait_boot("after-reset", DEFAULT_BAUD, Duration::from_millis(200), &no_cancel()).unwrap();
        assert!(markers.ready);
        assert_eq!(loader.link().resets, 1);
        assert_eq!(loader.link().count(CMD_RESET), 1);
    }

    // ─── 纯辅助 ───

    #[test]
    fn partition_ids_follow_protocol_order() {
        let expected = [("app", 0u32), ("script", 1), ("kv", 2), ("littlefs", 3), ("bootloader", 4), ("upgrade", 5), ("res", 6)];
        for (name, id) in expected {
            assert_eq!(partition_id(name), Some(id), "{name}");
        }
        assert_eq!(partition_id("font"), None);
        assert_eq!(partition_id("reserved"), None);
    }

    #[test]
    fn hello_status_parsing_covers_unknown_and_busy() {
        assert_eq!(LoaderStatus::from_code(4), LoaderStatus::Busy);
        assert_eq!(LoaderStatus::from_code(0), LoaderStatus::Ok);
        assert_eq!(LoaderStatus::from_code(9), LoaderStatus::Unknown(9));
        assert_eq!(LoaderStatus::Unsupported.code(), 7);
        assert_eq!(LoaderStatus::VerifyFailed.name(), "VERIFY_FAILED");
        let err = status_error(CMD_COMMIT, LoaderStatus::VerifyFailed).to_string();
        assert!(err.contains("VERIFY_FAILED"), "{err}");
        assert!(err.contains("读回"), "{err}");
    }

    #[test]
    fn checked_partinfo_matches_package_and_exposes_flags() {
        let fixture = Fixture::new();
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let app = loader.checked_partinfo(&fixture.package, "app").unwrap();
        assert_eq!((app.id, app.offset, app.size), (PARTITION_APP, 0x020000, APP_LIMIT));
        assert!(app.allows(PARTITION_FLAG_WRITE));
        assert!(!app.allows(PARTITION_FLAG_ERASE));
        let kv = loader.checked_partinfo(&fixture.package, "kv").unwrap();
        assert!(kv.allows(PARTITION_FLAG_ERASE));
        // 固件包没有 font 分区。
        let err = format!("{:#}", loader.checked_partinfo(&fixture.package, "font").unwrap_err());
        assert!(err.contains("未知的 F101 分区名"), "{err}");
    }
}
