//! F101 SOC 日志命令通道上的 ramdump 读取。
//!
//! 协议与 SDK `csdk/soc_log/f101_soc_log.c` 逐字节对齐（也与 CCM42xx 的 `am_log.c`
//! 和参考主机 `temp/20261205-soc-log-mcode/soc_log_tool.py` 一致）：
//!
//! ```text
//! frame = 0xA5 + escape(body + CRC16_LE) + 0xA5
//! body  = 24 字节头 + payload
//! 头    = ms:u64 | address:u32 | len:u32 | cmd:u32 | sn:u16 | type:u8 | cpu:u8
//! ```
//!
//! 日志帧 `cmd == 0`，命令帧 `cmd != 0`。设备死机后进入 ramdump 服务窗口，主机用
//! `GET_RAMDUMP_INFO(4)` 取两段可读内存，再用 `GET_RAM_DATA(5)` 分块拉取，
//! 最后 `SET_RAMDUMP_FINISH(16)` 让设备重启。

use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::event;
use crate::OutputFormat;

/// 帧定界字节。
pub const SOC_FLAG: u8 = 0xA5;
/// 转义前缀。
pub const SOC_CODE: u8 = 0xA6;
/// 24 字节头。
pub const SOC_HEADER_LEN: usize = 24;

/// 主动进入死机服务（测试 ramdump 用）。
pub const SOC_CMD_ASSERT: u32 = 3;
/// 返回两段 `{address, length}`。
pub const SOC_CMD_GET_RAMDUMP_INFO: u32 = 4;
/// 读取一段内存。
pub const SOC_CMD_GET_RAM_DATA: u32 = 5;
/// 结束 ramdump，设备随后重启。
pub const SOC_CMD_SET_RAMDUMP_FINISH: u32 = 16;

/// 单次 `GET_RAM_DATA` 的默认长度：设备侧上限 4096，主机驱动缓冲按 1024 更稳。
pub const DEFAULT_CHUNK: u32 = 1024;
/// 默认等待单条应答的时间。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);
/// 丢掉一帧后重试的次数。
pub const DEFAULT_RETRY: usize = 10;
// 这些默认值由 CLI 参数重复声明；保留成常量供库调用方使用。
#[allow(dead_code)]
const _: (u32, Duration, usize) = (DEFAULT_CHUNK, DEFAULT_TIMEOUT, DEFAULT_RETRY);

/// 一次 ramdump 的选项。
#[derive(Debug, Clone)]
pub struct RamdumpOptions {
    /// 日志口（也是命令口）。
    pub port: String,
    /// 应用日志/命令口的波特率（新 SDK 是 6000000）。
    pub baud: u32,
    /// 输出目录。
    pub out: PathBuf,
    /// 单次读取长度。
    pub chunk: u32,
    /// 单条应答超时。
    pub timeout: Duration,
    /// 丢包重试次数。
    pub retry: usize,
    /// 先发 `ASSERT` 制造一次死机，再拉取（默认只拉取现有/在线内存）。
    pub trigger: bool,
    /// 设备没有自行重启时，用目标串口 RTS→RESET 脉冲恢复（`None` 表示不自动复位）。
    pub rts_reset: Option<Duration>,
}

/// 一段被拉取的内存。
#[derive(Debug, Clone, Serialize)]
pub struct RamdumpCell {
    /// 起始地址。
    pub address: u64,
    /// 声明的长度。
    pub length: u64,
    /// 实际写入的字节数。
    pub bytes: u64,
    /// 输出文件。
    pub file: String,
}

