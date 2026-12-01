//! F101 原生 USB FEL 协议（与 Allwinner BROM 的 FEL 同源）。
//!
//! 帧格式严格按 xfel v1.4.0 `fel.c`：
//! - 每次传输先发 32 字节 AWUC 请求（magic "AWUC"、length、0x0c000000、request、
//!   length2、pad10），设备用 13 字节 AWUS 应答；
//! - FEL 命令是 16 字节请求（request/address/length/pad）；
//! - 单次 FEL 读写数据块不超过 65536 字节。
//!
//! 传输层通过 [`FelTransport`] 抽象，nusb 只出现在 [`FelUsb`] 里，测试可换成内存设备。

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use nusb::descriptors::TransferType;
use nusb::transfer::{Buffer, Bulk, In, Out, TransferError};
use nusb::{Device, DeviceInfo, Endpoint, Interface, MaybeFuture};

/// F101 的 USB VID。
pub const F101_VID: u16 = 0x1f3a;
/// F101 的 USB PID。
pub const F101_PID: u16 = 0xefe8;
/// F101 的 BROM chip id（FEL version 响应里的 id）。
pub const F101_CHIP_ID: u32 = 0x0019_3700;

/// AWUC 请求长度。
pub const AWUC_LEN: usize = 32;
/// AWUS 响应长度。
pub const AWUS_LEN: usize = 13;
/// FEL 请求长度。
pub const FEL_REQUEST_LEN: usize = 16;
/// FEL version 响应长度（`struct version`）。
pub const FEL_VERSION_LEN: usize = 32;
/// FEL 状态响应长度（xfel `read_fel_status` 读 8 字节）。
pub const FEL_STATUS_LEN: usize = 8;
/// 单次 FEL 传输的数据上限（xfel `fel_read`/`fel_write` 的 65536 分块）。
pub const FEL_MAX_XFER: usize = 0x10000;

/// AWUC request：写数据。
pub const REQUEST_WRITE: u16 = 0x12;
/// AWUC request：读数据。
pub const REQUEST_READ: u16 = 0x11;

/// FEL 命令：读取版本。
pub const FEL_VERSION: u16 = 0x001;
/// FEL 命令：写内存。
pub const FEL_WRITE: u16 = 0x101;
/// FEL 命令：执行。
pub const FEL_EXEC: u16 = 0x102;
/// FEL 命令：读内存。
pub const FEL_READ: u16 = 0x103;

/// AWUC 里固定的 unknown1 字段（xfel `usb_request_t.unknown1`）。
const AWUC_UNKNOWN: u32 = 0x0c00_0000;
const AWUC_MAGIC: &[u8] = b"AWUC";
const AWUS_MAGIC: &[u8] = b"AWUS";
/// 单次 USB Bulk 传输上限，与 xfel `usb_bulk_send` 的 128 KiB 分块一致。
const USB_BULK_CHUNK: usize = 128 * 1024;
/// 单次 USB 传输超时。
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(10);
/// 等待设备出现的轮询间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(200);

// ─── 帧编解码 ────────────────────────────────────────────────────────────────

/// 构造 32 字节 AWUC 请求（xfel `struct usb_request_t`，packed）。
pub fn awuc(request: u16, length: u32) -> [u8; AWUC_LEN] {
    let mut buf = [0u8; AWUC_LEN];
    buf[..AWUC_MAGIC.len()].copy_from_slice(AWUC_MAGIC);
    buf[8..12].copy_from_slice(&length.to_le_bytes());
    buf[12..16].copy_from_slice(&AWUC_UNKNOWN.to_le_bytes());
    buf[16..18].copy_from_slice(&request.to_le_bytes());
    buf[18..22].copy_from_slice(&length.to_le_bytes());
    buf
}

/// 校验 13 字节 AWUS 响应（xfel `read_usb_response` 的 magic 与长度校验）。
pub fn check_awus(resp: &[u8]) -> Result<()> {
    ensure!(resp.len() == AWUS_LEN, "FEL AWUS 响应长度应为 {AWUS_LEN} 字节，实际 {}", resp.len());
    ensure!(&resp[..AWUS_MAGIC.len()] == AWUS_MAGIC, "FEL AWUS 响应 magic 错误: {:02x?}", &resp[..AWUS_MAGIC.len()]);
    Ok(())
}

/// 构造 16 字节 FEL 请求（xfel `struct fel_request_t`，packed）。
pub fn fel_request(request: u16, address: u32, length: u32) -> [u8; FEL_REQUEST_LEN] {
    let mut buf = [0u8; FEL_REQUEST_LEN];
    buf[0..4].copy_from_slice(&(request as u32).to_le_bytes());
    buf[4..8].copy_from_slice(&address.to_le_bytes());
    buf[8..12].copy_from_slice(&length.to_le_bytes());
    buf
}

/// FEL version 响应（xfel `ctx->version`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FelVersion {
    /// BROM chip id，F101 为 0x00193700。
    pub id: u32,
    /// BROM 固件版本。
    pub firmware: u32,
    /// FEL 协议版本。
    pub protocol: u16,
    /// BROM 提供的临时 RAM 地址（xfel 的 scratchpad）。
    pub scratchpad: u32,
}

