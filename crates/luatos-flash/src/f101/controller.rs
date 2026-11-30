//! F101 外部光耦控制器（9600 8N1）：CH3 控核心 EN，CH4 控 FEL。
//!
//! 帧格式与操作码取自参考主机 `scripts/auto_flash/auto_fel.py`：
//! - 主机发 `A0 <通道> <操作> <校验>`，校验取前三字节之和的低 8 位；
//! - 操作 `03` = ON、`02` = OFF、`05` = 查询；`00` 是无应答的兼容 OFF（释放失败时的兜底）；
//! - 控制器回 `B0 <通道> <状态> <校验>`（0 = OFF、1 = ON）或 `E0 <通道> <错误码> <校验>`。
//!
//! 通道只用 1..=4 且 EN/FEL 必须不同。**控制器的 ACK 只证明命令已收到，不代表硬件状态**：
//! 目标是否真的停住/进入 FEL，必须由上层用 UART HELLO 与 FEL 枚举复查。
//!
//! 本模块刻意不提供任何 GPIO 操作：PD5 / DOWN（GPIO 101）既不是 EN 也不是 FEL，
//! 自检、复位与烧录流程都不得配置或拉高/拉低它。

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};

use crate::f101::fel::is_retryable;

/// 控制器串口速率（固定 9600 8N1，DTR/RTS=false）。
pub const CONTROLLER_BAUD: u32 = 9600;
/// 命令帧头。
pub const FRAME_HEADER: u8 = 0xA0;
/// 正常应答帧头。
pub const ACK_HEADER: u8 = 0xB0;
/// 错误应答帧头。
pub const ERROR_HEADER: u8 = 0xE0;
/// 操作码：OFF。
pub const OP_OFF: u8 = 0x02;
/// 操作码：ON。
pub const OP_ON: u8 = 0x03;
/// 操作码：查询（只读，不改状态）。
pub const OP_QUERY: u8 = 0x05;
/// 无应答的兼容 OFF：参考主机 `release` 的兜底帧，只发不等 ACK。
pub const OP_FALLBACK_OFF: u8 = 0x00;
/// 最小可用通道号。
pub const MIN_CHANNEL: u8 = 1;
/// 最大可用通道号。
pub const MAX_CHANNEL: u8 = 4;
/// UART 入口的 EN 脉冲长度（参考主机 `flash_uart.py` 的 500 ms）。
pub const EN_PULSE: Duration = Duration::from_millis(500);
/// FEL 入口的 EN 关断保持时间（参考主机 `auto_fel.py` 的 300 ms）。
pub const EN_FEL_HOLD: Duration = Duration::from_millis(300);
/// 释放 FEL 后的复查间隔（参考主机 `auto_fel.py` 的 100 ms）。
pub const FEL_RELEASE_SETTLE: Duration = Duration::from_millis(100);
/// FEL 枚举轮询间隔（参考主机 `auto_fel.py` 的 250 ms）。
pub const FEL_POLL: Duration = Duration::from_millis(250);

// ─── 帧编解码 ────────────────────────────────────────────────────────────────

/// 构造 4 字节命令帧：`A0 <通道> <操作> <前三字节之和的低 8 位>`。
pub fn controller_frame(channel: u8, operation: u8) -> [u8; 4] {
    [FRAME_HEADER, channel, operation, FRAME_HEADER.wrapping_add(channel).wrapping_add(operation)]
}

/// 应答帧的两种含义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerReply {
    /// `B0`：通道当前状态（true = ON）。
    State(bool),
    /// `E0`：控制器错误帧，带错误码。
    Error(u8),
}

/// 解析 4 字节应答；帧头未知或校验和错误时返回 `None`（调用方按噪声丢弃）。
pub fn decode_reply(frame: [u8; 4]) -> Option<(u8, ControllerReply)> {
    let header = frame[0];
    if header != ACK_HEADER && header != ERROR_HEADER {
        return None;
    }
    if frame[3] != header.wrapping_add(frame[1]).wrapping_add(frame[2]) {
        return None;
    }
    let channel = frame[1];
    let state = frame[2];
    if header == ERROR_HEADER {
        return Some((channel, ControllerReply::Error(state)));
    }
    match state {
        0 => Some((channel, ControllerReply::State(false))),
        1 => Some((channel, ControllerReply::State(true))),
        _ => None,
    }
}

// ─── 通道校验 ────────────────────────────────────────────────────────────────

/// 一对控制器通道：EN（核心电源）与 FEL（按住 FEL / 短路 NOR 片选）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelPair {
    /// EN 通道。
    pub en: u8,
    /// FEL 通道。
    pub fel: u8,
}