/// ramdump 结果（每项都是实测证据）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct RamdumpReport {
    /// 端口。
    pub port: String,
    /// 波特率。
    pub baud: u32,
    /// 是否主动触发了死机。
    pub triggered: bool,
    /// 是否看到 `!!BS` 信标。
    pub beacon: bool,
    /// 拉取到的内存段。
    pub cells: Vec<RamdumpCell>,
    /// 是否完整拉完。
    pub complete: bool,
    /// 是否收到 `SET_RAMDUMP_FINISH` 的应答。
    pub finish_answer: bool,
    /// 结束之后是否又看到应用启动行；未等待时为 `None`。
    pub rebooted: Option<bool>,
    /// 死机期间收到的日志帧（已渲染）。
    pub crash_frames: Vec<String>,
}

/// 主机侧链路：只需要读写与清输入缓冲。
pub trait SocLogLink {
    /// 写完整帧。
    fn write_all(&mut self, data: &[u8]) -> Result<()>;
    /// 读一批字节；没有数据时返回 `Ok(0)`。
    fn read(&mut self, buf: &mut [u8]) -> Result<usize>;
    /// 丢掉系统输入缓冲里的残留字节（重试前 resync）。
    fn reset_input(&mut self) -> Result<()>;
    /// 在同一条串口上做 RTS→RESET 脉冲（设备没有自行重启时用）。
    fn rts_pulse(&mut self, _pulse: Duration) -> Result<()> {
        bail!("当前 F101 ramdump 链路不支持 RTS 复位")
    }
}

/// 生产链路：8N1、无流控、DTR/RTS 保持低。
pub struct SerialSocLogLink {
    port: Box<dyn serialport::SerialPort>,
}

impl SerialSocLogLink {
    /// 打开日志口。
    pub fn open(port: &str, baud: u32) -> Result<Self> {
        let mut handle = serialport::new(port, baud)
            .data_bits(serialport::DataBits::Eight)
            .parity(serialport::Parity::None)
            .stop_bits(serialport::StopBits::One)
            .flow_control(serialport::FlowControl::None)
            .timeout(Duration::from_millis(5))
            .open()
            .with_context(|| format!("打开 F101 日志口 {port} @ {baud} 失败"))?;
        handle.write_data_terminal_ready(false).context("设置 DTR 失败")?;
        handle.write_request_to_send(false).context("设置 RTS 失败")?;
        Ok(Self { port: handle })
    }
}

impl SocLogLink for SerialSocLogLink {
    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        self.port.write_all(data).context("写 F101 日志口失败")?;
        self.port.flush().context("flush F101 日志口失败")
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        match std::io::Read::read(&mut self.port, buf) {
            Ok(count) => Ok(count),
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => Ok(0),
            Err(error) => Err(error).context("读 F101 日志口失败"),
        }
    }

    fn reset_input(&mut self) -> Result<()> {
        self.port.clear(serialport::ClearBuffer::Input).context("清空 F101 日志口输入缓冲失败")
    }

    fn rts_pulse(&mut self, pulse: Duration) -> Result<()> {
        self.port.write_request_to_send(true).context("拉高 F101 目标串口 RTS 触发 RESET 失败")?;
        std::thread::sleep(pulse);
        self.port
            .write_request_to_send(false)
            .context("拉低 F101 目标串口 RTS 释放 RESET 失败：目标可能仍处于 RESET")
    }
}

/// 转义：`0xA5 -> 0xA6 0x01`，`0xA6 -> 0xA6 0x02`。
fn escape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 8);
    for &byte in data {
        if byte == SOC_FLAG {
            out.extend_from_slice(&[SOC_CODE, 0x01]);
        } else if byte == SOC_CODE {
            out.extend_from_slice(&[SOC_CODE, 0x02]);
        } else {
            out.push(byte);
        }
    }
    out
}