impl FelVersion {
    /// 解析 32 字节 version 响应：magic[8] + id + firmware + protocol + dflag +
    /// dlength + scratchpad + pad[8]。
    pub fn parse(data: &[u8]) -> Result<Self> {
        ensure!(data.len() == FEL_VERSION_LEN, "FEL version 响应长度应为 {FEL_VERSION_LEN} 字节，实际 {}", data.len());
        ensure!(&data[..AWUS_MAGIC.len()] == AWUS_MAGIC, "FEL version 响应 magic 错误: {:02x?}", &data[..AWUS_MAGIC.len()]);
        Ok(Self {
            id: u32::from_le_bytes([data[8], data[9], data[10], data[11]]),
            firmware: u32::from_le_bytes([data[12], data[13], data[14], data[15]]),
            protocol: u16::from_le_bytes([data[16], data[17]]),
            scratchpad: u32::from_le_bytes([data[20], data[21], data[22], data[23]]),
        })
    }

    /// 确认设备是 F101（chip id 0x00193700）。
    pub fn check_chip(&self) -> Result<()> {
        ensure!(
            self.id == F101_CHIP_ID,
            "F101 芯片 ID 不匹配：期望 0x{F101_CHIP_ID:08X}，实际 0x{:08X}（请确认设备处于 FEL 模式）",
            self.id
        );
        Ok(())
    }
}

// ─── 传输层抽象 ──────────────────────────────────────────────────────────────

/// FEL 的 USB Bulk 传输抽象：把 nusb 与协议编码彻底解耦。
pub trait FelTransport {
    /// Bulk OUT 发送全部字节；发送不完整视为错误。
    fn bulk_out(&mut self, data: &[u8]) -> Result<()>;
    /// Bulk IN 读取恰好 `len` 字节；短传输视为错误。
    fn bulk_in(&mut self, len: usize) -> Result<Vec<u8>>;
}

/// FEL 协议层：在任意 [`FelTransport`] 上实现 version/read/write/exec。
pub struct FelLink<T: FelTransport> {
    transport: T,
}

impl<T: FelTransport> FelLink<T> {
    /// 在给定传输上建立协议层。
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    /// 底层传输（只读）。
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// 底层传输（可变），供 SPI helper 直接复用同一条链路。
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// 取出底层传输。
    pub fn into_transport(self) -> T {
        self.transport
    }

    /// 读取 FEL 版本并返回（xfel `fel_version`）。
    pub fn version(&mut self) -> Result<FelVersion> {
        self.request(FEL_VERSION, 0, 0)?;
        let data = self.usb_read(FEL_VERSION_LEN).context("读取 FEL version 响应失败")?;
        self.status()?;
        FelVersion::parse(&data)
    }

    /// 写内存（自动按 65536 分块，xfel `fel_write`）。
    pub fn write(&mut self, address: u32, data: &[u8]) -> Result<()> {
        let mut offset = 0usize;
        while offset < data.len() {
            let end = (offset + FEL_MAX_XFER).min(data.len());
            let chunk_address = u32::try_from(address as usize + offset).context("FEL 写入地址溢出")?;
            self.write_raw(chunk_address, &data[offset..end])
                .with_context(|| format!("FEL 写入 0x{chunk_address:08X}（{} 字节）失败", end - offset))?;
            offset = end;
        }
        Ok(())
    }

    /// 读内存（自动按 65536 分块，xfel `fel_read`）。
    pub fn read(&mut self, address: u32, buf: &mut [u8]) -> Result<()> {
        let mut offset = 0usize;
        while offset < buf.len() {
            let end = (offset + FEL_MAX_XFER).min(buf.len());
            let chunk_address = u32::try_from(address as usize + offset).context("FEL 读取地址溢出")?;
            self.read_raw(chunk_address, &mut buf[offset..end])
                .with_context(|| format!("FEL 读取 0x{chunk_address:08X}（{} 字节）失败", end - offset))?;
            offset = end;
        }
        Ok(())
    }

    /// 执行指定地址的代码（xfel `fel_exec`）。
    pub fn exec(&mut self, address: u32) -> Result<()> {
        self.request(FEL_EXEC, address, 0)?;
        self.status()
    }

    /// 发送一个 FEL 请求帧（走 AWUC 写通道）。
    fn request(&mut self, request: u16, address: u32, length: u32) -> Result<()> {
        let frame = fel_request(request, address, length);
        self.usb_write(&frame)
    }

    /// xfel `usb_write`：AWUC(0x12, len) + 数据 + AWUS。
    fn usb_write(&mut self, data: &[u8]) -> Result<()> {
        let length = u32::try_from(data.len()).context("FEL 写入长度超出 32 位")?;
        self.transport.bulk_out(&awuc(REQUEST_WRITE, length))?;
        self.transport.bulk_out(data)?;
        self.read_awus()
    }

