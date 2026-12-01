//! F101 的 SPI NOR 访问（通过 FEL 加载的 SPI helper）。
//!
//! SPI helper 的协议与 xfel v1.4.0 `fel.c` / `spinor.c` 保持一致：
//! - helper 机器码写到 [`HELPER_ADDR`]，命令缓冲写 [`COMMAND_ADDR`] 并 `exec`；
//! - 数据交换缓冲在 [`SWAP_ADDR`]（[`SWAP_LEN`] 字节），命令缓冲上限 [`COMMAND_MAX`]；
//! - 识别顺序与 xfel 相同：先读 SFDP 基本参数表，失败再退回 JEDEC ID 表；
//! - 擦除按「尽量大的块」从 256K → 64K → 32K → 4K 依次尝试，与 `spinor_helper_erase` 一致。
//!
//! 与 xfel 的唯一差别：单条 PROG 命令额外按 NOR 页大小（256 字节）截断，避免
//! 跨页写入时地址在芯片内部回卷；其余命令字节序列逐字节对齐参考实现。

use anyhow::{bail, ensure, Context, Result};

use super::fel::{FelLink, FelTransport};
use super::payload::{COMMAND_ADDR, COMMAND_MAX, HELPER_ADDR, HELPER_PAYLOAD, SWAP_ADDR, SWAP_LEN};

// ─── xfel v1.4.0 fel.h 的 SPI helper 命令 ────────────────────────────────────

const SPI_CMD_END: u8 = 0x00;
const SPI_CMD_INIT: u8 = 0x01;
const SPI_CMD_SELECT: u8 = 0x02;
const SPI_CMD_DESELECT: u8 = 0x03;
const SPI_CMD_FAST: u8 = 0x04;
const SPI_CMD_TXBUF: u8 = 0x05;
const SPI_CMD_RXBUF: u8 = 0x06;
const SPI_CMD_SPINOR_WAIT: u8 = 0x07;

// ─── xfel v1.4.0 spinor.c 的 SPI NOR 指令 ───────────────────────────────────

const OPCODE_SFDP: u8 = 0x5a;
const OPCODE_RDID: u8 = 0x9f;
const OPCODE_WRSR: u8 = 0x01;
const OPCODE_WREN: u8 = 0x06;
const OPCODE_READ: u8 = 0x03;
const OPCODE_PROG: u8 = 0x02;
const OPCODE_E4K: u8 = 0x20;
const OPCODE_E32K: u8 = 0x52;
const OPCODE_E64K: u8 = 0xd8;
const OPCODE_ENTER_4B: u8 = 0xb7;

/// 单个擦除块大小常量（与 spinor.c 的 `esize` 分支一致）。
const ERASE_4K: u32 = 4096;
const ERASE_32K: u32 = 32 * 1024;
const ERASE_64K: u32 = 64 * 1024;
const ERASE_256K: u32 = 256 * 1024;

/// 单次 FEL 读写的分块上限（`spinor_read`/`spinor_write` 的 65536）。
const MAX_TRANSFER: usize = 0x10000;
/// 单次擦除循环的上限（`spinor_erase` 的 262144）。
const MAX_ERASE_CHUNK: u64 = 262144;
/// SFDP 最多读取的参数头数量（`SFDP_MAX_NPH`）。
const SFDP_MAX_NPH: usize = 6;
/// SFDP 头长度（`struct sfdp_header_t`）。
const SFDP_HEADER_LEN: usize = 8;
/// SFDP 参数头长度（`struct sfdp_parameter_header_t`）。
const SFDP_PARAM_HEADER_LEN: usize = 8;
/// SFDP 基本参数表缓存长度（xfel `table[16 * 4]`，足够覆盖第 11 个 dword）。
const SFDP_BASIC_MAX: usize = 64;
/// SPI NOR 常见页大小；单条 PROG 不超过一页。
const NOR_PAGE_SIZE: usize = 256;
/// 一条写入命令的固定长度（SELECT/FAST+WREN/DESELECT/SELECT/TXBUF/DESELECT/SELECT/WAIT/DESELECT）。
const WRITE_COMMAND_LEN: usize = 19;
/// 支持的 SPI NOR 容量上限（256 MiB）。
const MAX_CAPACITY: u64 = 256 * 1024 * 1024;

// ─── SPI NOR 信息 ───────────────────────────────────────────────────────────

/// 识别出的 SPI NOR 参数（字段含义与 xfel `struct spinor_info_t` 一致）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpinorInfo {
    pub name: &'static str,
    pub id: u32,
    pub capacity: u64,
    pub block_size: u32,
    pub address_length: u8,
    pub opcode_read: u8,
    pub opcode_write: u8,
    pub opcode_write_enable: u8,
    pub opcode_erase_4k: u8,
    pub opcode_erase_32k: u8,
    pub opcode_erase_64k: u8,
    pub opcode_erase_256k: u8,
    pub write_granularity: u32,
}

impl SpinorInfo {
    /// 可用的最小擦除块（与 spinor.c 的 esize 选择顺序一致）。
    pub(crate) fn erase_sector_size(&self) -> Option<u32> {
        if self.opcode_erase_4k != 0 {
            Some(ERASE_4K)
        } else if self.opcode_erase_32k != 0 {
            Some(ERASE_32K)
        } else if self.opcode_erase_64k != 0 {
            Some(ERASE_64K)
        } else if self.opcode_erase_256k != 0 {
            Some(ERASE_256K)
        } else {
            None
        }
    }

    /// 由 SFDP 基本参数表推导参数（逐字段对齐 `spinor_info` 的 SFDP 分支）。
    fn from_sfdp(basic: &SfdpBasic) -> Result<Self> {
        let dword = |index: usize| -> u32 {
            let offset = index * 4;
            u32::from_le_bytes([basic.table[offset], basic.table[offset + 1], basic.table[offset + 2], basic.table[offset + 3]])
        };

        // 第 2 个 dword：容量（bit31 = 1 时按 2^(n-3) 编码）。
        let density = dword(1);
        let capacity = if density & 0x8000_0000 != 0 {
            let exponent = density & 0x7fff_ffff;
            ensure!(exponent >= 3, "SFDP 容量字段异常: 0x{density:08X}");
            let shift = exponent - 3;
            ensure!(shift <= 32, "SFDP 容量字段异常: 0x{density:08X}");
            1u64 << shift
        } else {
            (u64::from(density) + 1) >> 3
        };

        // 第 1 个 dword：地址长度、4K 擦除指令、写入粒度。
        let first = dword(0);
        let address_length = if capacity <= 16 * 1024 * 1024 && ((first >> 17) & 0x3) != 0x2 { 3 } else { 4 };
        let mut opcode_erase_4k = if (first & 0x3) == 0x1 { ((first >> 8) & 0xff) as u8 } else { 0 };
        let mut opcode_erase_32k = 0u8;
        let mut opcode_erase_64k = 0u8;
        let mut opcode_erase_256k = 0u8;

        // 第 8、9 个 dword：擦除指令类型（12=4K、15=32K、16=64K、18=256K）。
        for index in [7usize, 8usize] {
            let value = dword(index);
            match (value & 0xff) as u8 {
                12 => opcode_erase_4k = ((value >> 8) & 0xff) as u8,
                15 => opcode_erase_32k = ((value >> 8) & 0xff) as u8,
                16 => opcode_erase_64k = ((value >> 8) & 0xff) as u8,
                18 => opcode_erase_256k = ((value >> 8) & 0xff) as u8,
                _ => {}
            }
            match ((value >> 16) & 0xff) as u8 {
                12 => opcode_erase_4k = ((value >> 24) & 0xff) as u8,
                15 => opcode_erase_32k = ((value >> 24) & 0xff) as u8,
                16 => opcode_erase_64k = ((value >> 24) & 0xff) as u8,
                18 => opcode_erase_256k = ((value >> 24) & 0xff) as u8,
                _ => {}
            }
        }

        let block_size = if opcode_erase_4k != 0 {
            ERASE_4K
        } else if opcode_erase_32k != 0 {
            ERASE_32K
        } else if opcode_erase_64k != 0 {
            ERASE_64K
        } else if opcode_erase_256k != 0 {
            ERASE_256K
        } else {
            0
        };

        // 写入粒度：major=1 && minor<5 用 dword1 的 bit2；minor>=5 用第 11 个 dword。
        let write_granularity = if basic.major == 1 && basic.minor < 5 {
            if (first >> 2) & 0x1 != 0 {
                64
            } else {
                1
            }
        } else if basic.major == 1 {
            let value = dword(10);
            1u32 << ((value >> 4) & 0xf)
        } else {
            0
        };

        Ok(Self {
            name: "SFDP",
            id: 0,
            capacity,
            block_size,
            address_length,
            opcode_read: OPCODE_READ,
            opcode_write: OPCODE_PROG,
            opcode_write_enable: OPCODE_WREN,
            opcode_erase_4k,
            opcode_erase_32k,
            opcode_erase_64k,
            opcode_erase_256k,
            write_granularity,
        })
    }