/// 组一条命令帧（`cmd != 0`）。
pub fn build_command(cmd: u32, address: u32, len: u32, payload: &[u8], sn: u16) -> Vec<u8> {
    let mut body = Vec::with_capacity(SOC_HEADER_LEN + payload.len() + 2);
    body.extend_from_slice(&0u64.to_le_bytes());
    body.extend_from_slice(&address.to_le_bytes());
    body.extend_from_slice(&len.to_le_bytes());
    body.extend_from_slice(&cmd.to_le_bytes());
    body.extend_from_slice(&sn.to_le_bytes());
    body.push(0);
    body.push(0);
    body.extend_from_slice(payload);
    let crc = luatos_log::crc16_soc_log(&body);
    body.extend_from_slice(&crc.to_le_bytes());
    let mut wire = Vec::with_capacity(body.len() * 2 + 2);
    wire.push(SOC_FLAG);
    wire.extend_from_slice(&escape(&body));
    wire.push(SOC_FLAG);
    wire
}

/// 24 字节 tag 位域里的 8 个 7 bit 字符（`!!BS`、`CAPP`、`LTOS` 等）。
fn tag_name(word: u64) -> String {
    let mut out = String::new();
    for index in 0..8 {
        let value = ((word >> (8 + 7 * index)) & 0x7f) as u8;
        if value == 0 {
            break;
        }
        if value.is_ascii_graphic() || value == b' ' {
            out.push(value as char);
        }
    }
    out
}

/// 主机侧 SOC 日志客户端。
pub struct SocLogClient<L: SocLogLink> {
    link: L,
    decoder: luatos_log::SocLogDecoder,
    pending: VecDeque<luatos_log::SocFrame>,
    raw_text: Vec<u8>,
    sn: u16,
    poll: Duration,
}

impl<L: SocLogLink> SocLogClient<L> {
    /// 在链路上建立客户端。
    pub fn new(link: L) -> Self {
        Self {
            link,
            decoder: luatos_log::SocLogDecoder::new(),
            pending: VecDeque::new(),
            raw_text: Vec::new(),
            sn: 0,
            poll: Duration::from_millis(2),
        }
    }

    /// 发送一条命令（序号自增）。
    pub fn send(&mut self, cmd: u32, address: u32, len: u32, payload: &[u8]) -> Result<()> {
        self.sn = self.sn.wrapping_add(1);
        let frame = build_command(cmd, address, len, payload, self.sn);
        self.link.write_all(&frame)
    }

    /// 读取并解析当前可用的字节。
    fn pump(&mut self, duration: Duration) -> Result<()> {
        let deadline = Instant::now() + duration;
        let mut buf = [0u8; 4096];
        loop {
            match self.link.read(&mut buf) {
                Ok(0) => {}
                Ok(count) => {
                    self.raw_text.extend_from_slice(&buf[..count]);
                    // 只保留最近一段，防止长 dump 把内存吃满。
                    if self.raw_text.len() > 16 * 1024 {
                        let keep = self.raw_text.len() - 16 * 1024;
                        self.raw_text.drain(..keep);
                    }
                    for frame in self.decoder.feed_frames(&buf[..count]) {
                        self.pending.push_back(frame);
                    }
                }
                Err(error) => return Err(error),
            }
            if Instant::now() >= deadline {
                return Ok(());
            }
            std::thread::sleep(self.poll);
        }
    }

    /// 等待一条满足条件的帧；途中收到的日志帧记入 `logs`。
    fn wait_for<F>(&mut self, predicate: F, timeout: Duration, logs: &mut Vec<String>) -> Result<Option<luatos_log::SocFrame>>
    where
        F: Fn(&luatos_log::SocFrame) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            while let Some(frame) = self.pending.pop_front() {
                if let luatos_log::SocFrame::Log(entry, header) = &frame {
                    logs.push(format_crash_log(entry, header));
                }
                if predicate(&frame) {
                    return Ok(Some(frame));
                }
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            self.pump(self.poll)?;
        }
    }

    /// 从原始字节流的 `from` 偏移之后等待一段标记（重启后的纯文本 `F101_CSDK_BOOT`）。
    fn wait_for_text(&mut self, from: usize, marker: &[u8], timeout: Duration) -> Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            let start = from.min(self.raw_text.len());
            if self.raw_text[start..].windows(marker.len()).any(|window| window == marker) {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            self.pump(Duration::from_millis(20))?;
        }
    }

    /// 丢半帧并清系统缓冲。
    fn resync(&mut self) {
        self.decoder = luatos_log::SocLogDecoder::new();
        self.pending.clear();
        let _ = self.link.reset_input();
    }
}