impl ChannelPair {
    /// 通道必须在 1..=4 且互不相同（与参考主机的参数校验一致）。
    pub fn new(en: u8, fel: u8) -> Result<Self> {
        ensure!((MIN_CHANNEL..=MAX_CHANNEL).contains(&en), "控制器 EN 通道 {en} 超出 {MIN_CHANNEL}..={MAX_CHANNEL}");
        ensure!((MIN_CHANNEL..=MAX_CHANNEL).contains(&fel), "控制器 FEL 通道 {fel} 超出 {MIN_CHANNEL}..={MAX_CHANNEL}");
        ensure!(en != fel, "控制器 EN 通道与 FEL 通道不能相同（都是 {en}）");
        Ok(Self { en, fel })
    }

    /// 需要清理的通道（EN 在前）。
    pub fn channels(&self) -> [u8; 2] {
        [self.en, self.fel]
    }
}

// ─── 传输层 ──────────────────────────────────────────────────────────────────

/// 控制器串口最小能力集合。`read` 不应阻塞：没有数据时返回 `Ok(0)`。
pub trait ControllerLink {
    /// 写出全部字节。
    fn write_all(&mut self, data: &[u8]) -> Result<()>;
    /// 读取最多 `buf.len()` 字节；无数据时返回 `Ok(0)`。
    fn read(&mut self, buf: &mut [u8]) -> Result<usize>;
    /// 把待发数据推给硬件。
    fn flush(&mut self) -> Result<()>;
}

/// 生产用控制器串口：9600 8N1、无流控、DTR/RTS=false。
pub struct SerialControllerLink {
    port: Box<dyn serialport::SerialPort>,
}

impl SerialControllerLink {
    /// 打开控制口并设置 9600 8N1、无流控、DTR/RTS=false。
    pub fn open(port_name: &str) -> Result<Self> {
        let mut port = serialport::new(port_name, CONTROLLER_BAUD)
            .data_bits(serialport::DataBits::Eight)
            .parity(serialport::Parity::None)
            .stop_bits(serialport::StopBits::One)
            .flow_control(serialport::FlowControl::None)
            .timeout(Duration::from_millis(20))
            .open()
            .with_context(|| format!("打开 F101 控制器串口 {port_name} 失败"))?;
        port.write_data_terminal_ready(false).with_context(|| format!("设置 {port_name} DTR 失败"))?;
        port.write_request_to_send(false).with_context(|| format!("设置 {port_name} RTS 失败"))?;
        Ok(Self { port })
    }
}

impl ControllerLink for SerialControllerLink {
    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        self.port.write_all(data).context("写控制器串口失败")
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        match std::io::Read::read(&mut self.port, buf) {
            Ok(count) => Ok(count),
            // serialport 用 TimedOut 表示本轮没有数据。
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => Ok(0),
            Err(error) => Err(error).context("读控制器串口失败"),
        }
    }

    fn flush(&mut self) -> Result<()> {
        self.port.flush().context("flush 控制器串口失败")
    }
}

// ─── 时序 ────────────────────────────────────────────────────────────────────

/// 控制器时序：应答窗口、命令间隔、轮询间隔与各个保持时间。
///
/// 默认值全部来自参考主机（500 ms 应答窗口、20 ms 命令间隔）；测试可以缩短它们。
#[derive(Debug, Clone)]
pub struct ControllerTiming {
    /// 等一条有效应答的时间。
    pub reply: Duration,
    /// 两条命令之间的最小间隔。
    pub gap: Duration,
    /// 串口无数据时的轮询间隔。
    pub poll: Duration,
    /// UART 入口的 EN 脉冲长度。
    pub en_pulse: Duration,
    /// FEL 入口的 EN 关断保持时间。
    pub en_fel_hold: Duration,
    /// 释放 FEL 后的复查间隔。
    pub fel_release_settle: Duration,
    /// FEL 枚举轮询间隔。
    pub fel_poll: Duration,
}

impl Default for ControllerTiming {
    fn default() -> Self {
        Self {
            reply: Duration::from_millis(500),
            gap: Duration::from_millis(20),
            poll: Duration::from_millis(2),
            en_pulse: EN_PULSE,
            en_fel_hold: EN_FEL_HOLD,
            fel_release_settle: FEL_RELEASE_SETTLE,
            fel_poll: FEL_POLL,
        }
    }
}

// ─── 复位/清理抽象 ──────────────────────────────────────────────────────────

/// 顶层编排使用的复位能力：进入 UART（释放 FEL + EN 复位）、进入 FEL、释放所有用过的通道。
///
/// 抽成 trait 是为了让编排测试注入假控制器；生产实现是 [`Controller`]。
pub trait ResetControl {
    /// 进入 UART 模式：先释放 FEL，再 EN 脉冲 [`EN_PULSE`]。
    fn enter_uart(&mut self, en: u8, fel: u8, cancel: &AtomicBool) -> Result<()>;