    /// 测试用的最小合法参数（只看容量与 4K 擦除）。
    #[cfg(test)]
    pub(crate) fn for_test(capacity: u64) -> Self {
        Self {
            name: "TEST",
            id: 0,
            capacity,
            block_size: ERASE_4K,
            address_length: if capacity <= 16 * 1024 * 1024 { 3 } else { 4 },
            opcode_read: OPCODE_READ,
            opcode_write: OPCODE_PROG,
            opcode_write_enable: OPCODE_WREN,
            opcode_erase_4k: OPCODE_E4K,
            opcode_erase_32k: 0,
            opcode_erase_64k: 0,
            opcode_erase_256k: 0,
            write_granularity: 256,
        }
    }
}

/// JEDEC ID 回落表（与 xfel `spinor_infos[]` 一致）。
struct JedecEntry {
    name: &'static str,
    id: u32,
    capacity: u64,
    block_size: u32,
    address_length: u8,
    write_granularity: u32,
}

const JEDEC_TABLE: [JedecEntry; 4] = [
    JedecEntry {
        name: "W25X40",
        id: 0xef_3013,
        capacity: 512 * 1024,
        block_size: ERASE_4K,
        address_length: 3,
        write_granularity: 256,
    },
    JedecEntry {
        name: "W25Q128JVEIQ",
        id: 0xef_c018,
        capacity: 16 * 1024 * 1024,
        block_size: ERASE_4K,
        address_length: 3,
        write_granularity: 256,
    },
    JedecEntry {
        name: "W25Q256JVEIQ",
        id: 0xef_4019,
        capacity: 32 * 1024 * 1024,
        block_size: ERASE_4K,
        address_length: 4,
        write_granularity: 256,
    },
    JedecEntry {
        name: "GD25D10B",
        id: 0xc8_4011,
        capacity: 128 * 1024,
        block_size: ERASE_4K,
        address_length: 3,
        write_granularity: 256,
    },
];

impl JedecEntry {
    fn to_info(&self) -> SpinorInfo {
        SpinorInfo {
            name: self.name,
            id: self.id,
            capacity: self.capacity,
            block_size: self.block_size,
            address_length: self.address_length,
            opcode_read: OPCODE_READ,
            opcode_write: OPCODE_PROG,
            opcode_write_enable: OPCODE_WREN,
            opcode_erase_4k: OPCODE_E4K,
            opcode_erase_32k: OPCODE_E32K,
            opcode_erase_64k: OPCODE_E64K,
            opcode_erase_256k: 0,
            write_granularity: self.write_granularity,
        }
    }
}

// ─── SPI helper 抽象 ────────────────────────────────────────────────────────

/// FEL SPI helper 的抽象：执行命令缓冲 + 读写交换缓冲。
///
/// 把「命令怎么组」与「命令怎么送到芯片」隔开，测试可以直接检查命令字节。
pub(crate) trait FelSpi {
    /// 交换缓冲地址（xfel swapbuf）。
    fn swap_addr(&self) -> u32;
    /// 交换缓冲长度（xfel swaplen）。
    fn swap_len(&self) -> usize;
    /// 命令缓冲上限（xfel cmdlen）。
    fn command_max(&self) -> usize;
    /// 把命令缓冲写到 helper 并执行（xfel `chip_spi_run`）。
    fn run_commands(&mut self, cmd: &[u8]) -> Result<()>;
    /// 写交换缓冲（xfel `fel_write(swapbuf, ...)`）。
    fn write_swap(&mut self, data: &[u8]) -> Result<()>;
    /// 读交换缓冲（xfel `fel_read(swapbuf, ...)`）。
    fn read_swap(&mut self, buf: &mut [u8]) -> Result<()>;
}

/// 命令缓冲的通用校验：非空、不超上限、以 SPI_CMD_END 结尾。
fn check_command_buffer(cmd: &[u8], command_max: usize) -> Result<()> {
    ensure!(!cmd.is_empty(), "SPI 命令缓冲不能为空");
    ensure!(cmd.len() <= command_max, "SPI 命令缓冲 {} 字节超过上限 {command_max} 字节", cmd.len());
    ensure!(cmd.last() == Some(&SPI_CMD_END), "SPI 命令缓冲必须以 SPI_CMD_END 结尾");
    Ok(())
}

/// 真正的 FEL SPI helper：加载 payload 后所有操作都走 FEL。
pub(crate) struct SpiHelper<T: FelTransport> {
    link: FelLink<T>,
}

impl<T: FelTransport> SpiHelper<T> {
    /// 下载 helper 并执行 SPI_CMD_INIT（xfel `fel_spi_init`）。
    pub(crate) fn init(mut link: FelLink<T>) -> Result<Self> {
        link.write(HELPER_ADDR, &HELPER_PAYLOAD).context("下载 F101 SPI helper 失败")?;
        let mut helper = Self { link };
        helper.run_commands(&[SPI_CMD_INIT, SPI_CMD_END]).context("执行 F101 SPI helper 初始化失败")?;
        Ok(helper)
    }
}

impl<T: FelTransport> FelSpi for SpiHelper<T> {
    fn swap_addr(&self) -> u32 {
        SWAP_ADDR
    }

    fn swap_len(&self) -> usize {
        SWAP_LEN
    }

    fn command_max(&self) -> usize {
        COMMAND_MAX
    }

    fn run_commands(&mut self, cmd: &[u8]) -> Result<()> {
        check_command_buffer(cmd, COMMAND_MAX)?;
        self.link.write(COMMAND_ADDR, cmd).context("写入 SPI 命令缓冲失败")?;
        self.link.exec(HELPER_ADDR).context("执行 SPI 命令失败")
    }

    fn write_swap(&mut self, data: &[u8]) -> Result<()> {
        ensure!(data.len() <= SWAP_LEN, "SPI 交换缓冲写入 {} 字节超过上限 {SWAP_LEN}", data.len());
        self.link.write(SWAP_ADDR, data).context("写入 SPI 交换缓冲失败")
    }

    fn read_swap(&mut self, buf: &mut [u8]) -> Result<()> {
        ensure!(buf.len() <= SWAP_LEN, "SPI 交换缓冲读取 {} 字节超过上限 {SWAP_LEN}", buf.len());
        self.link.read(SWAP_ADDR, buf).context("读取 SPI 交换缓冲失败")
    }
}

// ─── SPI 传输（xfel fel_spi_xfer） ──────────────────────────────────────────

fn push_buffer_command(cmd: &mut Vec<u8>, kind: u8, swap_addr: u32, len: usize) {
    cmd.push(kind);
    cmd.extend_from_slice(&swap_addr.to_le_bytes());
    cmd.extend_from_slice(&(len as u32).to_le_bytes());
}

/// 一次完整片选内的 SPI 传输：先送 `tx`，再收 `rx`（xfel `fel_spi_xfer`）。
fn spi_xfer<H: FelSpi>(spi: &mut H, tx: &[u8], rx: &mut [u8]) -> Result<()> {
    let swap_addr = spi.swap_addr();
    let swap_len = spi.swap_len();
    ensure!(swap_len > 0, "SPI 交换缓冲长度不能为 0");
    ensure!(tx.len() <= MAX_TRANSFER && rx.len() <= MAX_TRANSFER, "SPI 单次传输超过 {MAX_TRANSFER} 字节");

    if tx.len() <= swap_len && rx.len() <= swap_len {
        let mut cmd = Vec::with_capacity(21);
        cmd.push(SPI_CMD_SELECT);
        if !tx.is_empty() {
            push_buffer_command(&mut cmd, SPI_CMD_TXBUF, swap_addr, tx.len());
        }
        if !rx.is_empty() {
            push_buffer_command(&mut cmd, SPI_CMD_RXBUF, swap_addr, rx.len());
        }
        cmd.push(SPI_CMD_DESELECT);
        cmd.push(SPI_CMD_END);
        if !tx.is_empty() {
            spi.write_swap(tx)?;
        }
        spi.run_commands(&cmd)?;
        if !rx.is_empty() {
            spi.read_swap(rx)?;
        }
        return Ok(());
    }

    // 超过交换缓冲时分段搬运，片选保持到 DESELECT 为止。
    spi.run_commands(&[SPI_CMD_SELECT, SPI_CMD_END])?;
    for chunk in tx.chunks(swap_len) {
        let mut cmd = Vec::with_capacity(11);
        push_buffer_command(&mut cmd, SPI_CMD_TXBUF, swap_addr, chunk.len());
        cmd.push(SPI_CMD_END);
        spi.write_swap(chunk)?;
        spi.run_commands(&cmd)?;
    }
    for chunk in rx.chunks_mut(swap_len) {
        let mut cmd = Vec::with_capacity(11);
        push_buffer_command(&mut cmd, SPI_CMD_RXBUF, swap_addr, chunk.len());
        cmd.push(SPI_CMD_END);
        spi.run_commands(&cmd)?;
        spi.read_swap(chunk)?;
    }
    spi.run_commands(&[SPI_CMD_DESELECT, SPI_CMD_END])
}