    /// xfel `usb_read`：AWUC(0x11, len) + 数据 + AWUS。
    fn usb_read(&mut self, len: usize) -> Result<Vec<u8>> {
        let length = u32::try_from(len).context("FEL 读取长度超出 32 位")?;
        self.transport.bulk_out(&awuc(REQUEST_READ, length))?;
        let data = self.transport.bulk_in(len)?;
        self.read_awus()?;
        Ok(data)
    }

    /// 读取并校验 13 字节 AWUS。
    fn read_awus(&mut self) -> Result<()> {
        let resp = self.transport.bulk_in(AWUS_LEN)?;
        check_awus(&resp)
    }

    /// xfel `read_fel_status`：读 8 字节状态（magic 已在 [`check_awus`] 校验）。
    fn status(&mut self) -> Result<()> {
        self.usb_read(FEL_STATUS_LEN)?;
        Ok(())
    }

    /// xfel `fel_write_raw`：请求 + 数据 + 状态。
    fn write_raw(&mut self, address: u32, data: &[u8]) -> Result<()> {
        let length = u32::try_from(data.len()).context("FEL 写入长度超出 32 位")?;
        self.request(FEL_WRITE, address, length)?;
        self.usb_write(data)?;
        self.status()
    }

    /// xfel `fel_read_raw`：请求 + 数据 + 状态。
    fn read_raw(&mut self, address: u32, buf: &mut [u8]) -> Result<()> {
        let length = u32::try_from(buf.len()).context("FEL 读取长度超出 32 位")?;
        self.request(FEL_READ, address, length)?;
        let data = self.usb_read(buf.len())?;
        buf.copy_from_slice(&data);
        self.status()
    }
}

// ─── nusb 实现 ───────────────────────────────────────────────────────────────

/// nusb 承载的 FEL 链路（1f3a:efe8 的 Bulk IN/OUT 端点）。
pub struct FelUsb {
    _device: Device,
    _interface: Interface,
    ep_out: Endpoint<Bulk, Out>,
    ep_in: Endpoint<Bulk, In>,
}

impl FelUsb {
    fn open(info: DeviceInfo) -> Result<Self> {
        let device = info.open().wait().context("打开 F101 USB 设备失败")?;
        let (interface_number, out_addr, in_addr) = {
            let config = device.active_configuration().context("读取 USB 配置描述符失败")?;
            config
                .interface_alt_settings()
                .find_map(|alt| {
                    let mut out_addr = None;
                    let mut in_addr = None;
                    for ep in alt.endpoints() {
                        if ep.transfer_type() != TransferType::Bulk {
                            continue;
                        }
                        if ep.address() & 0x80 == 0 {
                            out_addr = Some(ep.address());
                        } else {
                            in_addr = Some(ep.address());
                        }
                    }
                    out_addr.zip(in_addr).map(|(out, inp)| (alt.interface_number(), out, inp))
                })
                .context("F101 设备没有可用的 Bulk IN/OUT 端点")?
        };

        let interface = device
            .claim_interface(interface_number)
            .wait()
            .context("占用 F101 USB 接口失败（Linux 下检查 udev 权限）")?;
        let ep_out = interface.endpoint::<Bulk, Out>(out_addr).context("打开 Bulk OUT 端点失败")?;
        let ep_in = interface.endpoint::<Bulk, In>(in_addr).context("打开 Bulk IN 端点失败")?;
        Ok(Self {
            _device: device,
            _interface: interface,
            ep_out,
            ep_in,
        })
    }
}

impl FelTransport for FelUsb {
    fn bulk_out(&mut self, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(USB_BULK_CHUNK) {
            let completion = self.ep_out.transfer_blocking(Buffer::from(chunk), TRANSFER_TIMEOUT);
            completion.status.map_err(usb_error)?;
            ensure!(completion.actual_len == chunk.len(), "USB 发送长度不符: {} != {}", completion.actual_len, chunk.len());
        }
        Ok(())
    }

    fn bulk_in(&mut self, len: usize) -> Result<Vec<u8>> {
        ensure!(len > 0, "FEL 读取长度不能为 0");
        // usbfs 要求 IN 传输长度按端点最大包大小对齐；设备用短包返回实际长度。
        let packet = self.ep_in.max_packet_size().max(1);
        let request = len.div_ceil(packet) * packet;
        let completion = self.ep_in.transfer_blocking(Buffer::new(request), TRANSFER_TIMEOUT);
        completion.status.map_err(usb_error)?;
        ensure!(completion.actual_len == len, "USB 接收长度不符: {} != {len}（设备返回短传输）", completion.actual_len);
        let mut data = completion.buffer.into_vec();
        data.truncate(len);
        Ok(data)
    }
}

fn usb_error(err: TransferError) -> anyhow::Error {
    match err {
        TransferError::Disconnected => anyhow::anyhow!("F101 USB 设备已断开"),
        TransferError::Stall => anyhow::anyhow!("F101 USB 端点返回 STALL（设备可能未处于 FEL 模式）"),
        TransferError::Cancelled => anyhow::anyhow!("F101 USB 传输被取消"),
        other => anyhow::anyhow!("F101 USB 传输失败: {other}"),
    }
}