    /// 进入 FEL：释放 FEL → EN ON → FEL ON → EN OFF → 轮询 `detect` → 释放 FEL 并复查 `detect`。
    ///
    /// `detect` 由上层提供（生产是 FEL 枚举 + 握手），必须只读，不做任何写操作。
    /// 它返回的可重试错误（枚举/打开/权限/占用/握手）在 `wait` 窗口内继续轮询，超时返回
    /// 最后一次错误；fatal（多设备歧义、选择器未命中）立即抛出——环境问题不能被折叠成
    /// 「一直没出现」。
    fn enter_fel(&mut self, en: u8, fel: u8, detect: &mut dyn FnMut() -> Result<bool>, wait: Duration, cancel: &AtomicBool) -> Result<()>;

    /// 释放所有操作过的通道；失败时返回汇总错误（主流程负责报告）。
    fn release_all(&mut self) -> Result<()>;

    /// 仍待释放的通道（按升序）。
    fn pending_channels(&self) -> Vec<u8>;
}

// ─── 控制器 ──────────────────────────────────────────────────────────────────

/// 外部光耦控制器。所有方法都在同一条串口上做「发一帧、等一帧」的同步交互。
pub struct Controller<L: ControllerLink = SerialControllerLink> {
    link: L,
    timing: ControllerTiming,
    /// 操作过、尚未确认释放的通道。
    touched: BTreeSet<u8>,
    /// 上一条命令的发送时刻，用于保证命令间隔。
    last_send: Option<Instant>,
}

impl Controller<SerialControllerLink> {
    /// 打开控制口（9600 8N1）。
    pub fn open(port_name: &str) -> Result<Self> {
        Ok(Self::with_link(SerialControllerLink::open(port_name)?))
    }
}

impl<L: ControllerLink> Controller<L> {
    /// 在任意链路上建立控制器会话（默认时序）。
    pub fn with_link(link: L) -> Self {
        Self::with_timing(link, ControllerTiming::default())
    }

    /// 在任意链路上建立控制器会话并指定时序（测试用短时序）。
    pub fn with_timing(link: L, timing: ControllerTiming) -> Self {
        Self {
            link,
            timing,
            touched: BTreeSet::new(),
            last_send: None,
        }
    }

    /// 底层链路（只读）。
    pub fn link(&self) -> &L {
        &self.link
    }

    /// 明确设置通道状态，并核对 ACK 回报的状态与命令一致。
    ///
    /// 失败时通道仍记入待清理集合：调用方之后必须走 [`Self::release_all`]。
    pub fn set(&mut self, channel: u8, on: bool) -> Result<bool> {
        self.touched.insert(channel);
        let operation = if on { OP_ON } else { OP_OFF };
        let state = self.command(channel, operation)?.context("ON/OFF 命令必须收到应答")?;
        ensure!(
            state == on,
            "控制器 CH{channel} 回报状态 {} 与命令 {} 不一致（ACK 不可信，按失败处理）",
            if state { "ON" } else { "OFF" },
            if on { "ON" } else { "OFF" }
        );
        Ok(state)
    }

    /// 查询通道状态（只读，不记入待清理集合）。
    pub fn query(&mut self, channel: u8) -> Result<bool> {
        self.command(channel, OP_QUERY)?.context("查询命令必须收到应答")
    }

    /// 发送一帧命令；ON/OFF/查询返回通道状态，兜底 OFF 返回 `None`。
    fn command(&mut self, channel: u8, operation: u8) -> Result<Option<bool>> {
        ensure!((MIN_CHANNEL..=MAX_CHANNEL).contains(&channel), "控制器通道 {channel} 超出 {MIN_CHANNEL}..={MAX_CHANNEL}");
        self.wait_gap();
        let frame = controller_frame(channel, operation);
        self.link.write_all(&frame).with_context(|| format!("发送控制器帧 {:02X?} 失败", frame))?;
        self.link.flush()?;
        self.last_send = Some(Instant::now());
        if operation == OP_FALLBACK_OFF {
            // 参考主机的兜底 OFF 只发不等 ACK，因此这里也无法确认硬件状态。
            return Ok(None);
        }

        let deadline = Instant::now() + self.timing.reply;
        let mut pending: Vec<u8> = Vec::with_capacity(16);
        loop {
            while pending.len() >= 4 {
                let window: [u8; 4] = pending[..4].try_into().expect("已检查长度");
                match decode_reply(window) {
                    Some((reply_channel, reply)) => {
                        pending.drain(..4);
                        if reply_channel != channel {
                            // 别的通道的应答：丢掉继续找本通道。
                            continue;
                        }
                        return match reply {
                            ControllerReply::Error(code) => {
                                bail!("控制器 CH{channel} 返回错误帧（代码 {code}），硬件状态未确认")
                            }
                            ControllerReply::State(on) => Ok(Some(on)),
                        };
                    }
                    // 帧头或校验不对：丢一个字节重新对齐。
                    None => {
                        pending.remove(0);
                    }
                }
            }
            if Instant::now() >= deadline {
                bail!("控制器 CH{channel} 未在 {} 毫秒内返回有效应答", self.timing.reply.as_millis());
            }
            let mut buffer = [0u8; 16];
            let count = self.link.read(&mut buffer)?;
            if count == 0 {
                std::thread::sleep(self.timing.poll);
            } else {
                pending.extend_from_slice(&buffer[..count]);
            }
        }
    }