// ─── SFDP / JEDEC 识别 ──────────────────────────────────────────────────────

/// SFDP 参数头（`struct sfdp_parameter_header_t`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SfdpParameter {
    idlsb: u8,
    minor: u8,
    major: u8,
    length: u8,
    ptp: [u8; 3],
    idmsb: u8,
}

/// SFDP 基本参数表（`struct sfdp_basic_table_t`）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct SfdpBasic {
    major: u8,
    minor: u8,
    table: [u8; SFDP_BASIC_MAX],
}

fn sfdp_command(address: u32) -> [u8; 5] {
    [OPCODE_SFDP, (address >> 16) as u8, (address >> 8) as u8, address as u8, 0]
}

/// 读取 SFDP 基本参数表；`Ok(None)` 表示芯片没有 SFDP（xfel `spinor_read_sfdp`）。
fn read_sfdp<H: FelSpi>(spi: &mut H) -> Result<Option<SfdpBasic>> {
    let mut header = [0u8; SFDP_HEADER_LEN];
    spi_xfer(spi, &sfdp_command(0), &mut header)?;
    if &header[0..4] != b"SFDP" {
        return Ok(None);
    }

    // xfel 无论声明几个参数头都会读满 SFDP_MAX_NPH 个（`nph > 6 ? nph + 1 : 6`）；
    // 这里直接按数组长度读，避免复现那个会写出数组边界的 `nph + 1`。
    let mut parameters = [SfdpParameter::default(); SFDP_MAX_NPH];
    for (index, parameter) in parameters.iter_mut().enumerate() {
        let address = SFDP_HEADER_LEN as u32 + index as u32 * SFDP_PARAM_HEADER_LEN as u32;
        let mut raw = [0u8; SFDP_PARAM_HEADER_LEN];
        spi_xfer(spi, &sfdp_command(address), &mut raw)?;
        *parameter = SfdpParameter {
            idlsb: raw[0],
            minor: raw[1],
            major: raw[2],
            length: raw[3],
            ptp: [raw[4], raw[5], raw[6]],
            idmsb: raw[7],
        };
    }

    for parameter in &parameters {
        // 基本参数表的 ID 是 0x00（lsb）/ 0xFF（msb）。
        if parameter.idlsb != 0x00 || parameter.idmsb != 0xff {
            continue;
        }
        let address = u32::from(parameter.ptp[0]) | (u32::from(parameter.ptp[1]) << 8) | (u32::from(parameter.ptp[2]) << 16);
        let len = usize::from(parameter.length) * 4;
        if len < 4 {
            continue;
        }
        let len = len.min(SFDP_BASIC_MAX);
        let mut table = [0u8; SFDP_BASIC_MAX];
        spi_xfer(spi, &sfdp_command(address), &mut table[..len])?;
        return Ok(Some(SfdpBasic {
            major: parameter.major,
            minor: parameter.minor,
            table,
        }));
    }
    Ok(None)
}

/// 读取 JEDEC ID（xfel `spinor_read_id`）。
fn read_jedec_id<H: FelSpi>(spi: &mut H) -> Result<u32> {
    let mut rx = [0u8; 3];
    spi_xfer(spi, &[OPCODE_RDID], &mut rx)?;
    Ok((u32::from(rx[0]) << 16) | (u32::from(rx[1]) << 8) | u32::from(rx[2]))
}

/// 识别 SPI NOR：SFDP 优先，失败后回落到 JEDEC ID 表（xfel `spinor_info`）。
fn detect<H: FelSpi>(spi: &mut H) -> Result<SpinorInfo> {
    if let Some(basic) = read_sfdp(spi)? {
        return SpinorInfo::from_sfdp(&basic);
    }
    let id = read_jedec_id(spi)?;
    ensure!(id != 0xff_ffff && id != 0, "SPI NOR 不支持 SFDP，且 JEDEC ID 无效（0x{id:06X}）");
    match JEDEC_TABLE.iter().find(|entry| entry.id == id) {
        Some(entry) => Ok(entry.to_info()),
        None => bail!("不支持的 SPI NOR（JEDEC ID 0x{id:06X}），无法识别容量与擦除指令"),
    }
}

/// 识别后的通用检查：容量、地址长度、擦除/写入指令必须齐全。
fn validate_info(info: &SpinorInfo) -> Result<()> {
    ensure!(info.capacity > 0, "SPI NOR 容量识别为 0");
    ensure!(info.capacity <= MAX_CAPACITY, "SPI NOR 容量 0x{:X} 超出支持上限 0x{MAX_CAPACITY:X}", info.capacity);
    ensure!(info.address_length == 3 || info.address_length == 4, "SPI NOR 地址长度 {} 非法", info.address_length);
    ensure!(
        info.address_length == 4 || info.capacity <= 16 * 1024 * 1024,
        "SPI NOR 容量 0x{:X} 需要 4 字节地址模式",
        info.capacity
    );
    ensure!(info.erase_sector_size().is_some(), "SPI NOR 未声明可用的擦除指令，无法烧录");
    ensure!(info.opcode_write != 0 && info.opcode_write_enable != 0, "SPI NOR 未声明写入指令，无法烧录");
    Ok(())
}

/// 识别后的初始化序列：复位、清写保护、必要时进入 4 字节地址模式（xfel `spinor_helper_init`）。
fn init_sequence(info: &SpinorInfo) -> Vec<u8> {
    let mut cmd = Vec::with_capacity(96);
    // 芯片复位 0x66/0x99
    cmd.extend_from_slice(&[SPI_CMD_SELECT, SPI_CMD_FAST, 2, 0x66, 0x99, SPI_CMD_DESELECT]);
    // 等待空闲
    cmd.extend_from_slice(&[SPI_CMD_SELECT, SPI_CMD_SPINOR_WAIT, SPI_CMD_DESELECT]);
    // 写使能
    cmd.extend_from_slice(&[SPI_CMD_SELECT, SPI_CMD_FAST, 1, info.opcode_write_enable, SPI_CMD_DESELECT]);
    // 全局解锁 0x98
    cmd.extend_from_slice(&[SPI_CMD_SELECT, SPI_CMD_FAST, 1, 0x98, SPI_CMD_DESELECT]);
    cmd.extend_from_slice(&[SPI_CMD_SELECT, SPI_CMD_SPINOR_WAIT, SPI_CMD_DESELECT]);
    cmd.extend_from_slice(&[SPI_CMD_SELECT, SPI_CMD_FAST, 1, info.opcode_write_enable, SPI_CMD_DESELECT]);
    // 写状态寄存器 1
    cmd.extend_from_slice(&[SPI_CMD_SELECT, SPI_CMD_FAST, 2, OPCODE_WRSR, 0x00, SPI_CMD_DESELECT]);
    cmd.extend_from_slice(&[SPI_CMD_SELECT, SPI_CMD_SPINOR_WAIT, SPI_CMD_DESELECT]);
    if info.address_length == 4 {
        cmd.extend_from_slice(&[SPI_CMD_SELECT, SPI_CMD_FAST, 1, info.opcode_write_enable, SPI_CMD_DESELECT]);
        cmd.extend_from_slice(&[SPI_CMD_SELECT, SPI_CMD_FAST, 1, OPCODE_ENTER_4B, SPI_CMD_DESELECT]);
        cmd.extend_from_slice(&[SPI_CMD_SELECT, SPI_CMD_SPINOR_WAIT, SPI_CMD_DESELECT]);
    }
    cmd.push(SPI_CMD_END);
    cmd
}