// ─── 探测错误分类 ────────────────────────────────────────────────────────────

/// FEL 探测失败的分类：`retryable` 在配置窗口内继续轮询，fatal 立即上报。
///
/// 多设备歧义、指定选择器未命中、chip id 不符都是确定的配置/环境事实，再轮询也不会变，
/// 必须立即报出来（多设备绝不能退化成「等满 120 秒也没出现」）。枚举失败、USB 打开失败
/// （权限/被占用）、版本握手与传输失败可能只是设备刚上电、udev/Windows 枚举竞态或驱动
/// 还没就绪，值得在窗口内继续等；权限错误同样允许重试。
///
/// 分类随 `anyhow` 错误链传播（[`is_retryable`] 能穿过 `.context()` 认出来）；没有分类
/// 标记的错误一律按 fatal 处理，避免把真正的错误静默折叠成「超时」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FelProbeError {
    retryable: bool,
    message: String,
}

impl FelProbeError {
    /// 窗口内可以继续轮询的失败。
    pub fn retryable(message: impl Into<String>) -> Self {
        Self {
            retryable: true,
            message: message.into(),
        }
    }

    /// 立即上报的失败：轮询不会改变结果。
    pub fn fatal(message: impl Into<String>) -> Self {
        Self {
            retryable: false,
            message: message.into(),
        }
    }

    /// 是否值得在窗口内继续轮询。
    pub fn is_retryable(&self) -> bool {
        self.retryable
    }

    /// 分类附带的说明（不含 anyhow 上下文）。
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for FelProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FelProbeError {}

/// 从 anyhow 错误链里取出探测分类（`.context()` 追加的上下文不影响结果）。
pub fn probe_error(error: &anyhow::Error) -> Option<&FelProbeError> {
    error.chain().find_map(|cause| cause.downcast_ref::<FelProbeError>())
}

/// 这个错误是否属于「窗口内继续轮询」的可重试失败。
///
/// 没有分类标记的错误返回 `false`：默认立即上报，不能被静默折叠成「等满超时」。
pub fn is_retryable(error: &anyhow::Error) -> bool {
    probe_error(error).is_some_and(FelProbeError::is_retryable)
}

/// 把底层错误标成可重试，并保留原始说明。
fn retryable_probe(context: &str, error: impl fmt::Display) -> anyhow::Error {
    FelProbeError::retryable(format!("{context}: {error:#}")).into()
}

/// 一个 `1F3A:EFE8` 都没有时的说明（等待中的正常状态，不是配置错误）。
fn missing_device_message() -> String {
    format!("未找到 F101 FEL 设备（{F101_VID:04x}:{F101_PID:04x}）；请确认设备处于 FEL/USB 下载模式")
}

// ─── 设备选择与等待 ──────────────────────────────────────────────────────────

/// 一个 F101 FEL 设备的物理位置（`bus:port`）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct UsbPort {
    bus: String,
    port_chain: Vec<u8>,
}

impl UsbPort {
    fn from_info(info: &DeviceInfo) -> Self {
        Self {
            bus: info.bus_id().to_string(),
            port_chain: info.port_chain().to_vec(),
        }
    }

    fn label(&self) -> String {
        format!("{}:{}", self.bus, self.port_chain.iter().map(u8::to_string).collect::<Vec<_>>().join("-"))
    }
}

/// `bus:port` 形式的 USB 选择器（如 `1:2-4-2`），与 D126 的选择器语义一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FelSelector {
    bus: String,
    port_chain: Vec<u8>,
}

impl FelSelector {
    /// 解析选择器；`None`、空串或 `auto` 表示自动选择。
    pub fn parse(value: Option<&str>) -> Result<Option<Self>> {
        let Some(value) = value.map(str::trim).filter(|text| !text.is_empty() && !text.eq_ignore_ascii_case("auto")) else {
            return Ok(None);
        };
        let (bus, ports) = value.split_once(':').with_context(|| format!("USB 选择器格式应为 bus:port（如 1:2-4-2），收到 {value}"))?;
        let port_chain = ports
            .split('-')
            .map(|part| part.parse::<u8>().with_context(|| format!("非法 USB 端口号: {part}")))
            .collect::<Result<Vec<_>>>()?;
        if bus.is_empty() || port_chain.is_empty() {
            bail!("USB 选择器格式应为 bus:port（如 1:2-4-2），收到 {value}");
        }
        Ok(Some(Self { bus: bus.to_string(), port_chain }))
    }

    fn matches(&self, port: &UsbPort) -> bool {
        port.bus == self.bus && port.port_chain == self.port_chain
    }

    fn label(&self) -> String {
        format!("{}:{}", self.bus, self.port_chain.iter().map(u8::to_string).collect::<Vec<_>>().join("-"))
    }
}