    /// 保证两条命令之间的最小间隔。
    fn wait_gap(&mut self) {
        if let Some(last) = self.last_send {
            let ready = last + self.timing.gap;
            let now = Instant::now();
            if ready > now {
                std::thread::sleep(ready - now);
            }
        }
    }

    /// ON 保持 `hold`，随后一定释放；取消只影响返回值，不跳过释放。
    fn hold_then_release(&mut self, channel: u8, hold: Duration, cancel: &AtomicBool) -> Result<()> {
        self.set(channel, true).with_context(|| format!("拉低 CH{channel} 失败"))?;
        let cancelled = sleep_with_cancel(hold, cancel);
        self.set(channel, false).with_context(|| format!("释放 CH{channel} 失败"))?;
        if cancelled {
            bail!("用户取消（CH{channel} 已释放）");
        }
        Ok(())
    }
}

impl<L: ControllerLink> ResetControl for Controller<L> {
    fn enter_uart(&mut self, en: u8, fel: u8, cancel: &AtomicBool) -> Result<()> {
        let channels = ChannelPair::new(en, fel)?;
        check_cancel(cancel)?;
        // NOR 访问前必须松开 FEL（FEL 会短路 NOR 片选）。
        self.set(channels.fel, false).with_context(|| format!("释放 CH{} FEL 失败", channels.fel))?;
        // 参考主机 `flash_uart.py`：释放 FEL 后 EN 脉冲 500 ms。
        self.hold_then_release(channels.en, self.timing.en_pulse, cancel)
    }

    fn enter_fel(&mut self, en: u8, fel: u8, detect: &mut dyn FnMut() -> Result<bool>, wait: Duration, cancel: &AtomicBool) -> Result<()> {
        let channels = ChannelPair::new(en, fel)?;
        check_cancel(cancel)?;
        // 参考主机 `auto_fel.py enter`：先释放 FEL，再 EN ON 300 ms，FEL ON，EN OFF。
        self.set(channels.fel, false).with_context(|| format!("进入 FEL 前释放 CH{} 失败", channels.fel))?;
        self.set(channels.en, true).with_context(|| format!("拉低 CH{} EN 失败", channels.en))?;
        let cancelled = sleep_with_cancel(self.timing.en_fel_hold, cancel);
        let pressed = self.set(channels.fel, true).with_context(|| format!("按住 CH{} FEL 失败", channels.fel));
        let resumed = self.set(channels.en, false).with_context(|| format!("释放 CH{} EN 失败", channels.en));
        pressed?;
        resumed?;
        if cancelled {
            bail!("用户取消（CH{} 仍按住 FEL，清理阶段会释放用过的通道）", channels.fel);
        }

        let deadline = Instant::now() + wait;
        let mut last_error: Option<anyhow::Error> = None;
        loop {
            check_cancel(cancel)?;
            match detect() {
                Ok(true) => break,
                Ok(false) => {}
                // 枚举/打开/权限/占用/握手失败可能只是枚举竞态：窗口内继续轮询。
                Err(error) if is_retryable(&error) => last_error = Some(error),
                // 多设备歧义、选择器未命中：配置事实，立即上报。
                Err(error) => return Err(error),
            }
            if Instant::now() >= deadline {
                let message = format!(
                    "{} 秒内未检测到 F101 FEL 设备（1F3A:EFE8）：请检查 USB 数据线、CH{} 的 FEL 触点接线与 WinUSB 驱动",
                    wait.as_secs_f32(),
                    channels.fel
                );
                // 超时也要带上最后一次探测错误，不能只剩一句「没出现」。
                return Err(match last_error {
                    Some(error) => error.context(message),
                    None => anyhow::anyhow!(message),
                });
            }
            sleep_with_cancel(self.timing.fel_poll, cancel);
        }

        // FEL 触点会短路 NOR 片选，必须先松开再访问 NOR/继续刷机。
        self.set(channels.fel, false).with_context(|| format!("释放 CH{} FEL 失败", channels.fel))?;
        sleep_with_cancel(self.timing.fel_release_settle, cancel);
        check_cancel(cancel)?;
        match detect() {
            Ok(true) => {}
            Ok(false) => bail!("释放 CH{} 后 F101 FEL 设备消失：请检查 FEL 触点接线与目标 USB 供电，不能只靠 FEL 触点供电", channels.fel),
            // 复查失败也要说清是「探测失败」而不是「设备消失」。
            Err(error) if is_retryable(&error) => {
                return Err(error.context(format!("释放 CH{} 后复查 F101 FEL 设备失败", channels.fel)));
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn release_all(&mut self) -> Result<()> {
        let channels: Vec<u8> = self.touched.iter().copied().collect();
        let mut errors: Vec<String> = Vec::new();
        for channel in channels {
            // 每次 release_all 只尝试一次，避免失败通道在 Drop 里反复超时；
            // `set` 会重新登记通道，因此成功/失败都从集合里移除。
            let released = self.set(channel, false);
            self.touched.remove(&channel);
            if let Err(error) = released {
                errors.push(format!("CH{channel}: {error:#}"));
                // 没收到 ACK 不代表硬件没释放：再发一次无应答的兼容 OFF（状态仍未确认）。
                if let Err(fallback) = self.command(channel, OP_FALLBACK_OFF) {
                    errors.push(format!("CH{channel} 兜底 OFF 发送失败: {fallback:#}"));
                }
            }
        }
        ensure!(errors.is_empty(), "控制器通道释放未确认：{}", errors.join("；"));
        Ok(())
    }

    fn pending_channels(&self) -> Vec<u8> {
        self.touched.iter().copied().collect()
    }
}

impl<L: ControllerLink> Drop for Controller<L> {
    fn drop(&mut self) {
        if self.touched.is_empty() {
            return;
        }
        // Drop 里没有报告渠道：尽力清理，主流程用 `release_all` 显式报告失败。
        let _ = self.release_all();
    }
}

impl<L: ControllerLink> std::fmt::Debug for Controller<L> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("F101 Controller").field("touched", &self.touched).field("timing", &self.timing).finish()
    }
}

// ─── 辅助 ────────────────────────────────────────────────────────────────────

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("用户取消");
    }
    Ok(())
}