// ─── 读 / 擦 / 写 ───────────────────────────────────────────────────────────

/// 把地址按芯片地址长度写进命令（3 字节或 4 字节，高位在前）。
fn push_address(out: &mut Vec<u8>, address: u32, address_length: u8) {
    if address_length == 4 {
        out.extend_from_slice(&address.to_be_bytes());
    } else {
        out.extend_from_slice(&address.to_be_bytes()[1..]);
    }
}

fn validate_range(address: u32, len: u64, capacity: u64, action: &str) -> Result<()> {
    ensure!(len > 0, "SPI NOR {action}长度不能为 0");
    let end = u64::from(address) + len;
    ensure!(end <= capacity, "SPI NOR {action}越界: 0x{address:X}+0x{len:X} 超出容量 0x{capacity:X}");
    Ok(())
}

/// 把 [address, address+len) 扩展到擦除块边界，返回 (块对齐起点, 覆盖长度)。
pub(crate) fn erase_window(address: u32, len: u32, erase_size: u32) -> Result<(u32, u64)> {
    ensure!(erase_size.is_power_of_two(), "擦除块大小必须是 2 的幂: {erase_size}");
    ensure!(len > 0, "擦除长度不能为 0");
    let mask = u64::from(erase_size) - 1;
    let start = u64::from(address) & !mask;
    let end = (u64::from(address) + u64::from(len) + mask) & !mask;
    let start = u32::try_from(start).context("擦除起点超出 32 位地址空间")?;
    let total = end.checked_sub(u64::from(start)).context("擦除范围溢出")?;
    Ok((start, total))
}

/// 按块读取（xfel `spinor_helper_read`，granularity 恒等于本次长度）。
fn read_flash<H: FelSpi>(spi: &mut H, info: &SpinorInfo, address: u32, buf: &mut [u8]) -> Result<()> {
    validate_range(address, buf.len() as u64, info.capacity, "读取")?;
    let mut offset = 0usize;
    let mut current = address;
    while offset < buf.len() {
        let len = (buf.len() - offset).min(MAX_TRANSFER);
        let mut tx = Vec::with_capacity(5);
        tx.push(info.opcode_read);
        push_address(&mut tx, current, info.address_length);
        spi_xfer(spi, &tx, &mut buf[offset..offset + len])?;
        offset += len;
        current = u32::try_from(u64::from(current) + len as u64).context("SPI NOR 读取地址溢出")?;
    }
    Ok(())
}

/// 一条擦除命令：写使能 + 擦除指令 + 等待空闲（xfel `spinor_sector_erase_*`）。
fn erase_command(write_enable: u8, opcode: u8, address: u32, address_length: u8) -> Vec<u8> {
    let mut cmd = Vec::with_capacity(18);
    cmd.extend_from_slice(&[SPI_CMD_SELECT, SPI_CMD_FAST, 1, write_enable, SPI_CMD_DESELECT]);
    cmd.push(SPI_CMD_SELECT);
    cmd.push(SPI_CMD_FAST);
    cmd.push(1 + address_length);
    cmd.push(opcode);
    push_address(&mut cmd, address, address_length);
    cmd.extend_from_slice(&[SPI_CMD_DESELECT, SPI_CMD_SELECT, SPI_CMD_SPINOR_WAIT, SPI_CMD_DESELECT]);
    cmd.push(SPI_CMD_END);
    cmd
}

/// 选一个能覆盖 `remaining` 的最大擦除块（xfel `spinor_helper_erase` 的分支顺序）。
fn pick_erase(info: &SpinorInfo, base: u32, remaining: u64) -> Result<(u8, u64)> {
    if info.opcode_erase_256k != 0 && base & 0x3_ffff == 0 && remaining >= u64::from(ERASE_256K) {
        return Ok((info.opcode_erase_256k, u64::from(ERASE_256K)));
    }
    if info.opcode_erase_64k != 0 && base & 0xffff == 0 && remaining >= u64::from(ERASE_64K) {
        return Ok((info.opcode_erase_64k, u64::from(ERASE_64K)));
    }
    if info.opcode_erase_32k != 0 && base & 0x7fff == 0 && remaining >= u64::from(ERASE_32K) {
        return Ok((info.opcode_erase_32k, u64::from(ERASE_32K)));
    }
    if info.opcode_erase_4k != 0 && base & 0xfff == 0 && remaining >= u64::from(ERASE_4K) {
        return Ok((info.opcode_erase_4k, u64::from(ERASE_4K)));
    }
    bail!("SPI NOR 擦除对齐无法满足: 地址 0x{base:X} 剩余 0x{remaining:X}")
}

/// 擦除一段已经按块对齐的区间（xfel `spinor_helper_erase`）。
fn erase_chunk<H: FelSpi>(spi: &mut H, info: &SpinorInfo, address: u32, len: u64) -> Result<()> {
    let sector = info.erase_sector_size().context("SPI NOR 未声明可用的擦除指令")?;
    let mask = u64::from(sector) - 1;
    let mut base = u64::from(address) & !mask;
    let mut remaining = (u64::from(address) & mask) + len;
    if remaining & mask != 0 {
        remaining += u64::from(sector);
    }
    remaining &= !mask;
    while remaining > 0 {
        let base32 = u32::try_from(base).context("SPI NOR 擦除地址溢出")?;
        let (opcode, size) = pick_erase(info, base32, remaining)?;
        spi.run_commands(&erase_command(info.opcode_write_enable, opcode, base32, info.address_length))?;
        base += size;
        remaining -= size;
    }
    Ok(())
}

/// 按块擦除区间（xfel `spinor_erase`）。
fn erase_flash<H: FelSpi>(spi: &mut H, info: &SpinorInfo, address: u32, len: u32) -> Result<()> {
    let sector = info.erase_sector_size().context("SPI NOR 未声明可用的擦除指令")?;
    let (base, total) = erase_window(address, len, sector)?;
    validate_range(base, total, info.capacity, "擦除")?;
    let mut current = base;
    let mut remaining = total;
    while remaining > 0 {
        let chunk = remaining.min(MAX_ERASE_CHUNK);
        erase_chunk(spi, info, current, chunk)?;
        current = u32::try_from(u64::from(current) + chunk).context("SPI NOR 擦除地址溢出")?;
        remaining -= chunk;
    }
    Ok(())
}

/// 一条页写命令：写使能 + 从交换缓冲搬运 `len` 字节（含 opcode 与地址）。
fn append_write_command(cmd: &mut Vec<u8>, swap_address: u32, len: usize, info: &SpinorInfo) {
    cmd.extend_from_slice(&[SPI_CMD_SELECT, SPI_CMD_FAST, 1, info.opcode_write_enable, SPI_CMD_DESELECT]);
    cmd.push(SPI_CMD_SELECT);
    push_buffer_command(cmd, SPI_CMD_TXBUF, swap_address, len);
    cmd.extend_from_slice(&[SPI_CMD_DESELECT, SPI_CMD_SELECT, SPI_CMD_SPINOR_WAIT, SPI_CMD_DESELECT]);
}

/// 按页写入（xfel `spinor_helper_write`，单条 PROG 额外按页截断）。
fn write_flash<H: FelSpi>(spi: &mut H, info: &SpinorInfo, address: u32, data: &[u8]) -> Result<()> {
    validate_range(address, data.len() as u64, info.capacity, "写入")?;
    let swap_len = spi.swap_len();
    let command_max = spi.command_max();
    ensure!(
        swap_len > 5 && command_max > WRITE_COMMAND_LEN + 1,
        "SPI helper 缓冲过小: swaplen={swap_len}, cmdlen={command_max}"
    );

    let rule = if info.write_granularity <= 1 { data.len() } else { info.write_granularity as usize };
    let granularity = rule.min(NOR_PAGE_SIZE).min(swap_len - 5);
    ensure!(granularity >= 1, "SPI NOR 写入粒度异常");
    let address_length = info.address_length;
    // 每条 PROG 的交换缓冲前缀：写指令 + 地址字节。
    let prefix = 1 + usize::from(address_length);

    let mut offset = 0usize;
    let mut current = address;
    let mut command: Vec<u8> = Vec::with_capacity(command_max);
    let mut buffer: Vec<u8> = Vec::with_capacity(swap_len);
    while offset < data.len() {
        command.clear();
        buffer.clear();
        while command.len() + WRITE_COMMAND_LEN < command_max {
            let remaining = data.len() - offset;
            if remaining == 0 {
                break;
            }
            let page_left = NOR_PAGE_SIZE - (current as usize & (NOR_PAGE_SIZE - 1));
            let len = remaining.min(granularity).min(page_left);
            if buffer.len() + len + prefix > swap_len {
                break;
            }
            let swap_address = u32::try_from(u64::from(spi.swap_addr()) + buffer.len() as u64).context("SPI 交换缓冲地址溢出")?;
            append_write_command(&mut command, swap_address, len + prefix, info);
            buffer.push(info.opcode_write);
            push_address(&mut buffer, current, address_length);
            buffer.extend_from_slice(&data[offset..offset + len]);
            offset += len;
            current = u32::try_from(u64::from(current) + len as u64).context("SPI NOR 写入地址溢出")?;
        }
        ensure!(!buffer.is_empty(), "SPI NOR 写入分块为空");
        command.push(SPI_CMD_END);
        spi.write_swap(&buffer)?;
        spi.run_commands(&command)?;
    }
    Ok(())
}