/// 在候选设备中挑一个：指定选择器必须命中，未指定时多设备直接拒绝。
///
/// 这里的失败都是 fatal（配置事实，轮询不会改变结果）。
fn select_port(selector: Option<&FelSelector>, ports: &[UsbPort]) -> Result<usize> {
    if ports.is_empty() {
        return Err(FelProbeError::fatal("没有可用的 F101 FEL 设备").into());
    }
    match selector {
        Some(selector) => ports.iter().position(|port| selector.matches(port)).ok_or_else(|| {
            let available: Vec<String> = ports.iter().map(UsbPort::label).collect();
            FelProbeError::fatal(format!("未找到指定的 F101 FEL 设备 {}（可用: {}）", selector.label(), available.join(", "))).into()
        }),
        None if ports.len() == 1 => Ok(0),
        None => {
            let available: Vec<String> = ports.iter().map(UsbPort::label).collect();
            Err(FelProbeError::fatal(format!("检测到多个 F101 FEL 设备（{}），请用 bus:port 指定其中一个", available.join(", "))).into())
        }
    }
}

fn f101_devices() -> Result<Vec<DeviceInfo>> {
    let devices = nusb::list_devices().wait().map_err(|error| retryable_probe("枚举 USB 设备失败", error))?;
    Ok(devices.filter(|info| info.vendor_id() == F101_VID && info.product_id() == F101_PID).collect())
}

/// 选中的设备；`Ok(None)` 表示现在一个 `1F3A:EFE8` 都没有（正常的等待条件）。
///
/// 枚举失败是可重试的；多设备歧义与选择器未命中是 fatal。
fn find_device(selector: Option<&FelSelector>) -> Result<Option<DeviceInfo>> {
    let devices = f101_devices()?;
    if devices.is_empty() {
        return Ok(None);
    }
    let ports: Vec<UsbPort> = devices.iter().map(UsbPort::from_info).collect();
    let index = select_port(selector, &ports)?;
    Ok(devices.into_iter().nth(index))
}

/// 只读探测 F101 FEL 是否在线（`1f3a:efe8` 枚举 + 版本握手），不做任何写操作。
///
/// 只有「一个 `1F3A:EFE8` 都枚举不到」返回 `Ok(false)`：那是正常的等待条件。
/// 其余失败的分类见 [`FelProbeError`]：枚举/打开（权限/占用）/握手是可重试的，
/// 多设备歧义与选择器未命中是 fatal。调用方用 [`is_retryable`] 决定「继续轮询」还是
/// 「立即上报」，绝不能都折叠成「等满窗口也没出现」。
pub fn fel_present(selector: Option<&str>) -> Result<bool> {
    let selector = FelSelector::parse(selector)?;
    let Some(info) = find_device(selector.as_ref())? else {
        return Ok(false);
    };
    FelDevice::connect(info)?;
    Ok(true)
}

/// 已完成 FEL 握手校验的 F101 设备（供上层编排复用）。
pub struct FelDevice {
    link: FelLink<FelUsb>,
    version: FelVersion,
}

impl FelDevice {
    /// 立即连接（不轮询）并校验 chip id。
    pub fn open(selector: Option<&str>) -> Result<Self> {
        let selector = FelSelector::parse(selector)?;
        let info = find_device(selector.as_ref())?.with_context(missing_device_message)?;
        Self::connect(info)
    }

    /// 轮询等待设备出现，最多等待 `timeout`，期间响应 `cancel`。
    ///
    /// 可重试失败（枚举/打开/权限/占用/握手）在窗口内继续轮询，超时返回最后一次错误；
    /// fatal（多设备歧义、选择器未命中、chip id 不符）立即返回，绝不等满窗口。
    pub fn wait(selector: Option<&str>, timeout: Duration, cancel: &AtomicBool) -> Result<Self> {
        let selector = FelSelector::parse(selector)?;
        poll_until(timeout, cancel, POLL_INTERVAL, || Self::try_open(selector.as_ref()))
    }

    /// 一次完整探测：枚举 → 选择 → 打开 → 握手。`Ok(None)` 表示现在没有设备。
    fn try_open(selector: Option<&FelSelector>) -> Result<Option<Self>> {
        let Some(info) = find_device(selector)? else {
            return Ok(None);
        };
        Self::connect(info).map(Some)
    }

    /// 打开并握手：打开（权限/占用）与握手（传输）失败都是可重试的枚举竞态。
    fn connect(info: DeviceInfo) -> Result<Self> {
        let usb = FelUsb::open(info).map_err(|error| retryable_probe("F101 FEL 设备已枚举但无法打开（权限/被占用）", error))?;
        Self::handshake(usb)
    }

    fn handshake(usb: FelUsb) -> Result<Self> {
        let mut link = FelLink::new(usb);
        let version = link.version().map_err(|error| retryable_probe("F101 FEL 版本握手失败", error))?;
        // 握手成功但 chip id 不是 F101：换多少个窗口都不会变，立即上报。
        version.check_chip().map_err(|error| FelProbeError::fatal(format!("{error:#}")))?;
        Ok(Self { link, version })
    }