/// 可被取消打断的睡眠；返回是否在睡眠结束前收到取消。
fn sleep_with_cancel(duration: Duration, cancel: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(20)));
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    use super::*;

    fn fast_timing() -> ControllerTiming {
        ControllerTiming {
            reply: Duration::from_millis(20),
            gap: Duration::ZERO,
            poll: Duration::from_millis(1),
            en_pulse: Duration::from_millis(5),
            en_fel_hold: Duration::from_millis(5),
            fel_release_settle: Duration::from_millis(1),
            fel_poll: Duration::from_millis(1),
        }
    }

    /// 完整应答帧：`<帧头> <通道> <状态/错误码> <校验和>`。
    fn reply_frame(header: u8, channel: u8, state: u8) -> [u8; 4] {
        [header, channel, state, header.wrapping_add(channel).wrapping_add(state)]
    }

    /// 假控制器：记录每一帧，按脚本回 ACK/错误帧/噪声/不给应答。
    #[derive(Default)]
    struct FakeController {
        frames: Vec<[u8; 4]>,
        inbound: VecDeque<u8>,
        /// 逐帧脚本；用完后按 `force_state` / `silent` / `error_channel` 的默认行为应答。
        script: VecDeque<ReplyScript>,
        /// 默认 ACK 的状态（None 表示按命令给 1/0）。
        force_state: Option<u8>,
        /// 这些通道不应答。
        silent: Vec<u8>,
        /// 这些通道回错误帧（错误码）。
        error_channel: Option<(u8, u8)>,
    }

    #[derive(Debug, Clone, Copy)]
    enum ReplyScript {
        /// 先塞入一个别的通道的合法 ACK 和几个噪声字节，再正常应答。
        Noise,
    }

    impl FakeController {
        fn channel_frames(&self) -> Vec<(u8, u8)> {
            self.frames.iter().map(|frame| (frame[1], frame[2])).collect()
        }

        fn push(&mut self, bytes: &[u8]) {
            self.inbound.extend(bytes.iter().copied());
        }
    }

    impl ControllerLink for FakeController {
        fn write_all(&mut self, data: &[u8]) -> Result<()> {
            let frame: [u8; 4] = data.try_into().expect("控制器命令必须是 4 字节");
            assert_eq!(frame[0], FRAME_HEADER, "命令帧头错误");
            assert_eq!(frame[3], frame[0].wrapping_add(frame[1]).wrapping_add(frame[2]), "命令校验和错误");
            self.frames.push(frame);
            let channel = frame[1];
            let operation = frame[2];
            if operation == OP_FALLBACK_OFF {
                // 兼容兜底帧没有应答。
                return Ok(());
            }

            let scripted = self.script.pop_front();
            match scripted {
                Some(ReplyScript::Noise) => {
                    // 别的通道的 ACK + 噪声字节，都必须被跳过。
                    let foreign = reply_frame(ACK_HEADER, 1, 1);
                    self.push(&foreign);
                    self.push(&[0x00, 0xFF, 0x55, 0xA0]);
                    self.push(&reply_frame(ACK_HEADER, channel, if operation == OP_ON { 1 } else { 0 }));
                }
                None => {
                    if self.silent.contains(&channel) {
                        return Ok(());
                    }
                    if let Some((error_channel, code)) = self.error_channel {
                        if error_channel == channel {
                            self.push(&reply_frame(ERROR_HEADER, channel, code));
                            return Ok(());
                        }
                    }
                    let state = self.force_state.unwrap_or(if operation == OP_ON { 1 } else { 0 });
                    self.push(&reply_frame(ACK_HEADER, channel, state));
                }
            }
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

    /// 让测试在控制器 Drop 之后仍能检查记录。
    #[derive(Clone)]
    struct SharedController(Rc<RefCell<FakeController>>);

    impl ControllerLink for SharedController {
        fn write_all(&mut self, data: &[u8]) -> Result<()> {
            self.0.borrow_mut().write_all(data)
        }

        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            self.0.borrow_mut().read(buf)
        }

        fn flush(&mut self) -> Result<()> {
            self.0.borrow_mut().flush()
        }
    }

    fn controller(fake: FakeController) -> Controller<FakeController> {
        Controller::with_timing(fake, fast_timing())
    }

    fn no_cancel() -> AtomicBool {
        AtomicBool::new(false)
    }

    // ─── 帧格式 ───

    /// 参考主机 README 的固定向量：CH3 ON `A0 03 03 A6`、CH4 OFF `A0 04 02 A6`。
    #[test]
    fn frame_matches_reference_vectors() {
        assert_eq!(controller_frame(3, OP_ON), [0xA0, 0x03, 0x03, 0xA6]);
        assert_eq!(controller_frame(3, OP_OFF), [0xA0, 0x03, 0x02, 0xA5]);
        assert_eq!(controller_frame(4, OP_ON), [0xA0, 0x04, 0x03, 0xA7]);
        assert_eq!(controller_frame(4, OP_OFF), [0xA0, 0x04, 0x02, 0xA6]);
    }

    /// 应答解析必须校验帧头与校验和，并区分 ACK/错误帧。
    #[test]
    fn decode_reply_validates_header_and_checksum() {
        assert_eq!(decode_reply([0xB0, 4, 1, 0xB5]), Some((4, ControllerReply::State(true))));
        assert_eq!(decode_reply([0xB0, 4, 0, 0xB4]), Some((4, ControllerReply::State(false))));
        assert_eq!(decode_reply([0xE0, 4, 3, 0xE7]), Some((4, ControllerReply::Error(3))));
        // 未知帧头、坏校验、非法状态都按噪声丢弃。
        assert_eq!(decode_reply([0xA0, 4, 1, 0xA5]), None);
        assert_eq!(decode_reply([0xB0, 4, 1, 0x00]), None);
        assert_eq!(decode_reply([0xB0, 4, 7, 0xBB]), None);
    }

    #[test]
    fn channel_pair_rejects_duplicates_and_out_of_range() {
        assert_eq!(ChannelPair::new(3, 4).unwrap().channels(), [3, 4]);
        assert!(format!("{:#}", ChannelPair::new(3, 3).unwrap_err()).contains("不能相同"));
        assert!(format!("{:#}", ChannelPair::new(0, 4).unwrap_err()).contains("超出"));
        assert!(format!("{:#}", ChannelPair::new(3, 5).unwrap_err()).contains("超出"));
    }

    // ─── 命令与 ACK ───

    #[test]
    fn set_sends_expected_frame_and_checks_state() {
        let mut controller = controller(FakeController::default());
        assert!(controller.set(4, true).expect("ON 应答 ON"));
        assert!(!controller.set(4, false).expect("OFF 应答 OFF"));
        assert_eq!(controller.link().channel_frames(), vec![(4, OP_ON), (4, OP_OFF)]);
        assert_eq!(controller.pending_channels(), vec![4]);
    }

    /// ACK 状态与命令不符时必须报错，不能把「收到应答」当成「硬件已动作」。
    #[test]
    fn set_rejects_state_mismatch() {
        let fake = FakeController {
            force_state: Some(0),
            ..FakeController::default()
        };
        let mut controller = controller(fake);
        let err = format!("{:#}", controller.set(3, true).unwrap_err());
        assert!(err.contains("不一致"), "{err}");
        assert_eq!(controller.pending_channels(), vec![3], "失败也要记入待清理集合");
    }

    #[test]
    fn error_frame_is_reported() {
        let fake = FakeController {
            error_channel: Some((4, 7)),
            ..FakeController::default()
        };
        let mut controller = controller(fake);
        let err = format!("{:#}", controller.set(4, true).unwrap_err());
        assert!(err.contains("错误帧"), "{err}");
        assert!(err.contains("代码 7"), "{err}");
    }

    #[test]
    fn missing_reply_times_out() {
        let fake = FakeController {
            silent: vec![3],
            ..FakeController::default()
        };
        let mut controller = controller(fake);
        let err = format!("{:#}", controller.set(3, true).unwrap_err());
        assert!(err.contains("未在"), "{err}");
        assert!(err.contains("有效应答"), "{err}");
    }

    /// 噪声和其它通道的 ACK 必须被跳过，最终拿到本通道的应答。
    #[test]
    fn skips_noise_and_foreign_channel_replies() {
        let mut fake = FakeController::default();
        fake.script.push_back(ReplyScript::Noise);
        let mut controller = controller(fake);
        assert!(controller.set(4, true).expect("跳过噪声后应答 ON"));
        assert_eq!(controller.link().channel_frames(), vec![(4, OP_ON)]);
    }

    #[test]
    fn query_does_not_touch_channels() {
        let fake = FakeController {
            force_state: Some(0),
            ..FakeController::default()
        };
        let mut controller = controller(fake);
        assert!(!controller.query(3).expect("查询返回 OFF"));
        assert!(controller.pending_channels().is_empty(), "查询不算操作通道");
    }

    // ─── 动作序列 ───

    /// UART 入口：先释放 FEL，再 EN 脉冲（测试里缩短保持时间）。
    #[test]
    fn enter_uart_releases_fel_then_pulses_en() {
        let mut controller = controller(FakeController::default());
        controller.enter_uart(3, 4, &no_cancel()).expect("进入 UART 模式");
        assert_eq!(controller.link().channel_frames(), vec![(4, OP_OFF), (3, OP_ON), (3, OP_OFF)], "必须先松开 FEL，再 EN 脉冲");
        assert_eq!(controller.pending_channels(), vec![3, 4]);
    }

    /// FEL 入口：释放 FEL → EN ON → FEL ON → EN OFF → 轮询 → 释放 FEL → 复查。
    #[test]
    fn enter_fel_sequences_channels_and_verifies_release() {
        let mut controller = controller(FakeController::default());
        let mut polls = 0;
        let mut detect = || {
            polls += 1;
            Ok(polls >= 2)
        };
        controller.enter_fel(3, 4, &mut detect, Duration::from_millis(50), &no_cancel()).expect("进入 FEL");
        assert_eq!(
            controller.link().channel_frames(),
            vec![(4, OP_OFF), (3, OP_ON), (4, OP_ON), (3, OP_OFF), (4, OP_OFF)],
            "参考主机的 enter 顺序，最后必须松开 FEL"
        );
        assert!(polls >= 3, "松开后还要复查一次：{polls}");
    }

    /// 释放 FEL 后设备消失：必须报错，不能继续访问 NOR。
    #[test]
    fn enter_fel_fails_when_device_disappears_after_release() {
        let mut controller = controller(FakeController::default());
        let mut seen = 0;
        let mut detect = || {
            seen += 1;
            // 按住 FEL 时能枚举到（第一次轮询），释放后复查就不在了。
            Ok(seen == 1)
        };
        let err = format!("{:#}", controller.enter_fel(3, 4, &mut detect, Duration::from_millis(50), &no_cancel()).unwrap_err());
        assert!(err.contains("FEL 设备消失"), "{err}");
    }

    #[test]
    fn enter_fel_times_out_without_device() {
        let mut controller = controller(FakeController::default());
        let mut detect = || Ok(false);
        let err = format!("{:#}", controller.enter_fel(3, 4, &mut detect, Duration::from_millis(10), &no_cancel()).unwrap_err());
        assert!(err.contains("未检测到 F101 FEL 设备"), "{err}");
        assert!(err.contains("1F3A:EFE8"), "{err}");
    }

    /// 探测返回的 fatal 错误（多设备）必须立刻冒泡，不能当成「还没出现」继续轮询。
    #[test]
    fn enter_fel_propagates_detect_errors_immediately() {
        let mut controller = controller(FakeController::default());
        let mut polls = 0;
        let mut detect = || {
            polls += 1;
            Err(anyhow::Error::new(crate::f101::fel::FelProbeError::fatal(
                "检测到多个 F101 FEL 设备（1:2, 1:3），请用 bus:port 指定其中一个",
            )))
        };
        let err = format!("{:#}", controller.enter_fel(3, 4, &mut detect, Duration::from_secs(300), &no_cancel()).unwrap_err());
        assert!(err.contains("多个 F101 FEL 设备"), "{err}");
        assert_eq!(polls, 1, "错误必须只探测一次就返回：{polls}");
        // 失败也要把按住/释放过的通道留到清理阶段。
        assert_eq!(controller.pending_channels(), vec![3, 4]);
    }

    /// 可重试的探测失败（权限/占用/枚举竞态）必须在窗口内继续轮询，第一次失败后成功也要能进 FEL。
    #[test]
    fn enter_fel_retries_retryable_detect_errors_then_succeeds() {
        let mut controller = controller(FakeController::default());
        let mut polls = 0;
        let mut detect = || {
            polls += 1;
            if polls == 1 {
                Err(anyhow::Error::new(crate::f101::fel::FelProbeError::retryable(
                    "F101 FEL 设备已枚举但无法打开（权限/被占用）：打开 F101 USB 设备失败",
                )))
            } else {
                Ok(true)
            }
        };
        controller
            .enter_fel(3, 4, &mut detect, Duration::from_millis(500), &no_cancel())
            .expect("可重试失败之后必须能成功");
        assert_eq!(polls, 3, "第一次可重试失败后继续轮询，松开 FEL 后再复查一次：{polls}");
        assert_eq!(controller.link().channel_frames(), vec![(4, OP_OFF), (3, OP_ON), (4, OP_ON), (3, OP_OFF), (4, OP_OFF)]);
    }

    /// 一直可重试失败时，超时错误要带上最后一次探测错误。
    #[test]
    fn enter_fel_timeout_reports_last_retryable_error() {
        let mut controller = controller(FakeController::default());
        let mut detect = || {
            Err::<bool, _>(anyhow::Error::new(crate::f101::fel::FelProbeError::retryable(
                "F101 FEL 版本握手失败：USB 传输失败: 设备未就绪",
            )))
        };
        let err = format!("{:#}", controller.enter_fel(3, 4, &mut detect, Duration::from_millis(20), &no_cancel()).unwrap_err());
        assert!(err.contains("未检测到 F101 FEL 设备"), "{err}");
        assert!(err.contains("1F3A:EFE8"), "{err}");
        assert!(err.contains("版本握手失败"), "超时也要说明最后一次错误：{err}");
    }

    /// 取消不得跳过释放：EN 仍要拉回 OFF，并明确报「用户取消」。
    #[test]
    fn cancel_still_releases_held_channel() {
        let mut controller = controller(FakeController::default());
        let cancel = AtomicBool::new(true);
        let err = format!("{:#}", controller.hold_then_release(3, Duration::from_millis(5), &cancel).unwrap_err());
        assert!(err.contains("用户取消"), "{err}");
        assert_eq!(
            controller.link().channel_frames(),
            vec![(3, OP_ON), (3, OP_OFF)],
            "取消也必须先 ON 再 OFF，不能留下保持状态"
        );
    }

    // ─── 清理 ───

    #[test]
    fn release_all_sends_off_for_every_touched_channel() {
        let mut controller = controller(FakeController::default());
        controller.set(3, true).expect("EN ON");
        controller.set(4, true).expect("FEL ON");
        controller.release_all().expect("释放成功");
        assert_eq!(controller.link().channel_frames(), vec![(3, OP_ON), (4, OP_ON), (3, OP_OFF), (4, OP_OFF)], "按通道升序释放");
        assert!(controller.pending_channels().is_empty());
    }

    /// 释放失败要报告，并且仍然尝试发一次无应答的兼容 OFF。
    #[test]
    fn release_all_reports_errors_and_tries_fallback() {
        let mut controller = controller(FakeController::default());
        controller.set(3, true).expect("EN ON");
        // 之后所有命令都不再应答。
        controller.link.silent = vec![3];
        let err = format!("{:#}", controller.release_all().unwrap_err());
        assert!(err.contains("CH3"), "{err}");
        assert!(err.contains("释放未确认"), "{err}");
        let frames = controller.link().channel_frames();
        assert_eq!(frames.last(), Some(&(3, OP_FALLBACK_OFF)), "兜底 OFF 必须发出：{frames:?}");
    }

    /// Drop 是最后一道保险：即使调用方忘了 release_all，也会尽力 OFF。
    #[test]
    fn drop_releases_touched_channels() {
        let fake = Rc::new(RefCell::new(FakeController::default()));
        {
            let mut controller = Controller::with_timing(SharedController(fake.clone()), fast_timing());
            controller.set(4, true).expect("FEL ON");
        }
        assert_eq!(fake.borrow().channel_frames(), vec![(4, OP_ON), (4, OP_OFF)], "Drop 必须释放操作过的通道");
    }
}