fn format_crash_log(entry: &luatos_log::LogEntry, header: &luatos_log::SocLogFrameHeader) -> String {
    let tag = tag_name(header.tag);
    let tag = if tag.is_empty() { "----".to_string() } else { tag };
    format!("{:<4} {} {}", tag, entry.device_time.as_deref().unwrap_or(""), entry.message)
}

/// 执行一次 ramdump。
pub fn run(options: &RamdumpOptions) -> Result<RamdumpReport> {
    let link = SerialSocLogLink::open(&options.port, options.baud)?;
    run_with_link(link, options)
}

/// 用任意链路执行 ramdump（测试用）。
pub fn run_with_link<L: SocLogLink>(link: L, options: &RamdumpOptions) -> Result<RamdumpReport> {
    if options.chunk == 0 {
        bail!("F101 ramdump 的 chunk 不能为 0");
    }
    let mut client = SocLogClient::new(link);
    let mut report = RamdumpReport {
        port: options.port.clone(),
        baud: options.baud,
        triggered: options.trigger,
        ..RamdumpReport::default()
    };

    if options.trigger {
        // 和参考主机一致：先复位并等应用重新启动，再发 ASSERT。应用刚起来时 soc log
        // 服务任务可能还没接管命令通道，直接发会丢帧。
        if let Some(pulse) = options.rts_reset {
            client.resync();
            client.link.rts_pulse(pulse)?;
            client.raw_text.clear();
            let _ = client.wait_for_text(0, b"F101_CSDK_BOOT", options.timeout * 2)?;
            client.pump(Duration::from_millis(300))?;
        }
        let mut logs = Vec::new();
        client.raw_text.clear();
        client.send(SOC_CMD_ASSERT, 0, 0, &[])?;
        let beacon = client.wait_for(
            |frame| matches!(frame, luatos_log::SocFrame::Log(_, header) if tag_name(header.tag) == "!!BS"),
            options.timeout,
            &mut logs,
        )?;
        report.beacon = beacon.is_some();
        if !report.beacon {
            bail!("F101 已发送 ASSERT，但 {} 内没有收到 ramdump 信标 !!BS", options.timeout.as_secs_f32());
        }
        // 信标之后的寄存器、回溯帧通常紧跟着到达，给一小段时间收全。
        let _ = client.pump(Duration::from_millis(200));
        report.crash_frames = logs;
    }

    let mut logs = Vec::new();
    client.send(SOC_CMD_GET_RAMDUMP_INFO, 0, 0, &[])?;
    let info = client.wait_for(
        |frame| matches!(frame, luatos_log::SocFrame::Cmd(cmd) if cmd.cmd == SOC_CMD_GET_RAMDUMP_INFO),
        options.timeout,
        &mut logs,
    )?;
    report.crash_frames.extend(logs);
    let Some(luatos_log::SocFrame::Cmd(info)) = info else {
        bail!("F101 没有应答 GET_RAMDUMP_INFO（{} 秒）", options.timeout.as_secs_f32());
    };
    if info.payload.len() < 16 {
        bail!("F101 GET_RAMDUMP_INFO 应答只有 {} 字节，至少需要 16 字节", info.payload.len());
    }
    let (words, _) = info.payload[..16].as_chunks::<8>();
    let cells: Vec<(u32, u32)> = words
        .iter()
        .map(|chunk| (u32::from_le_bytes(chunk[0..4].try_into().unwrap()), u32::from_le_bytes(chunk[4..8].try_into().unwrap())))
        .collect();

    std::fs::create_dir_all(&options.out).with_context(|| format!("创建 ramdump 目录 {} 失败", options.out.display()))?;

    for (index, &(address, length)) in cells.iter().enumerate() {
        let path = options.out.join(format!("ramdump_{index}_0x{address:08x}.bin"));
        let mut file = std::fs::File::create(&path).with_context(|| format!("创建 {} 失败", path.display()))?;
        let mut offset = 0u32;
        while offset < length {
            let want = options.chunk.min(length - offset);
            let target = address.wrapping_add(offset);
            let mut answer = None;
            for attempt in 0..=options.retry {
                if attempt > 0 {
                    client.resync();
                }
                client.send(SOC_CMD_GET_RAM_DATA, target, want, &[])?;
                let frame = client.wait_for(
                    |frame| {
                        matches!(
                            frame,
                            luatos_log::SocFrame::Cmd(cmd)
                                if cmd.cmd == SOC_CMD_GET_RAM_DATA
                                    && cmd.address == target
                                    && cmd.len == want
                                    && cmd.payload.len() == want as usize
                        )
                    },
                    options.timeout,
                    &mut report.crash_frames,
                )?;
                if let Some(luatos_log::SocFrame::Cmd(cmd)) = frame {
                    answer = Some(cmd.payload);
                    break;
                }
            }
            let Some(payload) = answer else {
                report.complete = false;
                bail!("F101 在 0x{target:08X} 连续 {} 次没有拿到 {want} 字节的 GET_RAM_DATA 应答", options.retry + 1);
            };
            file.write_all(&payload).with_context(|| format!("写 {} 失败", path.display()))?;
            offset = offset.saturating_add(want);
        }
        file.flush().with_context(|| format!("flush {} 失败", path.display()))?;
        report.cells.push(RamdumpCell {
            address: u64::from(address),
            length: u64::from(length),
            bytes: u64::from(offset),
            file: path.display().to_string(),
        });
    }
    report.complete = true;

    // 只认这条命令之后出现的启动行：之前的启动日志不是本次重启的证据。
    let boot_from = client.raw_text.len();
    client.send(SOC_CMD_SET_RAMDUMP_FINISH, 0, 0, &[])?;
    let finish = client.wait_for(
        |frame| matches!(frame, luatos_log::SocFrame::Cmd(cmd) if cmd.cmd == SOC_CMD_GET_RAM_DATA && cmd.len == 0),
        options.timeout,
        &mut report.crash_frames,
    )?;
    report.finish_answer = finish.is_some();

    // 结束 ramdump 后设备会重启；只在真正进入过死机服务时等待启动行。
    if options.trigger {
        let mut rebooted = client.wait_for_text(boot_from, b"F101_CSDK_BOOT", options.timeout * 2)?;
        if !rebooted {
            // 设备侧 watchdog 重启在 crash 上下文里不一定可靠；台架把 RTS 接到 RESET 时
            // 由主机补一次真正的复位脉冲。
            if let Some(pulse) = options.rts_reset {
                client.resync();
                client.raw_text.clear();
                client.link.rts_pulse(pulse)?;
                rebooted = client.wait_for_text(0, b"F101_CSDK_BOOT", options.timeout * 2)?;
            }
        }
        report.rebooted = Some(rebooted);
    }

    Ok(report)
}