    /// FEL version 信息。
    pub fn version(&self) -> &FelVersion {
        &self.version
    }

    /// 取出协议链路（供 SPI helper 接管同一条 USB 连接）。
    pub fn into_link(self) -> FelLink<FelUsb> {
        self.link
    }

    /// 协议链路（可变）。
    pub fn link_mut(&mut self) -> &mut FelLink<FelUsb> {
        &mut self.link
    }
}

impl fmt::Debug for FelDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FelDevice")
            .field("chip_id", &format_args!("0x{:08X}", self.version.id))
            .field("firmware", &format_args!("0x{:08X}", self.version.firmware))
            .field("protocol", &self.version.protocol)
            .finish()
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("用户取消");
    }
    Ok(())
}

/// 在 `timeout` 窗口内反复探测：`Ok(Some)` 立即返回，`Ok(None)` 与可重试错误继续轮询，
/// fatal 立即上报，超时返回最后一次错误。
fn poll_until<T>(timeout: Duration, cancel: &AtomicBool, interval: Duration, mut probe: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let deadline = Instant::now() + timeout;
    let mut last = anyhow::anyhow!(missing_device_message());
    loop {
        check_cancel(cancel)?;
        match probe() {
            Ok(Some(value)) => return Ok(value),
            Ok(None) => last = anyhow::anyhow!(missing_device_message()),
            // 多设备歧义/选择器未命中/chip id 不符：立即上报，不能变回「等满窗口」。
            Err(error) if !is_retryable(&error) => return Err(error),
            Err(error) => last = error,
        }
        if Instant::now() >= deadline {
            return Err(last).with_context(|| format!("等待 F101 FEL 设备超过 {} 秒", timeout.as_secs()));
        }
        std::thread::sleep(interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::f101::mock::MockFelDevice;

    // ─── 帧编解码 ───

    #[test]
    fn awuc_layout_matches_xfel() {
        let frame = awuc(REQUEST_WRITE, 0x1234);
        assert_eq!(frame.len(), 32);
        assert_eq!(&frame[..8], b"AWUC\0\0\0\0");
        assert_eq!(u32::from_le_bytes(frame[8..12].try_into().unwrap()), 0x1234);
        assert_eq!(u32::from_le_bytes(frame[12..16].try_into().unwrap()), 0x0c00_0000);
        assert_eq!(u16::from_le_bytes(frame[16..18].try_into().unwrap()), REQUEST_WRITE);
        assert_eq!(u32::from_le_bytes(frame[18..22].try_into().unwrap()), 0x1234);
        assert!(frame[22..].iter().all(|byte| *byte == 0));
        assert_eq!(awuc(REQUEST_READ, 0).len(), AWUC_LEN);
    }

    #[test]
    fn fel_request_layout_matches_xfel() {
        let frame = fel_request(FEL_WRITE, 0x0002_8000, 0x1234);
        assert_eq!(frame.len(), 16);
        assert_eq!(u32::from_le_bytes(frame[0..4].try_into().unwrap()), 0x101);
        assert_eq!(u32::from_le_bytes(frame[4..8].try_into().unwrap()), 0x0002_8000);
        assert_eq!(u32::from_le_bytes(frame[8..12].try_into().unwrap()), 0x1234);
        assert_eq!(u32::from_le_bytes(frame[12..16].try_into().unwrap()), 0);
        assert_eq!((FEL_VERSION, FEL_WRITE, FEL_EXEC, FEL_READ), (0x001, 0x101, 0x102, 0x103));
        assert_eq!(FEL_MAX_XFER, 65536);
    }

    #[test]
    fn awus_requires_magic_and_exact_length() {
        assert!(check_awus(b"AWUS\0\0\0\0\0\0\0\0\0").is_ok());
        let err = format!("{:#}", check_awus(b"AWUX\0\0\0\0\0\0\0\0\0").unwrap_err());
        assert!(err.contains("magic"), "{err}");
        let err = format!("{:#}", check_awus(b"AWUS").unwrap_err());
        assert!(err.contains("长度"), "{err}");
    }

    #[test]
    fn version_parse_reads_fields_and_checks_chip() {
        let mut raw = [0u8; FEL_VERSION_LEN];
        raw[..8].copy_from_slice(b"AWUS\0\0\0\0");
        raw[8..12].copy_from_slice(&F101_CHIP_ID.to_le_bytes());
        raw[12..16].copy_from_slice(&0x0000_1234u32.to_le_bytes());
        raw[16..18].copy_from_slice(&1u16.to_le_bytes());
        raw[20..24].copy_from_slice(&0x0002_0000u32.to_le_bytes());
        let version = FelVersion::parse(&raw).expect("parse");
        assert_eq!(version.id, F101_CHIP_ID);
        assert_eq!(version.firmware, 0x1234);
        assert_eq!(version.protocol, 1);
        assert_eq!(version.scratchpad, 0x0002_0000);
        version.check_chip().expect("F101 chip id");

        let err = format!("{:#}", FelVersion::parse(&raw[..16]).unwrap_err());
        assert!(err.contains("长度"), "{err}");
        let mut bad_magic = raw;
        bad_magic[0] = b'X';
        assert!(format!("{:#}", FelVersion::parse(&bad_magic).unwrap_err()).contains("magic"));
    }

    #[test]
    fn version_check_rejects_other_chip_id() {
        let mut raw = [0u8; FEL_VERSION_LEN];
        raw[..8].copy_from_slice(b"AWUS\0\0\0\0");
        raw[8..12].copy_from_slice(&0x0019_3701u32.to_le_bytes());
        let err = format!("{:#}", FelVersion::parse(&raw).unwrap().check_chip().unwrap_err());
        assert!(err.contains("ID 不匹配"), "{err}");
        assert!(err.contains("0x00193700"), "{err}");
    }

    #[test]
    fn selector_parses_bus_and_port_chain() {
        let selector = FelSelector::parse(Some("1:2-4-2")).unwrap().unwrap();
        assert_eq!(selector.bus, "1");
        assert_eq!(selector.port_chain, vec![2, 4, 2]);
        assert_eq!(selector.label(), "1:2-4-2");
        assert!(FelSelector::parse(None).unwrap().is_none());
        assert!(FelSelector::parse(Some("")).unwrap().is_none());
        assert!(FelSelector::parse(Some(" auto ")).unwrap().is_none());
        assert!(FelSelector::parse(Some("1:")).is_err());
        assert!(FelSelector::parse(Some(":2")).is_err());
        assert!(FelSelector::parse(Some("1:x")).is_err());
        assert!(FelSelector::parse(Some("no-colon")).is_err());
    }

    fn port(bus: &str, chain: &[u8]) -> UsbPort {
        UsbPort {
            bus: bus.to_string(),
            port_chain: chain.to_vec(),
        }
    }

    #[test]
    fn select_port_rejects_multiple_devices_without_selector() {
        let error = select_port(None, &[port("1", &[2]), port("1", &[3])]).unwrap_err();
        let err = format!("{error:#}");
        assert!(err.contains("多个 F101 FEL 设备"), "{err}");
        assert!(err.contains("1:2") && err.contains("1:3"), "{err}");
        assert!(!is_retryable(&error), "多设备歧义是 fatal，必须立即上报，不能轮询到超时");
        assert_eq!(select_port(None, &[port("1", &[2])]).unwrap(), 0);
        assert!(!is_retryable(&select_port(None, &[]).unwrap_err()));
    }

    #[test]
    fn select_port_honours_selector() {
        let ports = [port("1", &[2]), port("2", &[4, 1])];
        let selector = FelSelector::parse(Some("2:4-1")).unwrap();
        assert_eq!(select_port(selector.as_ref(), &ports).unwrap(), 1);
        let selector = FelSelector::parse(Some("3:1")).unwrap();
        let error = select_port(selector.as_ref(), &ports).unwrap_err();
        let err = format!("{error:#}");
        assert!(err.contains("未找到指定"), "{err}");
        assert!(err.contains("2:4-1"), "{err}");
        assert!(!is_retryable(&error), "选择器未命中是 fatal");
    }

    // ─── 探测错误分类 ───

    /// 分类必须穿过 anyhow 的 `.context()`：fatal 与 retryable 各自保持身份，
    /// 没有标记的错误默认 fatal。
    #[test]
    fn probe_classification_survives_context() {
        let fatal = anyhow::Error::new(FelProbeError::fatal("检测到多个 F101 FEL 设备（1:2, 1:3）")).context("控制器进入 FEL 失败");
        assert!(!is_retryable(&fatal));
        assert!(format!("{fatal:#}").contains("多个 F101 FEL 设备"), "{fatal:#}");

        let retryable = anyhow::Error::new(FelProbeError::retryable("USB 打开失败（权限/被占用）")).context("控制器进入 FEL 失败");
        assert!(is_retryable(&retryable));
        assert_eq!(probe_error(&retryable).map(FelProbeError::message), Some("USB 打开失败（权限/被占用）"));

        assert!(!is_retryable(&anyhow::anyhow!("普通错误")), "没有分类标记的错误一律按 fatal 处理");
    }

    /// 窗口内第一次可重试失败后成功：必须继续轮询，而不是把错误直接抛出去。
    #[test]
    fn poll_until_retries_retryable_failure_then_succeeds() {
        let mut calls = 0;
        let value = poll_until(Duration::from_millis(200), &AtomicBool::new(false), Duration::from_millis(1), || {
            calls += 1;
            if calls == 1 {
                Err(FelProbeError::retryable("F101 FEL 版本握手失败：USB 传输失败").into())
            } else {
                Ok(Some(7u32))
            }
        })
        .expect("可重试失败之后成功");
        assert_eq!(value, 7);
        assert_eq!(calls, 2);
    }

    /// fatal 只探测一次就返回，绝不等到超时。
    #[test]
    fn poll_until_returns_fatal_immediately() {
        let mut calls = 0;
        let started = Instant::now();
        let error = poll_until(Duration::from_secs(30), &AtomicBool::new(false), Duration::from_millis(1), || {
            calls += 1;
            Err::<Option<u32>, anyhow::Error>(FelProbeError::fatal("检测到多个 F101 FEL 设备（1:2, 1:3）").into())
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("多个 F101 FEL 设备"), "{error:#}");
        assert_eq!(calls, 1, "fatal 只能探测一次");
        assert!(started.elapsed() < Duration::from_secs(5), "fatal 不能等满窗口：{:?}", started.elapsed());
    }

    /// 超时要返回最后一次错误，而不是笼统的「未找到」。
    #[test]
    fn poll_until_timeout_returns_last_error() {
        let error = poll_until(Duration::from_millis(20), &AtomicBool::new(false), Duration::from_millis(1), || {
            Err::<Option<u32>, anyhow::Error>(FelProbeError::retryable("F101 FEL 设备已枚举但无法打开（权限/被占用）").into())
        })
        .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("等待 F101 FEL 设备超过"), "{text}");
        assert!(text.contains("无法打开（权限/被占用）"), "必须带上最后一次错误：{text}");
    }

    /// 一直没有设备时的超时说明仍然是「未找到 1F3A:EFE8」。
    #[test]
    fn poll_until_timeout_reports_missing_device() {
        let error = poll_until(Duration::from_millis(10), &AtomicBool::new(false), Duration::from_millis(1), || {
            Ok::<Option<u32>, anyhow::Error>(None)
        })
        .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("未找到 F101 FEL 设备（1f3a:efe8）"), "{text}");
    }

    /// 选择器格式错误必须在枚举 USB 之前就报错：探测不能把它变成「没有设备」。
    #[test]
    fn fel_present_rejects_bad_selector_before_touching_usb() {
        let err = format!("{:#}", fel_present(Some("no-colon")).unwrap_err());
        assert!(err.contains("USB 选择器"), "{err}");
        let err = format!("{:#}", fel_present(Some("1:x")).unwrap_err());
        assert!(err.contains("非法 USB 端口号"), "{err}");
    }

    fn mock_link(size: usize) -> FelLink<MockFelDevice> {
        FelLink::new(MockFelDevice::new(size))
    }

    #[test]
    fn version_reads_chip_id_through_mock_transport() {
        let mut link = mock_link(0x1000);
        let version = link.version().expect("version");
        assert_eq!(version.id, F101_CHIP_ID);
        version.check_chip().expect("chip id");
        assert_eq!(link.transport().frames.len(), 3, "写请求、读数据、状态读各一次 AWUC");
        assert_eq!(link.transport().commands(), vec![FEL_VERSION as u32]);
    }

    #[test]
    fn write_and_read_chunk_at_64k() {
        let payload: Vec<u8> = (0..70000u32).map(|index| (index % 251) as u8).collect();
        let mut link = mock_link(0x40000);
        link.write(0x100, &payload).expect("write");
        assert_eq!(link.transport().payloads.iter().map(Vec::len).collect::<Vec<_>>(), vec![65536, 4464]);
        assert_eq!(&link.transport().memory[0x100..0x100 + payload.len()], payload.as_slice());
        assert_eq!(link.transport().commands().iter().filter(|cmd| **cmd == FEL_WRITE as u32).count(), 2);

        let mut readback = vec![0u8; payload.len()];
        link.read(0x100, &mut readback).expect("read");
        assert_eq!(readback, payload);
        assert_eq!(link.transport().commands().iter().filter(|cmd| **cmd == FEL_READ as u32).count(), 2);
    }

    #[test]
    fn exec_sends_address_and_waits_status() {
        let mut link = mock_link(0x1000);
        link.exec(0x0002_8000).expect("exec");
        let frames = &link.transport().requests;
        assert_eq!(frames.len(), 1);
        assert_eq!(u32::from_le_bytes(frames[0][0..4].try_into().unwrap()), FEL_EXEC as u32);
        assert_eq!(u32::from_le_bytes(frames[0][4..8].try_into().unwrap()), 0x0002_8000);
        assert_eq!(u32::from_le_bytes(frames[0][8..12].try_into().unwrap()), 0);
    }

    #[test]
    fn short_read_is_reported() {
        let mut link = mock_link(0x1000);
        link.transport_mut().short_read = Some(4);
        let err = format!("{:#}", link.version().unwrap_err());
        assert!(err.contains("长度"), "{err}");
    }

    #[test]
    fn bad_awus_magic_is_reported() {
        let mut link = mock_link(0x1000);
        link.transport_mut().corrupt_awus = true;
        let err = format!("{:#}", link.version().unwrap_err());
        assert!(err.contains("magic"), "{err}");
    }

    #[test]
    fn write_error_reports_target_address() {
        let mut link = mock_link(0x1000);
        link.transport_mut().corrupt_awus = true;
        let err = format!("{:#}", link.write(0x0002_8000, &[1, 2, 3]).unwrap_err());
        assert!(err.contains("0x00028000"), "{err}");
    }
}