// ─── 对外封装 ───────────────────────────────────────────────────────────────

/// NOR 访问抽象：Bootloader 烧录流程只依赖这层，测试可换成内存设备。
pub(crate) trait NorAccess {
    /// 识别出的芯片参数。
    fn info(&self) -> &SpinorInfo;
    /// 读区间。
    fn read_range(&mut self, address: u32, buf: &mut [u8]) -> Result<()>;
    /// 擦除区间（自动按块对齐）。
    fn erase_range(&mut self, address: u32, len: u32) -> Result<()>;
    /// 写区间（自动按页分块）。
    fn write_range(&mut self, address: u32, data: &[u8]) -> Result<()>;
}

/// 真实的 SPI NOR：通过 FEL SPI helper 操作。
pub(crate) struct SpiNor<T: FelTransport> {
    helper: SpiHelper<T>,
    info: SpinorInfo,
}

impl<T: FelTransport> SpiNor<T> {
    /// 加载 helper、识别芯片并执行初始化序列。
    pub(crate) fn open(link: FelLink<T>) -> Result<Self> {
        let mut helper = SpiHelper::init(link)?;
        let info = detect(&mut helper).context("识别 F101 SPI NOR 失败")?;
        validate_info(&info)?;
        helper.run_commands(&init_sequence(&info)).context("初始化 F101 SPI NOR 失败")?;
        Ok(Self { helper, info })
    }
}

impl<T: FelTransport> NorAccess for SpiNor<T> {
    fn info(&self) -> &SpinorInfo {
        &self.info
    }

    fn read_range(&mut self, address: u32, buf: &mut [u8]) -> Result<()> {
        let Self { helper, info } = self;
        read_flash(helper, info, address, buf)
    }

    fn erase_range(&mut self, address: u32, len: u32) -> Result<()> {
        let Self { helper, info } = self;
        erase_flash(helper, info, address, len)
    }