/// CLI 入口：执行并输出，可额外写一份 JSON 报告。
#[allow(clippy::too_many_arguments)]
pub fn run_cli(
    port: String,
    baud: u32,
    out: String,
    timeout_ms: u64,
    chunk: u32,
    retry: usize,
    trigger: bool,
    rts_reset: bool,
    rts_reset_ms: u64,
    report_path: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let options = RamdumpOptions {
        port,
        baud,
        out: PathBuf::from(out),
        chunk,
        timeout: Duration::from_millis(timeout_ms.max(1)),
        retry,
        trigger,
        rts_reset: rts_reset.then(|| Duration::from_millis(rts_reset_ms.max(1))),
    };
    let report = run(&options)?;
    if let Some(path) = report_path {
        std::fs::write(&path, serde_json::to_vec_pretty(&report)?).with_context(|| format!("写 ramdump 报告 {path} 失败"))?;
    }
    emit_report(format, &report)
}

/// 输出 ramdump 结果。
pub fn emit_report(format: OutputFormat, report: &RamdumpReport) -> Result<()> {
    match format {
        OutputFormat::Text => {
            println!("F101 ramdump {}:{}", report.port, report.baud);
            if report.triggered {
                println!("  触发:     ASSERT（信标 !!BS {}）", if report.beacon { "已收到" } else { "未收到" });
            }
            for cell in &report.cells {
                println!("  内存:     0x{:08X} {} 字节 -> {}（实际 {} 字节）", cell.address, cell.length, cell.file, cell.bytes);
            }
            println!("  完成:     {}", if report.complete { "是" } else { "否" });
            println!("  结束应答: {}", if report.finish_answer { "已收到" } else { "未收到" });
            if let Some(rebooted) = report.rebooted {
                println!("  重启:     {}", if rebooted { "已看到 F101_CSDK_BOOT" } else { "未确认" });
            }
            if !report.crash_frames.is_empty() {
                println!("  死机日志:");
                for line in &report.crash_frames {
                    println!("    {line}");
                }
            }
        }
        OutputFormat::Json | OutputFormat::Jsonl => {
            event::emit_result(&format, "log.ramdump", "ok", report)?;
        }
    }
    Ok(())
}