    fn write_range(&mut self, address: u32, data: &[u8]) -> Result<()> {
        let Self { helper, info } = self;
        write_flash(helper, info, address, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    // ─── mock SPI helper ───

    /// 记录命令与交换缓冲；`scripted` 不为空时按序返回预置数据，否则填递增模式。
    struct MockSpi {
        commands: Vec<Vec<u8>>,
        swap_writes: Vec<Vec<u8>>,
        scripted: VecDeque<Vec<u8>>,
        /// read_swap 的请求长度顺序。
        read_lens: Vec<usize>,
        fill: u8,
        swap_len: usize,
        command_max: usize,
    }

    impl MockSpi {
        fn new(swap_len: usize, command_max: usize) -> Self {
            Self {
                commands: Vec::new(),
                swap_writes: Vec::new(),
                scripted: VecDeque::new(),
                read_lens: Vec::new(),
                fill: 0,
                swap_len,
                command_max,
            }
        }

        fn push_read(&mut self, data: Vec<u8>) {
            self.scripted.push_back(data);
        }

        /// 解析命令缓冲里所有 TXBUF 的 (交换缓冲地址, 长度)。
        fn txbufs(&self) -> Vec<(u32, u32)> {
            let mut result = Vec::new();
            for cmd in &self.commands {
                let mut index = 0usize;
                while index < cmd.len() {
                    if cmd[index] == SPI_CMD_TXBUF {
                        let address = u32::from_le_bytes(cmd[index + 1..index + 5].try_into().unwrap());
                        let len = u32::from_le_bytes(cmd[index + 5..index + 9].try_into().unwrap());
                        result.push((address, len));
                        index += 9;
                    } else {
                        index += 1;
                    }
                }
            }
            result
        }
    }

    impl FelSpi for MockSpi {
        fn swap_addr(&self) -> u32 {
            SWAP_ADDR
        }

        fn swap_len(&self) -> usize {
            self.swap_len
        }

        fn command_max(&self) -> usize {
            self.command_max
        }

        fn run_commands(&mut self, cmd: &[u8]) -> Result<()> {
            check_command_buffer(cmd, self.command_max)?;
            self.commands.push(cmd.to_vec());
            Ok(())
        }

        fn write_swap(&mut self, data: &[u8]) -> Result<()> {
            assert!(data.len() <= self.swap_len, "交换缓冲写入越界: {}", data.len());
            self.swap_writes.push(data.to_vec());
            Ok(())
        }

        fn read_swap(&mut self, buf: &mut [u8]) -> Result<()> {
            assert!(buf.len() <= self.swap_len, "交换缓冲读取越界: {}", buf.len());
            self.read_lens.push(buf.len());
            if let Some(data) = self.scripted.pop_front() {
                assert_eq!(data.len(), buf.len(), "预置数据长度与读取长度不符");
                buf.copy_from_slice(&data);
            } else {
                for (index, byte) in buf.iter_mut().enumerate() {
                    *byte = self.fill.wrapping_add(index as u8);
                }
                self.fill = self.fill.wrapping_add(buf.len() as u8);
            }
            Ok(())
        }
    }

    fn info_16m() -> SpinorInfo {
        SpinorInfo::for_test(16 * 1024 * 1024)
    }

    // ─── FEL SPI helper 通路 ───

    /// helper 初始化必须把 payload 写到 0x28000，并只在 0x29000 跑命令。
    #[test]
    fn spi_helper_downloads_payload_and_runs_commands() {
        use crate::f101::fel::{FEL_EXEC, FEL_READ, FEL_WRITE};
        use crate::f101::mock::MockFelDevice;

        let link = FelLink::new(MockFelDevice::new(0x4_0000));
        let mut helper = SpiHelper::init(link).expect("helper init");
        let device = helper.link.transport();
        assert_eq!(device.request_tuples()[0], (u32::from(FEL_WRITE), HELPER_ADDR, HELPER_PAYLOAD.len() as u32));
        assert_eq!(device.payloads[0], HELPER_PAYLOAD, "payload 必须原样写入 0x28000");
        assert_eq!(device.request_tuples()[1], (u32::from(FEL_WRITE), COMMAND_ADDR, 2));
        assert_eq!(device.payloads[1], vec![SPI_CMD_INIT, SPI_CMD_END]);
        assert_eq!(device.request_tuples()[2], (u32::from(FEL_EXEC), HELPER_ADDR, 0));

        helper.write_swap(&[0xa5; 8]).expect("write swap");
        let mut buf = [0u8; 8];
        helper.read_swap(&mut buf).expect("read swap");
        assert_eq!(buf, [0xa5; 8], "交换缓冲经 FEL 读写 0x2a000");
        let device = helper.link.transport();
        assert_eq!(device.request_tuples()[3], (u32::from(FEL_WRITE), SWAP_ADDR, 8));
        assert_eq!(device.request_tuples()[4], (u32::from(FEL_READ), SWAP_ADDR, 8));

        let err = format!("{:#}", helper.run_commands(&[]).unwrap_err());
        assert!(err.contains("不能为空"), "{err}");
        let err = format!("{:#}", helper.run_commands(&[SPI_CMD_SELECT]).unwrap_err());
        assert!(err.contains("SPI_CMD_END"), "{err}");
        let mut oversized = vec![SPI_CMD_SELECT; COMMAND_MAX];
        oversized.push(SPI_CMD_END);
        let err = format!("{:#}", helper.run_commands(&oversized).unwrap_err());
        assert!(err.contains("超过上限"), "{err}");
        let err = format!("{:#}", helper.write_swap(&vec![0u8; SWAP_LEN + 1]).unwrap_err());
        assert!(err.contains("超过上限"), "{err}");
    }

    // ─── SFDP 样例 ───

    /// 构造 SFDP 基本参数表：容量 2^n、可选 4K / 64K 擦除、可选 4 字节地址。
    fn sfdp_table(capacity_exponent: u32, address_4b: bool, four_k: bool, sixty_four_k: bool) -> [u8; SFDP_BASIC_MAX] {
        let mut table = [0u8; SFDP_BASIC_MAX];
        let mut first = 0u32;
        if address_4b {
            // 第 1 个 dword 的 bit17..18 不为 2 时走 4 字节地址。
            first |= 0x2 << 17;
        }
        if four_k {
            // 支持 4K 擦除，指令码 0x20 位于 bit8..15。
            first |= 0x1 | (0x20 << 8);
        }
        table[0..4].copy_from_slice(&first.to_le_bytes());
        let density = 0x8000_0000u32 | capacity_exponent;
        table[4..8].copy_from_slice(&density.to_le_bytes());
        if sixty_four_k {
            // 第 8 个 dword：低 16 位 = 4K（0x20），高 16 位 = 64K（0xd8）。
            let value = 12u32 | (0x20 << 8) | (16u32 << 16) | (0xd8 << 24);
            table[28..32].copy_from_slice(&value.to_le_bytes());
        }
        // 第 11 个 dword：写入粒度 = 2^8 = 256 字节。
        table[40..44].copy_from_slice(&(8u32 << 4).to_le_bytes());
        table
    }

    #[test]
    fn sfdp_basic_table_decodes_capacity_and_opcodes() {
        // 2^24 = 16 MiB，3 字节地址，4K + 64K 擦除，minor=5 用第 11 个 dword 定写入粒度。
        let basic = SfdpBasic {
            major: 1,
            minor: 5,
            table: sfdp_table(27, false, true, true),
        };
        let info = SpinorInfo::from_sfdp(&basic).expect("sfdp");
        assert_eq!(info.name, "SFDP");
        assert_eq!(info.capacity, 16 * 1024 * 1024);
        assert_eq!(info.address_length, 3);
        assert_eq!(info.opcode_erase_4k, 0x20);
        assert_eq!(info.opcode_erase_64k, 0xd8);
        assert_eq!(info.block_size, ERASE_4K);
        assert_eq!(info.erase_sector_size(), Some(ERASE_4K));
        assert_eq!(info.write_granularity, 256);
        assert_eq!((info.opcode_read, info.opcode_write, info.opcode_write_enable), (OPCODE_READ, OPCODE_PROG, OPCODE_WREN));
    }

    #[test]
    fn sfdp_capacity_uses_density_encoding() {
        // bit31 = 0 时容量 = (density + 1) / 8 字节。
        let mut table = sfdp_table(27, false, true, false);
        // 容量 = (density + 1) / 8 字节，8 MiB 对应 64 MiB - 1。
        let density: u32 = 64 * 1024 * 1024 - 1;
        table[4..8].copy_from_slice(&density.to_le_bytes());
        let info = SpinorInfo::from_sfdp(&SfdpBasic { major: 1, minor: 5, table }).unwrap();
        assert_eq!(info.capacity, 8 * 1024 * 1024);
    }

    #[test]
    fn sfdp_large_capacity_switches_to_4_byte_address() {
        // 2^25 = 32 MiB 必须用 4 字节地址；minor<5 且 bit2=1 → 64 字节写入粒度。
        let mut table = sfdp_table(28, true, true, true);
        let first = 0x1u32 | (0x20 << 8) | (0x1 << 2) | (0x2 << 17);
        table[0..4].copy_from_slice(&first.to_le_bytes());
        let info = SpinorInfo::from_sfdp(&SfdpBasic { major: 1, minor: 4, table }).unwrap();
        assert_eq!(info.capacity, 32 * 1024 * 1024);
        assert_eq!(info.address_length, 4);
        assert_eq!(info.write_granularity, 64);
    }

    #[test]
    fn sfdp_without_erase_opcodes_has_no_sector_size() {
        let table = sfdp_table(27, false, false, false);
        let info = SpinorInfo::from_sfdp(&SfdpBasic { major: 1, minor: 5, table }).unwrap();
        assert_eq!(info.erase_sector_size(), None);
        assert!(format!("{:#}", validate_info(&info).unwrap_err()).contains("擦除"));
    }

    /// 一次完整 SFDP 读取会依次读到的数据：头部、6 个参数头、基本参数表。
    fn sfdp_read_sequence(table: [u8; SFDP_BASIC_MAX], length: u8) -> Vec<Vec<u8>> {
        let mut reads = Vec::with_capacity(2 + SFDP_MAX_NPH);
        let mut header = [0u8; SFDP_HEADER_LEN];
        header[..4].copy_from_slice(b"SFDP");
        header[6] = 1;
        reads.push(header.to_vec());
        for index in 0..SFDP_MAX_NPH {
            let mut parameter = [0u8; SFDP_PARAM_HEADER_LEN];
            if index == 0 {
                parameter[0] = 0x00;
                parameter[1] = 5;
                parameter[2] = 1;
                parameter[3] = length;
                parameter[4..7].copy_from_slice(&[0x30, 0x00, 0x00]);
                parameter[7] = 0xff;
            }
            reads.push(parameter.to_vec());
        }
        reads.push(table[..usize::from(length) * 4].to_vec());
        reads
    }

    fn queue_sfdp(spi: &mut MockSpi, table: [u8; SFDP_BASIC_MAX], length: u8) {
        for data in sfdp_read_sequence(table, length) {
            spi.push_read(data);
        }
    }

    /// 完整的生产初始化路径：payload → SFDP 识别 → 初始化序列，全部走 FEL。
    #[test]
    fn spi_nor_open_detects_and_initialises_over_fel() {
        use crate::f101::fel::FelLink;
        use crate::f101::mock::MockFelDevice;

        let table = sfdp_table(27, false, true, true);
        let mut device = MockFelDevice::new(0x4_0000);
        for data in sfdp_read_sequence(table, 16) {
            device.scripted_reads.push_back(data);
        }
        let nor = SpiNor::open(FelLink::new(device)).expect("open");
        assert_eq!(nor.info().capacity, 16 * 1024 * 1024);
        assert_eq!(nor.info().name, "SFDP");
        assert_eq!(nor.info().address_length, 3);

        let device = nor.helper.link.transport();
        assert_eq!(device.payloads[0], HELPER_PAYLOAD, "先下载 helper payload");
        assert_eq!(device.payloads[1], vec![SPI_CMD_INIT, SPI_CMD_END], "再跑 SPI_CMD_INIT");
        let info = SpinorInfo::from_sfdp(&SfdpBasic { major: 1, minor: 5, table }).unwrap();
        assert_eq!(device.payloads.last().unwrap(), &init_sequence(&info), "最后是识别后的初始化序列");
        assert_eq!(
            device
                .request_tuples()
                .iter()
                .filter(|(command, _, _)| *command == u32::from(crate::f101::fel::FEL_EXEC))
                .count(),
            1 + 8 + 1,
            "每次 SPI 传输都执行一次 helper：8 次 SFDP 读取 + SPI_CMD_INIT + 初始化序列"
        );
    }

    #[test]
    fn detect_reads_sfdp_through_helper_commands() {
        let mut spi = MockSpi::new(SWAP_LEN, COMMAND_MAX);
        let table = sfdp_table(27, false, true, true);
        queue_sfdp(&mut spi, table, 16);
        let info = detect(&mut spi).expect("detect");
        assert_eq!(info.capacity, 16 * 1024 * 1024);
        assert_eq!(info.name, "SFDP");
        assert_eq!(spi.commands.len(), 1 + SFDP_MAX_NPH + 1, "头部 + 6 个参数头 + 基本参数表");
        assert_eq!(
            spi.commands[0],
            vec![
                SPI_CMD_SELECT,
                SPI_CMD_TXBUF,
                0x00,
                0xa0,
                0x02,
                0x00,
                0x05,
                0x00,
                0x00,
                0x00,
                SPI_CMD_RXBUF,
                0x00,
                0xa0,
                0x02,
                0x00,
                0x08,
                0x00,
                0x00,
                0x00,
                SPI_CMD_DESELECT,
                SPI_CMD_END
            ]
        );
        assert_eq!(spi.swap_writes[0], vec![OPCODE_SFDP, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(spi.read_lens, vec![8, 8, 8, 8, 8, 8, 8, 64]);
        assert_eq!(spi.commands[7][2..6], [0x00, 0xa0, 0x02, 0x00], "基本参数表从 0x30 开始读");
    }

    #[test]
    fn detect_falls_back_to_jedec_table() {
        let mut spi = MockSpi::new(SWAP_LEN, COMMAND_MAX);
        spi.push_read(vec![0xff; 8]);
        spi.push_read(vec![0xef, 0xc0, 0x18]);
        let info = detect(&mut spi).expect("jedec");
        assert_eq!(info.name, "W25Q128JVEIQ");
        assert_eq!(info.capacity, 16 * 1024 * 1024);
        assert_eq!(info.address_length, 3);
        assert_eq!(info.opcode_erase_64k, OPCODE_E64K);
        assert_eq!(spi.swap_writes.last().unwrap(), &vec![OPCODE_RDID]);

        let mut spi = MockSpi::new(SWAP_LEN, COMMAND_MAX);
        spi.push_read(vec![0xff; 8]);
        spi.push_read(vec![0x12, 0x34, 0x56]);
        let err = format!("{:#}", detect(&mut spi).unwrap_err());
        assert!(err.contains("不支持的 SPI NOR"), "{err}");
        assert!(err.contains("0x123456"), "{err}");
    }

    #[test]
    fn detect_rejects_invalid_jedec_id() {
        let mut spi = MockSpi::new(SWAP_LEN, COMMAND_MAX);
        spi.push_read(vec![0x00; 8]);
        spi.push_read(vec![0xff, 0xff, 0xff]);
        let err = format!("{:#}", detect(&mut spi).unwrap_err());
        assert!(err.contains("JEDEC ID 无效"), "{err}");
    }

    // ─── SPI 命令组合 ───

    #[test]
    fn init_sequence_matches_xfel() {
        let cmd = init_sequence(&info_16m());
        let expected = vec![
            SPI_CMD_SELECT,
            SPI_CMD_FAST,
            2,
            0x66,
            0x99,
            SPI_CMD_DESELECT, // 复位
            SPI_CMD_SELECT,
            SPI_CMD_SPINOR_WAIT,
            SPI_CMD_DESELECT, // 等待空闲
            SPI_CMD_SELECT,
            SPI_CMD_FAST,
            1,
            OPCODE_WREN,
            SPI_CMD_DESELECT, // 写使能
            SPI_CMD_SELECT,
            SPI_CMD_FAST,
            1,
            0x98,
            SPI_CMD_DESELECT, // 全局解锁
            SPI_CMD_SELECT,
            SPI_CMD_SPINOR_WAIT,
            SPI_CMD_DESELECT,
            SPI_CMD_SELECT,
            SPI_CMD_FAST,
            1,
            OPCODE_WREN,
            SPI_CMD_DESELECT,
            SPI_CMD_SELECT,
            SPI_CMD_FAST,
            2,
            OPCODE_WRSR,
            0x00,
            SPI_CMD_DESELECT, // 写状态寄存器
            SPI_CMD_SELECT,
            SPI_CMD_SPINOR_WAIT,
            SPI_CMD_DESELECT,
            SPI_CMD_END,
        ];
        assert_eq!(cmd, expected, "3 字节地址模式不在末尾追加 EN4B");

        let mut info = info_16m();
        info.address_length = 4;
        let cmd = init_sequence(&info);
        assert_eq!(cmd.len(), expected.len() + 13, "4 字节地址模式追加写使能 + EN4B + 等待空闲");
        assert!(cmd.windows(4).any(|window| window == [SPI_CMD_FAST, 1, OPCODE_ENTER_4B, SPI_CMD_DESELECT]));
        assert_eq!(cmd[cmd.len() - 4..], [SPI_CMD_SELECT, SPI_CMD_SPINOR_WAIT, SPI_CMD_DESELECT, SPI_CMD_END]);
    }

    #[test]
    fn spi_xfer_uses_short_path_when_it_fits() {
        let mut spi = MockSpi::new(8, 64);
        let mut rx = [0u8; 3];
        spi_xfer(&mut spi, &[OPCODE_RDID], &mut rx).expect("xfer");
        assert_eq!(spi.commands.len(), 1);
        assert_eq!(
            spi.commands[0],
            vec![
                SPI_CMD_SELECT,
                SPI_CMD_TXBUF,
                0x00,
                0xa0,
                0x02,
                0x00,
                0x01,
                0x00,
                0x00,
                0x00,
                SPI_CMD_RXBUF,
                0x00,
                0xa0,
                0x02,
                0x00,
                0x03,
                0x00,
                0x00,
                0x00,
                SPI_CMD_DESELECT,
                SPI_CMD_END
            ]
        );
        assert_eq!(spi.swap_writes, vec![vec![OPCODE_RDID]]);
    }

    #[test]
    fn spi_xfer_chunks_large_transfers() {
        let mut spi = MockSpi::new(4, 64);
        let mut rx = vec![0u8; 10];
        spi_xfer(&mut spi, &[], &mut rx).expect("xfer");
        assert_eq!(spi.commands.len(), 5, "SELECT + 3 个 RXBUF 分块 + DESELECT");
        assert_eq!(spi.commands[0], vec![SPI_CMD_SELECT, SPI_CMD_END]);
        assert_eq!(spi.commands[1], vec![SPI_CMD_RXBUF, 0x00, 0xa0, 0x02, 0x00, 0x04, 0x00, 0x00, 0x00, SPI_CMD_END]);
        assert_eq!(spi.commands[4], vec![SPI_CMD_DESELECT, SPI_CMD_END]);
        assert_eq!(spi.read_lens, vec![4, 4, 2]);
        assert_eq!(rx, (0u8..10).collect::<Vec<_>>());
    }

    // ─── 擦除对齐 ───

    #[test]
    fn erase_window_aligns_to_sector() {
        assert_eq!(erase_window(0, 4096, ERASE_4K).unwrap(), (0, 4096));
        assert_eq!(erase_window(0x1000, 0x2000, ERASE_4K).unwrap(), (0x1000, 0x2000));
        assert_eq!(erase_window(0x1234, 0x10, ERASE_4K).unwrap(), (0x1000, 0x1000));
        assert_eq!(erase_window(0x1234, 0x1000, ERASE_4K).unwrap(), (0x1000, 0x2000));
        assert_eq!(erase_window(0, 0x10000, ERASE_64K).unwrap(), (0, 0x10000));
        assert!(erase_window(0, 1, 0x1001).is_err());
        assert!(erase_window(0, 0, ERASE_4K).is_err());
    }

    #[test]
    fn erase_command_layout_covers_three_and_four_byte_addresses() {
        let cmd = erase_command(OPCODE_WREN, OPCODE_E4K, 0x0012_3400, 3);
        assert_eq!(
            cmd,
            vec![
                SPI_CMD_SELECT,
                SPI_CMD_FAST,
                1,
                OPCODE_WREN,
                SPI_CMD_DESELECT,
                SPI_CMD_SELECT,
                SPI_CMD_FAST,
                4,
                OPCODE_E4K,
                0x12,
                0x34,
                0x00,
                SPI_CMD_DESELECT,
                SPI_CMD_SELECT,
                SPI_CMD_SPINOR_WAIT,
                SPI_CMD_DESELECT,
                SPI_CMD_END,
            ]
        );
        let cmd = erase_command(OPCODE_WREN, OPCODE_E4K, 0x0012_3400, 4);
        assert_eq!(cmd[6..13], [SPI_CMD_FAST, 5, OPCODE_E4K, 0x00, 0x12, 0x34, 0x00]);
    }

    #[test]
    fn erase_flash_prefers_largest_aligned_block() {
        let mut info = info_16m();
        info.opcode_erase_32k = OPCODE_E32K;
        info.opcode_erase_64k = OPCODE_E64K;
        info.opcode_erase_256k = 0xdc;

        let mut spi = MockSpi::new(SWAP_LEN, COMMAND_MAX);
        erase_flash(&mut spi, &info, 0, 0x1_0000).expect("erase 64k");
        assert_eq!(spi.commands.len(), 1);
        assert_eq!(spi.commands[0][8], OPCODE_E64K);

        let mut spi = MockSpi::new(SWAP_LEN, COMMAND_MAX);
        erase_flash(&mut spi, &info, 0x8000, 0x8000).expect("erase 32k");
        assert_eq!(spi.commands.len(), 1);
        assert_eq!(spi.commands[0][8], OPCODE_E32K);

        let mut spi = MockSpi::new(SWAP_LEN, COMMAND_MAX);
        erase_flash(&mut spi, &info, 0x1000, 0x1000).expect("erase 4k");
        assert_eq!(spi.commands.len(), 1);
        assert_eq!(spi.commands[0][8], OPCODE_E4K);

        let mut spi = MockSpi::new(SWAP_LEN, COMMAND_MAX);
        erase_flash(&mut spi, &info, 0, 0x10_0000).expect("erase 256k x4");
        assert_eq!(spi.commands.len(), 4);
        assert!(spi.commands.iter().all(|cmd| cmd[8] == 0xdc));
    }

    #[test]
    fn erase_flash_expands_to_block_bounds_and_checks_capacity() {
        let info = SpinorInfo::for_test(16 * 1024 * 1024);
        let mut spi = MockSpi::new(SWAP_LEN, COMMAND_MAX);
        erase_flash(&mut spi, &info, 0x1234, 0x10).expect("erase");
        assert_eq!(spi.commands.len(), 1);
        let err = format!("{:#}", erase_flash(&mut spi, &info, 16 * 1024 * 1024 - 16, 32).unwrap_err());
        assert!(err.contains("越界"), "{err}");
        let err = format!("{:#}", erase_flash(&mut spi, &SpinorInfo::for_test(1024), 0, 4096).unwrap_err());
        assert!(err.contains("越界"), "{err}");
    }

    // ─── 读写 ───

    #[test]
    fn read_flash_splits_at_64k_and_uses_read_opcode() {
        let mut spi = MockSpi::new(SWAP_LEN, COMMAND_MAX);
        let mut buf = vec![0u8; MAX_TRANSFER + 100];
        read_flash(&mut spi, &info_16m(), 0x1000, &mut buf).expect("read");
        assert_eq!(spi.swap_writes.len(), 2, "两次读命令（65536 + 100）");
        assert_eq!(spi.swap_writes[0], vec![OPCODE_READ, 0x00, 0x10, 0x00]);
        assert_eq!(spi.swap_writes[1], vec![OPCODE_READ, 0x01, 0x10, 0x00]);
        let expected: Vec<u8> = (0..buf.len()).map(|index| index as u8).collect();
        assert_eq!(buf, expected);
    }

    #[test]
    fn read_flash_uses_four_byte_address() {
        let mut info = info_16m();
        info.address_length = 4;
        info.capacity = 32 * 1024 * 1024;
        let mut spi = MockSpi::new(SWAP_LEN, COMMAND_MAX);
        let mut buf = [0u8; 4];
        read_flash(&mut spi, &info, 0x0012_3456, &mut buf).expect("read");
        assert_eq!(spi.swap_writes[0], vec![OPCODE_READ, 0x00, 0x12, 0x34, 0x56]);
    }

    #[test]
    fn write_flash_batches_page_sized_programs() {
        let mut info = info_16m();
        info.write_granularity = 1; // xfel 会把整段当成一次 PROG；这里必须按页截断
        let mut spi = MockSpi::new(SWAP_LEN, COMMAND_MAX);
        let data = vec![0x5au8; 1000];
        write_flash(&mut spi, &info, 0, &data).expect("write");
        assert_eq!(spi.commands.len(), 1, "1000 字节能塞进一个命令缓冲");
        let txbufs = spi.txbufs();
        assert_eq!(txbufs.len(), 4, "1000 字节按 256 字节一页切成 4 条 PROG");
        assert!(txbufs.iter().all(|(_, len)| *len <= 256 + 4));
        assert_eq!(txbufs[0], (SWAP_ADDR, 4 + 256));
        assert_eq!(txbufs[3].1, 4 + 232);
        assert_eq!(spi.swap_writes[0].len(), 4 * 4 + 1000, "4 条 PROG 各带 4 字节 opcode/地址前缀");
        assert_eq!(&spi.swap_writes[0][..4], &[OPCODE_PROG, 0x00, 0x00, 0x00]);
        assert_eq!(&spi.swap_writes[0][260..264], &[OPCODE_PROG, 0x00, 0x01, 0x00], "第二条 PROG 地址递增到 0x100");
        assert_eq!(&spi.swap_writes[0][4..260], &data[..256]);
    }

    #[test]
    fn write_flash_never_crosses_a_page_boundary() {
        let mut info = info_16m();
        info.write_granularity = 1;
        let mut spi = MockSpi::new(SWAP_LEN, COMMAND_MAX);
        let data = vec![0xa5u8; 600];
        write_flash(&mut spi, &info, 0xf0, &data).expect("write");
        let txbufs = spi.txbufs();
        assert_eq!(txbufs[0], (SWAP_ADDR, 4 + 16), "从 0xF0 起先写满本页");
        assert_eq!(txbufs[1], (SWAP_ADDR + 20, 4 + 256));
        let addresses: Vec<u8> = spi.swap_writes[0].chunks(1).map(|chunk| chunk[0]).collect();
        assert_eq!(&addresses[..4], &[OPCODE_PROG, 0x00, 0x00, 0xf0]);
        assert_eq!(&addresses[20..24], &[OPCODE_PROG, 0x00, 0x01, 0x00]);
    }

    #[test]
    fn write_flash_respects_command_and_swap_limits() {
        let mut info = info_16m();
        info.write_granularity = 256;
        // 交换缓冲只放得下 2 条 PROG（2*(256+4) = 520 > 512），命令缓冲也只够 2 条。
        let mut spi = MockSpi::new(512, WRITE_COMMAND_LEN * 2 + 1);
        let data = vec![0x11u8; 1024];
        write_flash(&mut spi, &info, 0, &data).expect("write");
        assert_eq!(spi.commands.len(), 4, "512 字节交换缓冲只放得下一条 260 字节的 PROG");
        assert!(spi.swap_writes.iter().all(|buffer| buffer.len() <= 512));
        assert!(spi.commands.iter().all(|cmd| cmd.len() <= WRITE_COMMAND_LEN * 2 + 1));
        let total: usize = spi.swap_writes.iter().map(|buffer| buffer.len() - 4).sum();
        assert_eq!(total, 1024);
    }

    #[test]
    fn write_flash_rejects_out_of_range_and_empty_buffers() {
        let mut spi = MockSpi::new(SWAP_LEN, COMMAND_MAX);
        let err = format!("{:#}", write_flash(&mut spi, &info_16m(), 16 * 1024 * 1024 - 4, &[0u8; 8]).unwrap_err());
        assert!(err.contains("越界"), "{err}");
        assert!(write_flash(&mut spi, &info_16m(), 0, &[]).is_err());
        let mut tiny = MockSpi::new(4, 4);
        let err = format!("{:#}", write_flash(&mut tiny, &info_16m(), 0, &[1, 2, 3, 4]).unwrap_err());
        assert!(err.contains("缓冲过小"), "{err}");
    }

    #[test]
    fn command_buffer_validation_rejects_bad_buffers() {
        assert!(check_command_buffer(&[SPI_CMD_END], 4).is_ok());
        assert!(format!("{:#}", check_command_buffer(&[], 4).unwrap_err()).contains("不能为空"));
        assert!(format!("{:#}", check_command_buffer(&[SPI_CMD_SELECT, SPI_CMD_END], 1).unwrap_err()).contains("超过上限"));
        assert!(format!("{:#}", check_command_buffer(&[SPI_CMD_SELECT], 4).unwrap_err()).contains("SPI_CMD_END"));
    }

    #[test]
    fn validate_info_rejects_unusable_chips() {
        let mut info = info_16m();
        info.capacity = 0;
        assert!(format!("{:#}", validate_info(&info).unwrap_err()).contains("容量识别为 0"));
        let mut info = info_16m();
        info.address_length = 2;
        assert!(format!("{:#}", validate_info(&info).unwrap_err()).contains("地址长度"));
        let mut info = info_16m();
        info.address_length = 3;
        info.capacity = 32 * 1024 * 1024;
        assert!(format!("{:#}", validate_info(&info).unwrap_err()).contains("4 字节地址"));
        let mut info = info_16m();
        info.capacity = MAX_CAPACITY * 2;
        info.address_length = 4;
        assert!(format!("{:#}", validate_info(&info).unwrap_err()).contains("支持上限"));
        let mut info = info_16m();
        info.opcode_write = 0;
        assert!(format!("{:#}", validate_info(&info).unwrap_err()).contains("写入指令"));
    }
}