// ─── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// 每次写命令后追加的应答（由测试提供）。
    type Responder = Box<dyn FnMut(&[u8], &mut VecDeque<u8>) + 'static>;

    /// 内存链路：写命令时按脚本追加应答，读时取出。
    struct FakeLink {
        written: Rc<RefCell<Vec<Vec<u8>>>>,
        inbound: Rc<RefCell<VecDeque<u8>>>,
        responses: Responder,
    }

    impl SocLogLink for FakeLink {
        fn write_all(&mut self, data: &[u8]) -> Result<()> {
            self.written.borrow_mut().push(data.to_vec());
            (self.responses)(data, &mut self.inbound.borrow_mut());
            Ok(())
        }

        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            let mut inbound = self.inbound.borrow_mut();
            let count = buf.len().min(inbound.len());
            for slot in buf.iter_mut().take(count) {
                *slot = inbound.pop_front().unwrap();
            }
            Ok(count)
        }

        fn reset_input(&mut self) -> Result<()> {
            self.inbound.borrow_mut().clear();
            Ok(())
        }
    }

    /// 把一条应答体（24 字节头 + payload）封装成帧。
    fn response(cmd: u32, address: u32, len: u32, payload: &[u8], sn: u16) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&0u64.to_le_bytes());
        body.extend_from_slice(&address.to_le_bytes());
        body.extend_from_slice(&len.to_le_bytes());
        body.extend_from_slice(&cmd.to_le_bytes());
        body.extend_from_slice(&sn.to_le_bytes());
        body.push(3);
        body.push(255);
        body.extend_from_slice(payload);
        let crc = luatos_log::crc16_soc_log(&body);
        body.extend_from_slice(&crc.to_le_bytes());
        let mut wire = vec![SOC_FLAG];
        wire.extend_from_slice(&escape(&body));
        wire.push(SOC_FLAG);
        wire
    }

    fn log_frame(tag: &str, message: &str, ms: u64) -> Vec<u8> {
        let mut word = 0u64;
        for (index, byte) in tag.bytes().enumerate().take(8) {
            word |= u64::from(byte & 0x7f) << (8 + 7 * index);
        }
        let mut body = Vec::new();
        body.extend_from_slice(&ms.to_le_bytes());
        body.extend_from_slice(&word.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&1u16.to_le_bytes());
        body.push(3);
        body.push(255);
        body.extend_from_slice(message.as_bytes());
        body.push(0);
        // 4 字节对齐（与设备 V2 成品文本一致）
        while !(body.len() - SOC_HEADER_LEN).is_multiple_of(4) {
            body.push(0);
        }
        let crc = luatos_log::crc16_soc_log(&body);
        body.extend_from_slice(&crc.to_le_bytes());
        let mut wire = vec![SOC_FLAG];
        wire.extend_from_slice(&escape(&body));
        wire.push(SOC_FLAG);
        wire
    }

    /// 从请求帧里取出 (cmd, address, len, sn)。
    fn decode_request(frame: &[u8]) -> (u32, u32, u32, u16) {
        let unescaped = unescape_for_test(&frame[1..frame.len() - 1]);
        let cmd = u32::from_le_bytes(unescaped[16..20].try_into().unwrap());
        let address = u32::from_le_bytes(unescaped[8..12].try_into().unwrap());
        let len = u32::from_le_bytes(unescaped[12..16].try_into().unwrap());
        let sn = u16::from_le_bytes(unescaped[20..22].try_into().unwrap());
        (cmd, address, len, sn)
    }

    fn unescape_for_test(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut index = 0;
        while index < data.len() {
            if data[index] == SOC_CODE {
                out.push(if data[index + 1] == 0x01 { SOC_FLAG } else { SOC_CODE });
                index += 2;
            } else {
                out.push(data[index]);
                index += 1;
            }
        }
        out
    }

    fn options() -> RamdumpOptions {
        RamdumpOptions {
            port: "FAKE".to_string(),
            baud: 6_000_000,
            out: PathBuf::new(),
            chunk: 4,
            timeout: Duration::from_millis(50),
            retry: 1,
            trigger: true,
            rts_reset: None,
        }
    }

    #[test]
    fn command_frame_round_trips_through_the_decoder() {
        let frame = build_command(SOC_CMD_GET_RAM_DATA, 0x4000_0000, 16, &[], 7);
        let mut decoder = luatos_log::SocLogDecoder::new();
        let frames = decoder.feed_frames(&frame);
        assert_eq!(frames.len(), 1);
        match &frames[0] {
            luatos_log::SocFrame::Cmd(cmd) => {
                assert_eq!(cmd.cmd, SOC_CMD_GET_RAM_DATA);
                assert_eq!(cmd.address, 0x4000_0000);
                assert_eq!(cmd.len, 16);
                assert_eq!(cmd.sn, 7);
            }
            other => panic!("应当解析为命令帧: {other:?}"),
        }
    }

    #[test]
    fn ramdump_pulls_cells_and_finishes() {
        let written = Rc::new(RefCell::new(Vec::new()));
        let responses = Box::new(|frame: &[u8], out: &mut VecDeque<u8>| {
            let (cmd, address, len, sn) = decode_request(frame);
            match cmd {
                SOC_CMD_ASSERT => out.extend(log_frame("!!BS", "2", 1150)),
                SOC_CMD_GET_RAMDUMP_INFO => {
                    let mut payload = Vec::new();
                    payload.extend_from_slice(&0x4000_0000u32.to_le_bytes());
                    payload.extend_from_slice(&8u32.to_le_bytes());
                    payload.extend_from_slice(&0x4000_1000u32.to_le_bytes());
                    payload.extend_from_slice(&0u32.to_le_bytes());
                    out.extend(response(SOC_CMD_GET_RAMDUMP_INFO, 0, 16, &payload, sn));
                }
                SOC_CMD_GET_RAM_DATA => {
                    let payload: Vec<u8> = (0..len).map(|value| value as u8).collect();
                    out.extend(response(SOC_CMD_GET_RAM_DATA, address, len, &payload, sn));
                }
                SOC_CMD_SET_RAMDUMP_FINISH => {
                    out.extend(response(SOC_CMD_GET_RAM_DATA, 0, 0, &[], sn));
                    out.extend(b"F101_CSDK_BOOT board=fake model=F101S4 source=abc\n");
                }
                _ => {}
            }
        });
        let link = FakeLink {
            written: Rc::clone(&written),
            inbound: Rc::new(RefCell::new(VecDeque::new())),
            responses,
        };
        let dir = tempfile::tempdir().unwrap();
        let mut options = options();
        options.out = dir.path().to_path_buf();
        let report = run_with_link(link, &options).expect("ramdump 应当完成");

        assert!(report.triggered);
        assert!(report.beacon);
        assert!(report.complete);
        assert!(report.finish_answer);
        assert_eq!(report.rebooted, Some(true));
        assert_eq!(report.cells.len(), 2);
        assert_eq!(report.cells[0].address, 0x4000_0000);
        assert_eq!(report.cells[0].bytes, 8);
        assert_eq!(report.cells[1].bytes, 0);
        let data = std::fs::read(&report.cells[0].file).unwrap();
        // 8 字节按 4 字节分两块，每块都是 0..4。
        assert_eq!(data, vec![0, 1, 2, 3, 0, 1, 2, 3]);
        assert!(report.crash_frames.iter().any(|line| line.contains("!!BS")));

        // 请求顺序：ASSERT → RAMDUMP_INFO → 2 次 RAM_DATA → FINISH。
        let commands: Vec<u32> = written.borrow().iter().map(|frame| decode_request(frame).0).collect();
        assert_eq!(
            commands,
            vec![
                SOC_CMD_ASSERT,
                SOC_CMD_GET_RAMDUMP_INFO,
                SOC_CMD_GET_RAM_DATA,
                SOC_CMD_GET_RAM_DATA,
                SOC_CMD_SET_RAMDUMP_FINISH
            ]
        );
    }

    /// 丢一帧应答时按 retry 重发，不误报完成。
    #[test]
    fn lost_answer_is_retried() {
        let written = Rc::new(RefCell::new(Vec::new()));
        let mut drops = 1;
        let responses = Box::new(move |frame: &[u8], out: &mut VecDeque<u8>| {
            let (cmd, address, len, sn) = decode_request(frame);
            if cmd == SOC_CMD_GET_RAMDUMP_INFO {
                let mut payload = Vec::new();
                payload.extend_from_slice(&0x4000_0000u32.to_le_bytes());
                payload.extend_from_slice(&4u32.to_le_bytes());
                payload.extend_from_slice(&0u32.to_le_bytes());
                payload.extend_from_slice(&0u32.to_le_bytes());
                out.extend(response(SOC_CMD_GET_RAMDUMP_INFO, 0, 16, &payload, sn));
            } else if cmd == SOC_CMD_GET_RAM_DATA {
                if drops > 0 {
                    drops -= 1;
                } else {
                    out.extend(response(SOC_CMD_GET_RAM_DATA, address, len, &[1, 2, 3, 4], sn));
                }
            } else if cmd == SOC_CMD_SET_RAMDUMP_FINISH {
                out.extend(response(SOC_CMD_GET_RAM_DATA, 0, 0, &[], sn));
            }
        });
        let link = FakeLink {
            written: Rc::clone(&written),
            inbound: Rc::new(RefCell::new(VecDeque::new())),
            responses,
        };
        let dir = tempfile::tempdir().unwrap();
        let mut options = options();
        options.out = dir.path().to_path_buf();
        options.trigger = false;
        let report = run_with_link(link, &options).expect("重试后应当完成");
        assert!(report.complete);
        let data_requests = written.borrow().iter().filter(|frame| decode_request(frame).0 == SOC_CMD_GET_RAM_DATA).count();
        assert_eq!(data_requests, 2, "第一次丢包后必须重发一次");
        assert_eq!(std::fs::read(&report.cells[0].file).unwrap(), vec![1, 2, 3, 4]);
    }
}
