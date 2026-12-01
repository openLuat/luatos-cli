// BK7258 (Air8101) native serial flasher.
//
// Protocol reference: https://github.com/openshwprojects/BK7231GUIFlashTool
//
// Flash sequence:
//   1. Read .soc (zip) entries in memory; parse info.json.
//   2. Open COM port at 115200 baud.
//   3. Toggle DTR+RTS to reset device into ROM bootloader.
//   4. LinkCheck handshake until device responds.
//   5. Switch to 2 Mbps (or force_br from info.json).
//   6. Read Flash MID; unprotect (clear BP/CMP bits in SR).
//   7. Erase sectors (4K or 64K blocks), write 4K sectors.
//   8. Optionally flash script partition.
//   9. RTS+DTR 500ms reboot then close (LuaTools `_reboot_and_close`).
//      Closing the port alone leaves Air8101 in ROM bootloader (black screen).

use anyhow::{bail, Context, Result};
use luatos_soc::{parse_addr, SocInfo};
use std::io::{self, ErrorKind, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::raw::DumpBaud;
use crate::{FlashProgress, ProgressCallback};

const SECTOR_SIZE: usize = 0x1000; // 4 KiB
const SECTORS_PER_BLOCK: usize = 16; // 64 KiB / 4 KiB
const LINK_CHECK_ACK: [u8; 8] = [0x04, 0x0E, 0x05, 0x01, 0xE0, 0xFC, 0x01, 0x00];

// ─── Low-level serial helpers ─────────────────────────────────────────────────

/// Read exactly `buf.len()` bytes within `timeout`.
fn read_exact_timeout(port: &mut (impl Read + ?Sized), buf: &mut [u8], timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut n = 0;
    while n < buf.len() {
        if Instant::now() > deadline {
            return Err(io::Error::new(ErrorKind::TimedOut, format!("Serial read timeout: got {}/{} bytes", n, buf.len())).into());
        }
        match port.read(&mut buf[n..]) {
            Ok(0) => std::thread::sleep(Duration::from_millis(1)),
            Ok(k) => n += k,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => return Err(e).context("串口读取失败"),
        }
    }
    Ok(())
}

// ─── BK7231 protocol commands ─────────────────────────────────────────────────
//
// Short command (≤255 body bytes):
//   TX: [0x01, 0xE0, 0xFC, LEN, CMD, DATA...]
//   RX: [0x04, 0x0E, LEN, 0x01, 0xE0, 0xFC, CMD, DATA...]
//
// Long command (body > 255 bytes or flash operations):
//   TX: [0x01, 0xE0, 0xFC, 0xFF, 0xF4, LEN_LO, LEN_HI, CMD, DATA...]
//   RX: [0x04, 0x0E, 0xFF, 0x01, 0xE0, 0xFC, 0xF4, LEN_LO, LEN_HI, CMD, ...]

/// Send LinkCheck and verify response. Uses a short 2ms window.
fn link_check_once(port: &mut dyn serialport::SerialPort) -> bool {
    let _ = port.clear(serialport::ClearBuffer::Input);
    let tx = [0x01u8, 0xE0, 0xFC, 0x01, 0x00];
    if port.write_all(&tx).is_err() || port.flush().is_err() {
        return false;
    }
    let mut buf = [0u8; 8];
    let deadline = Instant::now() + Duration::from_millis(2);
    let mut n = 0;
    while n < 8 && Instant::now() < deadline {
        match port.read(&mut buf[n..]) {
            Ok(k) if k > 0 => n += k,
            _ => {}
        }
    }
    n >= 8 && buf == LINK_CHECK_ACK
}

/// Toggle DTR+RTS to force device into ROM bootloader, then wait for LinkCheck ACK.
///
/// Uses the 5-phase pulse pattern:
///   (DTR=1,RTS=1,50ms) → (0,0,20ms) → (1,0,50ms) → (0,1,50ms) → (0,0) → link checks
///
/// Port read timeout MUST be 1ms — the bootloader window is narrow (~8ms).
fn get_bus(port: &mut dyn serialport::SerialPort) -> Result<bool> {
    let _ = port.set_timeout(Duration::from_millis(1));

    // Initialize to known state
    let _ = port.write_data_terminal_ready(false);
    let _ = port.write_request_to_send(false);
    std::thread::sleep(Duration::from_millis(50));

    for _attempt in 0..30u32 {
        // 5-phase DTR/RTS pulse pattern
        let _ = port.write_data_terminal_ready(true);
        let _ = port.write_request_to_send(true);
        std::thread::sleep(Duration::from_millis(50));

        let _ = port.write_data_terminal_ready(false);
        let _ = port.write_request_to_send(false);
        std::thread::sleep(Duration::from_millis(20));

        let _ = port.write_data_terminal_ready(true);
        let _ = port.write_request_to_send(false);
        std::thread::sleep(Duration::from_millis(50));

        // Phase 4: DTR=0 (release reset), RTS=1 (bootloader mode)
        let _ = port.write_data_terminal_ready(false);
        let _ = port.write_request_to_send(true);
        std::thread::sleep(Duration::from_millis(50));

        let _ = port.write_data_terminal_ready(false);
        let _ = port.write_request_to_send(false);

        // Try LinkCheck rapidly — bootloader window opens within ~8ms
        for _ in 0..200 {
            if link_check_once(port) {
                let _ = port.set_timeout(Duration::from_millis(200));
                return Ok(true);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let _ = port.set_timeout(Duration::from_millis(200));
    Ok(false)
}

/// Switch baud rate. Sends command to device, waits, then switches host side.
fn set_baud_rate(port: &mut dyn serialport::SerialPort, baud: u32, delay_ms: u64) -> Result<bool> {
    let [b0, b1, b2, b3] = baud.to_le_bytes();
    let d = delay_ms as u8;
    let tx = [0x01u8, 0xE0, 0xFC, 0x06, 0x0F, b0, b1, b2, b3, d];

    // Drain stale ACKs
    let _ = port.clear(serialport::ClearBuffer::Input);
    std::thread::sleep(Duration::from_millis(50));
    let _ = port.clear(serialport::ClearBuffer::Input);

    port.write_all(&tx)?;
    port.flush()?;
    std::thread::sleep(Duration::from_millis(10));
    std::thread::sleep(Duration::from_millis(delay_ms / 2));
    port.set_baud_rate(baud).context("Failed to change host baud rate")?;

    let mut buf = [0u8; 8];
    if read_exact_timeout(port, &mut buf, Duration::from_millis(600)).is_err() {
        return Ok(false);
    }
    if buf[..2] != [0x04, 0x0E] || buf[3..7] != [0x01, 0xE0, 0xFC, 0x0F] {
        return Ok(false);
    }
    match buf[2] {
        5 => Ok(buf[7] == 0), // 仅返回状态的短应答
        9 => {
            // SDK cmd_set_br_handler 在新速率下回显波特率与延时；收齐后再发下一条命令。
            let mut tail = [0u8; 4];
            read_exact_timeout(port, &mut tail, Duration::from_millis(600))?;
            Ok([buf[7], tail[0], tail[1], tail[2]] == baud.to_le_bytes() && tail[3] == d)
        }
        _ => Ok(false),
    }
}

/// Read flash JEDEC ID (Manufacturer, Memory Type, Capacity).
fn get_flash_mid(port: &mut dyn serialport::SerialPort) -> Result<u32> {
    let tx = [0x01u8, 0xE0, 0xFC, 0xFF, 0xF4, 0x05, 0x00, 0x0E, 0x9F, 0x00, 0x00, 0x00];
    let _ = port.clear(serialport::ClearBuffer::Input);
    port.write_all(&tx)?;
    port.flush()?;
    let mut buf = [0u8; 15];
    read_exact_timeout(port, &mut buf, Duration::from_secs(3))?;
    if buf[0] != 0x04 || buf[1] != 0x0E || buf[2] != 0xFF {
        bail!("GetFlashMID: bad response prefix {:02x?}", &buf[..4]);
    }
    let mid = buf[12] as u32 | ((buf[13] as u32) << 8) | ((buf[14] as u32) << 16);
    Ok(mid)
}

/// Read one flash Status Register byte.
fn read_flash_sr(port: &mut dyn serialport::SerialPort, sr_cmd: u8) -> Result<u8> {
    let tx = [0x01u8, 0xE0, 0xFC, 0xFF, 0xF4, 0x02, 0x00, 0x0C, sr_cmd];
    let _ = port.clear(serialport::ClearBuffer::Input);
    port.write_all(&tx)?;
    port.flush()?;
    let mut buf = [0u8; 13];
    read_exact_timeout(port, &mut buf, Duration::from_secs(2))?;
    if buf[0] != 0x04 || buf[1] != 0x0E || buf[2] != 0xFF {
        bail!("ReadFlashSR 0x{:02x}: bad response prefix", sr_cmd);
    }
    Ok(buf[11])
}

/// Write 1-byte flash Status Register.
fn write_flash_sr_1(port: &mut dyn serialport::SerialPort, wr_cmd: u8, val: u8) -> Result<()> {
    let tx = [0x01u8, 0xE0, 0xFC, 0xFF, 0xF4, 0x03, 0x00, 0x0D, wr_cmd, val];
    let _ = port.clear(serialport::ClearBuffer::Input);
    port.write_all(&tx)?;
    port.flush()?;
    let mut buf = [0u8; 13];
    read_exact_timeout(port, &mut buf, Duration::from_secs(2))?;
    if buf[0] != 0x04 || buf[1] != 0x0E || buf[2] != 0xFF {
        bail!("WriteFlashSR1: bad response prefix");
    }
    Ok(())
}

/// Write 2-byte flash Status Register (SR1+SR2 simultaneously).
fn write_flash_sr_2(port: &mut dyn serialport::SerialPort, wr_cmd: u8, val: u16) -> Result<()> {
    let [v0, v1] = val.to_le_bytes();
    let tx = [0x01u8, 0xE0, 0xFC, 0xFF, 0xF4, 0x04, 0x00, 0x0D, wr_cmd, v0, v1];
    let _ = port.clear(serialport::ClearBuffer::Input);
    port.write_all(&tx)?;
    port.flush()?;
    let mut buf = [0u8; 14];
    read_exact_timeout(port, &mut buf, Duration::from_secs(2))?;
    if buf[0] != 0x04 || buf[1] != 0x0E || buf[2] != 0xFF {
        bail!("WriteFlashSR2: bad response prefix");
    }
    Ok(())
}

/// Erase one sector/block. `sz_cmd`: 0x20 = 4K sector, 0xD8 = 64K block.
fn erase_sector(port: &mut dyn serialport::SerialPort, addr: u32, sz_cmd: u8) -> Result<bool> {
    let [a0, a1, a2, a3] = addr.to_le_bytes();
    let tx = [0x01u8, 0xE0, 0xFC, 0xFF, 0xF4, 0x06, 0x00, 0x0F, sz_cmd, a0, a1, a2, a3];
    let _ = port.clear(serialport::ClearBuffer::Input);
    port.write_all(&tx)?;
    port.flush()?;
    let timeout = if sz_cmd == 0xD8 { Duration::from_secs(15) } else { Duration::from_secs(5) };
    let mut buf = [0u8; 16];
    match read_exact_timeout(port, &mut buf, timeout) {
        Ok(_) => {}
        Err(e) => {
            log::warn!("Erase timeout at 0x{:08x} (sz=0x{:02x}): {}", addr, sz_cmd, e);
            return Ok(false);
        }
    }
    let ok = buf[0] == 0x04 && buf[1] == 0x0E && buf[2] == 0xFF;
    if !ok {
        log::warn!("Erase bad response at 0x{:08x}: {:02x?}", addr, &buf[..5]);
    }
    Ok(ok)
}

/// Write one 4096-byte sector.
fn write_sector_4k(port: &mut dyn serialport::SerialPort, addr: u32, data: &[u8; SECTOR_SIZE]) -> Result<bool> {
    let [a0, a1, a2, a3] = addr.to_le_bytes();
    let [l0, l1] = 4101u16.to_le_bytes();
    let mut tx = Vec::with_capacity(4108);
    tx.extend_from_slice(&[0x01, 0xE0, 0xFC, 0xFF, 0xF4, l0, l1, 0x07, a0, a1, a2, a3]);
    tx.extend_from_slice(data.as_slice());

    let _ = port.clear(serialport::ClearBuffer::Input);
    port.write_all(&tx)?;
    port.flush()?;

    let mut buf = [0u8; 15];
    match read_exact_timeout(port, &mut buf, Duration::from_secs(8)) {
        Ok(_) => {}
        Err(e) => {
            log::warn!("Write timeout at 0x{:08x}: {}", addr, e);
            return Ok(false);
        }
    }
    if buf[0] != 0x04 || buf[1] != 0x0E || buf[2] != 0xFF {
        log::warn!("Write bad response at 0x{:08x}: {:02x?}", addr, &buf[..5]);
        return Ok(false);
    }
    let echo = u32::from_le_bytes([buf[11], buf[12], buf[13], buf[14]]);
    if echo != addr {
        log::warn!("Write addr mismatch: sent 0x{:08x} got echo 0x{:08x}", addr, echo);
        return Ok(false);
    }
    Ok(true)
}

/// 设备端 CRC32 校验（`CMD 0x10`），覆盖 `[start_addr, end_addr]`。
///
/// 该 CRC 由 bootloader 计算，主机端无法复现同一算法，因此**不能作为写入是否正确的
/// 判据**。真校验走 `read_flash_range()` 主机端读回比对。
/// 这里保留它用于排障诊断与真机探针（`hw_probe_bk7258_read`）。
#[allow(dead_code)]
fn check_crc(port: &mut dyn serialport::SerialPort, start_addr: u32, end_addr: u32) -> Result<u32> {
    let [s0, s1, s2, s3] = start_addr.to_le_bytes();
    let [e0, e1, e2, e3] = end_addr.to_le_bytes();
    let tx = [0x01u8, 0xE0, 0xFC, 0x09, 0x10, s0, s1, s2, s3, e0, e1, e2, e3];
    let _ = port.clear(serialport::ClearBuffer::Input);
    port.write_all(&tx)?;
    port.flush()?;
    let mut buf = [0u8; 11];
    read_exact_timeout(port, &mut buf, Duration::from_secs(10))?;
    if buf[0] != 0x04 || buf[1] != 0x0E || buf[6] != 0x10 {
        bail!("CheckCRC: bad response {:02x?}", buf);
    }
    Ok(u32::from_le_bytes([buf[7], buf[8], buf[9], buf[10]]))
}

// ─── Flash read ──────────────────────────────────────────────────────────────
//
// 协议来源：SDK `cp/components/bk_download/dl_protocol.h` / `dl_protocol.c`
//   FLASH_CMD_READ        = 0x08,  // 请求 addr(4) + size(u8)，size ≤ 255
//   FLASH_CMD_SECTOR_READ = 0x09,  // 请求 addr(4)，固定回读 0x1000 字节
//
// 注意帧内 LEN **包含 CMD 字节本身**（handler 收到的是 cmd_len - 1）：
//   0x08 → LEN = 1 + 4 + 1 = 6，0x09 → LEN = 1 + 4 = 5。
//
// 应答布局（tx_rsp_for_flash_cmd_hdr）：
//   [0..3]=04 0E FF [3..7]=01 E0 FC F4 [7..9]=LEN_LE [9]=CMD [10]=status [11..]=payload
// 其中 payload = addr(4) + data(size)。

/// `FLASH_CMD_READ` 单次最大读取字节数（size 是 u8）。
const FLASH_READ_MAX: usize = 255;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlashReadMode {
    SectorFirst,
    SmallPackets,
}

#[cfg(any(windows, test))]
fn windows_dump_mode(port: &str, ports: &[serialport::SerialPortInfo]) -> FlashReadMode {
    use serialport::SerialPortType;

    let name = port.strip_prefix(r"\\.\").or_else(|| port.strip_prefix(r"\\?\")).unwrap_or(port);
    match ports.iter().find(|p| p.port_name.eq_ignore_ascii_case(name)).map(|p| &p.port_type) {
        Some(SerialPortType::UsbPort(usb)) if (usb.vid, usb.pid) == (0x1a86, 0x7523) => FlashReadMode::SmallPackets,
        // 枚举失败或端口身份未知时也用小包，避免漏识别 CH340 后静默走高速读取。
        None | Some(SerialPortType::Unknown) => FlashReadMode::SmallPackets,
        _ => FlashReadMode::SectorFirst,
    }
}

/// 成功应答的 LEN 必须等于本次请求的数据量 + 地址回显(4) + CMD/status(2)。
fn read_flash_rsp_hdr(port: &mut (impl Read + ?Sized), cmd: u8, size: usize) -> Result<u8> {
    let mut hdr = [0u8; 11];
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        read_exact_timeout(port, &mut hdr[..3], deadline.saturating_duration_since(Instant::now()))?;
        anyhow::ensure!(hdr[..2] == [0x04, 0x0e], "Flash 读回应答前缀异常：{:02x?}", &hdr[..3]);
        if hdr[2] == 0xff {
            break;
        }
        let mut short = vec![0u8; 3 + usize::from(hdr[2])];
        short[..3].copy_from_slice(&hdr[..3]);
        read_exact_timeout(port, &mut short[3..], deadline.saturating_duration_since(Instant::now()))?;
        // 连续 LinkCheck 的最后一条应答可能滞后；只跳过完整匹配的握手应答。
        anyhow::ensure!(short == LINK_CHECK_ACK, "Flash cmd 0x{cmd:02X} 收到短应答：{short:02x?}");
    }
    read_exact_timeout(port, &mut hdr[3..], deadline.saturating_duration_since(Instant::now()))?;
    anyhow::ensure!(hdr[..7] == [0x04, 0x0E, 0xFF, 0x01, 0xE0, 0xFC, 0xF4], "Flash 读回应答头异常：{:02x?}", &hdr[..7]);
    anyhow::ensure!(hdr[9] == cmd, "Flash 读回命令不匹配：期望 0x{cmd:02X}，收到 0x{:02X}", hdr[9]);
    let len = usize::from(u16::from_le_bytes([hdr[7], hdr[8]]));
    let status = hdr[10];
    anyhow::ensure!(status != 0 || len == size + 6, "Flash 读回长度异常：期望 {}，收到 {len}", size + 6);
    Ok(status)
}

/// 一次只发一条读命令，收齐并核对该条应答后才允许发下一条。
fn flash_cmd_exchange(port: &mut dyn serialport::SerialPort, tx: &[u8], addr: u32, size: usize, mode: FlashReadMode) -> Result<Vec<u8>> {
    let cmd = tx[7];
    let (mut retries, body_timeout) = match mode {
        FlashReadMode::SectorFirst => (2, Duration::from_secs(20)),
        FlashReadMode::SmallPackets => (1, Duration::from_secs(2)),
    };
    loop {
        match mode {
            FlashReadMode::SectorFirst => {
                let _ = port.clear(serialport::ClearBuffer::Input);
                port.write_all(tx)?;
                port.flush()?;
            }
            // 直接写串口不经用户态缓冲；设备应答即确认发出，无需逐包 FlushFileBuffers。
            FlashReadMode::SmallPackets => port.write_all(tx)?,
        }
        let result = match read_flash_rsp_hdr(port, cmd, size) {
            Ok(0) => {
                let mut body = vec![0u8; 4 + size];
                read_exact_timeout(port, &mut body, body_timeout).map(|()| body)
            }
            Ok(status) => bail!("Flash cmd 0x{cmd:02X} @ 0x{addr:08X}: status={status}"),
            Err(e) => Err(e),
        };
        match result {
            Ok(body) => {
                anyhow::ensure!(body[..4] == addr.to_le_bytes(), "Flash 读回地址不匹配：期望 0x{addr:08X}，收到 {:02x?}", &body[..4]);
                return Ok(body[4..].to_vec());
            }
            Err(e) => {
                let timed_out = e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == ErrorKind::TimedOut);
                if retries == 0 || (mode == FlashReadMode::SmallPackets && !timed_out) {
                    return Err(e).with_context(|| format!("Flash cmd 0x{cmd:02X} @ 0x{addr:08X} 读回失败"));
                }
                log::debug!("Flash cmd 0x{cmd:02X} @ 0x{addr:08X} 读回失败，剩余 {retries} 次重试：{e}");
                retries -= 1;
                if mode == FlashReadMode::SmallPackets {
                    log::warn!("Flash @ 0x{addr:08X} 小包超时，丢弃残包并原址重读一次：{e}");
                    discard_late_read_data(port)?;
                } else {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }
}

/// `FLASH_CMD_SECTOR_READ`(0x09)：读取一个 4K 扇区。
///
/// 先走 0x09 一次读 4K（快），但实测 2Mbps 下 4111 字节的突发应答会随机丢
/// 尾部几个字节（观察到 4109/4111、4096/4100）。失败时用不超过 255 字节的小包
/// 读完整个扇区，最后一个包还需读 16 字节。
fn read_flash_sector(port: &mut dyn serialport::SerialPort, addr: u32) -> Result<Vec<u8>> {
    if let Ok(data) = read_flash_sector_fast(port, addr) {
        return Ok(data);
    }
    log::debug!("read_flash_sector: 0x{addr:08X} 0x09 突发读失败，降级为 0x08 小包读");
    read_small_chunks(addr, SECTOR_SIZE, |at, size| read_flash_small(port, at, size, FlashReadMode::SectorFirst))
}

/// `FLASH_CMD_SECTOR_READ`(0x09)` 快速路径。
fn read_flash_sector_fast(port: &mut dyn serialport::SerialPort, addr: u32) -> Result<Vec<u8>> {
    let [a0, a1, a2, a3] = addr.to_le_bytes();
    // LEN = 1(cmd) + 4(addr)
    let tx = [0x01u8, 0xE0, 0xFC, 0xFF, 0xF4, 0x05, 0x00, 0x09, a0, a1, a2, a3];
    flash_cmd_exchange(port, &tx, addr, SECTOR_SIZE, FlashReadMode::SectorFirst)
}

/// 一次正常的串口读超时（200 ms）表示线路已安静。读掉滞留字节，不调用 PurgeComm。
fn discard_late_read_data(port: &mut dyn serialport::SerialPort) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut buf = [0u8; 256];
    while Instant::now() < deadline {
        match port.read(&mut buf) {
            Ok(0) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::TimedOut => return Ok(()),
            Err(e) if e.kind() != ErrorKind::Interrupted => return Err(e).context("清理上次读回的残包失败"),
            _ => continue,
        }
    }
    bail!("串口仍在接收数据，停止本次读回")
}

/// `FLASH_CMD_READ`(0x08)：读取 `size`（≤255）字节。
fn read_flash_small(port: &mut dyn serialport::SerialPort, addr: u32, size: u8, mode: FlashReadMode) -> Result<Vec<u8>> {
    let [a0, a1, a2, a3] = addr.to_le_bytes();
    // LEN = 1(cmd) + 4(addr) + 1(size)
    let tx = [0x01u8, 0xE0, 0xFC, 0xFF, 0xF4, 0x06, 0x00, 0x08, a0, a1, a2, a3, size];
    flash_cmd_exchange(port, &tx, addr, usize::from(size), mode)
}

/// 按小包连续读回区间，整扇区降级和不足一扇区的尾段共用。
fn read_small_chunks(addr: u32, len: usize, mut read: impl FnMut(u32, u8) -> Result<Vec<u8>>) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len);
    for offset in (0..len).step_by(FLASH_READ_MAX) {
        let at = addr.checked_add(u32::try_from(offset)?).context("Flash 地址溢出")?;
        let size = (len - offset).min(FLASH_READ_MAX) as u8;
        out.extend(read(at, size)?);
    }
    Ok(out)
}

/// 读取任意长度的 flash 区间。
///
/// 常规路径整扇区走 0x09；小包模式从第一包起就只发 0x08。
fn read_flash_range(port: &mut dyn serialport::SerialPort, addr: u32, len: u64, cancel: &AtomicBool, mode: FlashReadMode, mut on_read: impl FnMut(usize)) -> Result<Vec<u8>> {
    anyhow::ensure!(len <= u64::from(u32::MAX - addr) + 1, "读回范围超出 32 位 Flash 地址空间");
    let len = usize::try_from(len)?;
    let mut out = Vec::with_capacity(len);
    if mode == FlashReadMode::SmallPackets {
        // 给握手末尾在途的 LinkCheck 应答留出周转时间，在首条读命令前仅清一次输入。
        std::thread::sleep(Duration::from_millis(50));
        port.clear(serialport::ClearBuffer::Input).context("清理握手残留应答失败")?;
    }
    for offset in (0..len).step_by(SECTOR_SIZE) {
        crate::raw::check_cancel(cancel)?;
        let at = addr + offset as u32;
        let size = (len - offset).min(SECTOR_SIZE);
        let data = if mode == FlashReadMode::SectorFirst && size == SECTOR_SIZE {
            read_flash_sector(port, at)?
        } else {
            read_small_chunks(at, size, |at, size| {
                crate::raw::check_cancel(cancel)?;
                read_flash_small(port, at, size, mode)
            })?
        };
        anyhow::ensure!(data.len() == size, "Flash 读回不完整：0x{at:08X} 期望 {size} 字节，实际 {} 字节", data.len());
        out.extend(data);
        on_read(out.len());
    }
    Ok(out)
}

// ─── Flash unprotect ──────────────────────────────────────────────────────────

/// Look up SR parameters for a given Flash MID.
fn flash_sr_params(mid: u32) -> (usize, [u8; 2], u32) {
    const M2: u32 = 0x407C; // 2-byte: clear CMP + BP0-BP4
    const M1: u32 = 0x007C; // 1-byte: clear BP0-BP4 only

    match mid {
        0x144051 | 0x134051 | 0x14405E | 0x13405E | 0x13311C => (1, [0x05, 0xFF], M1),
        0x1464C8 => (1, [0x05, 0xFF], M1),
        0x15701C => (1, [0x05, 0xFF], 0x003C),
        0x1423C2 | 0x1523C2 => (2, [0x05, 0x15], 0x3012),
        0x1560C4 => (2, [0x05, 0x35], M2),
        _ => {
            let cap = (mid >> 16) & 0xFF;
            if cap >= 0x14 {
                (2, [0x05, 0x35], M2)
            } else {
                (1, [0x05, 0x35], M1)
            }
        }
    }
}

/// Clear write-protection bits in the flash Status Register(s).
fn unprotect_flash(port: &mut dyn serialport::SerialPort, mid: u32) -> Result<()> {
    let (sz_sr, rd_cmds, cw_msk) = flash_sr_params(mid);
    let sr1 = read_flash_sr(port, rd_cmds[0])?;
    let sr_val: u16 = if sz_sr >= 2 && rd_cmds[1] != 0xFF {
        let sr2 = read_flash_sr(port, rd_cmds[1]).unwrap_or(0);
        ((sr2 as u16) << 8) | (sr1 as u16)
    } else {
        sr1 as u16
    };
    let new_val = sr_val & !(cw_msk as u16);
    if new_val == sr_val {
        log::info!("Flash already unprotected (SR=0x{:04x})", sr_val);
        return Ok(());
    }
    log::info!("Unprotect: SR 0x{:04x} → 0x{:04x}", sr_val, new_val);
    if sz_sr >= 2 && rd_cmds[1] != 0xFF {
        write_flash_sr_2(port, 0x01, new_val)?;
    } else {
        write_flash_sr_1(port, 0x01, new_val as u8)?;
    }
    std::thread::sleep(Duration::from_millis(20));
    Ok(())
}

// ─── Erase + write primitives ─────────────────────────────────────────────────

/// Erase `num_sectors` × 4K sectors starting at `start_addr`.
/// Uses 64K block erases where possible for speed.
fn erase_range<F>(port: &mut dyn serialport::SerialPort, start_addr: u32, num_sectors: usize, mut progress_cb: F) -> Result<()>
where
    F: FnMut(usize, usize) -> bool,
{
    let mut current = start_addr as usize / SECTOR_SIZE;
    let end = current + num_sectors;
    let mut done = 0usize;

    macro_rules! do_erase_4k {
        () => {{
            let addr = (current * SECTOR_SIZE) as u32;
            let mut ok = false;
            for _ in 0..5 {
                if erase_sector(port, addr, 0x20)? {
                    ok = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if !ok {
                bail!("4K erase failed at 0x{:08x} after 5 retries", addr);
            }
            current += 1;
            done += 1;
            if !progress_cb(done.min(num_sectors), num_sectors) {
                return Ok(());
            }
        }};
    }

    // 1. Align to 64K block boundary with 4K erases
    while current < end && !current.is_multiple_of(SECTORS_PER_BLOCK) {
        do_erase_4k!();
    }
    // 2. 64K block erases
    while end - current >= SECTORS_PER_BLOCK {
        let addr = (current * SECTOR_SIZE) as u32;
        let mut ok = false;
        for _ in 0..5 {
            if erase_sector(port, addr, 0xD8)? {
                ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !ok {
            bail!("64K erase failed at 0x{:08x} after 5 retries", addr);
        }
        current += SECTORS_PER_BLOCK;
        done += SECTORS_PER_BLOCK;
        if !progress_cb(done.min(num_sectors), num_sectors) {
            return Ok(());
        }
    }
    // 3. Remaining 4K erases
    while current < end {
        do_erase_4k!();
    }
    Ok(())
}

/// Erase then write `data` to flash at `start_addr`.
#[allow(clippy::too_many_arguments)]
fn flash_data(
    port: &mut dyn serialport::SerialPort,
    data: &[u8],
    start_addr: u32,
    pct_start: f32,
    pct_end: f32,
    label: &str,
    cancel: &AtomicBool,
    on_progress: &ProgressCallback,
) -> Result<()> {
    let num_sectors = data.len().div_ceil(SECTOR_SIZE);
    let erase_end = pct_start + (pct_end - pct_start) * 0.4;

    // Erase phase
    erase_range(port, start_addr, num_sectors, |done, total| {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let pct = pct_start + (erase_end - pct_start) * (done as f32 / total as f32);
        on_progress(&FlashProgress::info("Erasing", pct, &format!("{label} – erasing {done}/{total}")).with_region(label));
        true
    })?;

    if cancel.load(Ordering::Relaxed) {
        bail!("Flash cancelled by user");
    }
    on_progress(&FlashProgress::info("Writing", erase_end, &format!("{label} – erase done, writing…")).with_region(label));

    // Write phase
    for i in 0..num_sectors {
        if cancel.load(Ordering::Relaxed) {
            bail!("Flash cancelled by user");
        }
        let offset = i * SECTOR_SIZE;
        let end_off = (offset + SECTOR_SIZE).min(data.len());
        let addr = start_addr
            .checked_add(offset as u32)
            .ok_or_else(|| anyhow::anyhow!("Flash 地址溢出: start={:#x} offset={:#x}", start_addr, offset))?;

        let mut sector = [0xFFu8; SECTOR_SIZE];
        sector[..end_off - offset].copy_from_slice(&data[offset..end_off]);

        let mut ok = false;
        for attempt in 0..3 {
            match write_sector_4k(port, addr, &sector)? {
                true => {
                    ok = true;
                    break;
                }
                false => {
                    log::warn!("Retry write sector {} attempt {}", i, attempt + 1);
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        if !ok {
            bail!("Write failed at 0x{:08x} after 3 retries", addr);
        }

        let pct = erase_end + (pct_end - erase_end) * ((i + 1) as f32 / num_sectors as f32);
        on_progress(&FlashProgress::info("Writing", pct, &format!("{label} – writing {}/{num_sectors}", i + 1)).with_region(label));
    }
    Ok(())
}

// ─── Public API ───────────────────────────────────────────────────────────────

/// LuaTools `_reboot_and_close`: RTS+DTR high 500ms, then release, then close.
/// Air8101 stays in ROM bootloader (black LCD) if the port is only dropped.
fn reboot_and_close(mut serial: Box<dyn serialport::SerialPort>) {
    reboot_port(&mut *serial);
    drop(serial);
}

/// 复位序列本体（不负责关闭串口）。
/// raw 路径借用句柄调用，句柄由调用方随后释放，效果与 `reboot_and_close` 一致。
fn reboot_port(serial: &mut dyn serialport::SerialPort) {
    let _ = serial.set_baud_rate(115_200);
    let _ = serial.write_data_terminal_ready(true);
    let _ = serial.write_request_to_send(true);
    std::thread::sleep(Duration::from_millis(500));
    let _ = serial.write_data_terminal_ready(false);
    let _ = serial.write_request_to_send(false);
    std::thread::sleep(Duration::from_millis(100));
}

/// Full BK7258 (Air8101) flash routine via native ISP (firmware + optional script).
///
/// `capture_boot_log` is accepted for API compatibility but unused.
pub fn flash_bk7258(
    soc_path: &str,
    script_folders: Option<&[&str]>,
    port: &str,
    baud_rate: Option<u32>,
    cancel: Arc<AtomicBool>,
    on_progress: ProgressCallback,
    capture_boot_log: bool,
) -> Result<Vec<String>> {
    flash_bk7258_with_debug(soc_path, script_folders, port, baud_rate, cancel, on_progress, capture_boot_log, None)
}

/// 全量刷机并可覆盖 Lua 调试级别；未指定时保持 SOC 配置。
#[allow(clippy::too_many_arguments)]
pub fn flash_bk7258_with_debug(
    soc_path: &str,
    script_folders: Option<&[&str]>,
    port: &str,
    baud_rate: Option<u32>,
    cancel: Arc<AtomicBool>,
    on_progress: ProgressCallback,
    capture_boot_log: bool,
    luac_debug: Option<u8>,
) -> Result<Vec<String>> {
    flash_bk7258_impl(soc_path, script_folders, None, port, baud_rate, cancel, on_progress, capture_boot_log, luac_debug)
}

/// 全量刷机并传入已构建好的脚本镜像。
///
/// `script_overlay` 为 `None` 时等价于“只刷固件”；这与 `--script` 的目录入口
/// 分开，便于 `trun` 等调用方把内存镜像直接交给 BSP，避免临时目录。
#[allow(clippy::too_many_arguments)]
pub fn flash_bk7258_with_overlay(
    soc_path: &str,
    script_overlay: Option<&[u8]>,
    port: &str,
    baud_rate: Option<u32>,
    cancel: Arc<AtomicBool>,
    on_progress: ProgressCallback,
    capture_boot_log: bool,
    luac_debug: Option<u8>,
) -> Result<Vec<String>> {
    flash_bk7258_impl(soc_path, None, script_overlay, port, baud_rate, cancel, on_progress, capture_boot_log, luac_debug)
}

#[allow(clippy::too_many_arguments)]
fn flash_bk7258_impl(
    soc_path: &str,
    script_folders: Option<&[&str]>,
    script_overlay: Option<&[u8]>,
    port: &str,
    baud_rate: Option<u32>,
    cancel: Arc<AtomicBool>,
    on_progress: ProgressCallback,
    capture_boot_log: bool,
    luac_debug: Option<u8>,
) -> Result<Vec<String>> {
    cancel.store(false, Ordering::Relaxed);

    on_progress(&FlashProgress::info("Preparing", 1.0, "Reading .soc…"));

    // 1. Read .soc entries in memory (no temp extraction)
    let mut archive = luatos_soc::SocArchive::open(soc_path)?;

    // 2. info.json
    let info: SocInfo = archive.info().clone();

    let log_br = info.log_baud_rate();
    if !archive.exists(&info.rom.file) {
        bail!("ROM file '{}' not found in .soc", info.rom.file);
    }
    let _ = (log_br, capture_boot_log);

    // 3. Native ISP: handshake @ 115200, switch baud, write ROM then script.
    let flash_br = info.flash_baud_rate();
    let flash_br = baud_rate.unwrap_or(flash_br);

    let bl_addr = parse_addr(info.download.bl_addr.as_deref().unwrap_or("0")).unwrap_or(0) as u32;
    let rom_data = archive.read(&info.rom.file).with_context(|| format!("Cannot read {}", info.rom.file))?;

    on_progress(&FlashProgress::info(
        "Preparing",
        2.0,
        &format!("Firmware: {} bytes @ 0x{:x} (native mode)", rom_data.len(), bl_addr),
    ));

    // Optionally use a prebuilt script image or build script.bin from folders
    let script_payload: Option<(Vec<u8>, u32)> = if let Some(overlay) = script_overlay {
        crate::validate_script_image(&info, overlay.len(), SECTOR_SIZE)?;
        let sa = parse_addr(info.download.script_addr.as_deref().unwrap_or("0x200000")).unwrap_or(0x200000) as u32;
        on_progress(&FlashProgress::info("Building", 5.0, &format!("Script: {} bytes @ 0x{:x}", overlay.len(), sa)));
        Some((overlay.to_vec(), sa))
    } else if let Some(folders) = script_folders {
        let paths: Vec<&Path> = folders.iter().map(|f| Path::new(*f)).collect();
        let any_valid = paths.iter().any(|p| p.is_dir());
        if any_valid {
            on_progress(&FlashProgress::info("Building", 3.0, "Building script.bin from Lua files…"));
            let valid_paths: Vec<&Path> = paths.into_iter().filter(|p| p.is_dir()).collect();
            match build_script_image(&valid_paths, &info, luac_debug, &[], false) {
                Ok(data) => {
                    crate::validate_script_image(&info, data.len(), SECTOR_SIZE)?;
                    let sa = parse_addr(info.download.script_addr.as_deref().unwrap_or("0x200000")).unwrap_or(0x200000) as u32;
                    on_progress(&FlashProgress::info("Building", 5.0, &format!("Script: {} bytes @ 0x{:x}", data.len(), sa)));
                    Some((data, sa))
                }
                Err(e) => {
                    on_progress(&FlashProgress::info("Building", 5.0, &format!("[WARN] Script build failed: {e} — firmware only")));
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    if cancel.load(Ordering::Relaxed) {
        bail!("Flash cancelled by user");
    }

    on_progress(&FlashProgress::info("Connecting", 6.0, &format!("Opening {port} @ 115200…")));
    let mut serial = serialport::new(port, 115_200)
        .timeout(Duration::from_millis(200))
        .open()
        .with_context(|| format!("Cannot open serial port {port}"))?;

    on_progress(&FlashProgress::info("Connecting", 8.0, "Resetting device into bootloader…"));
    if !get_bus(&mut *serial)? {
        bail!("Cannot enter bootloader mode on {port}. Check cable and DTR/RTS wiring.");
    }
    on_progress(&FlashProgress::info("Connecting", 10.0, "Bootloader link established!"));

    if flash_br != 115_200 {
        on_progress(&FlashProgress::info("Connecting", 11.0, &format!("Switching to {flash_br} bps…")));
        match set_baud_rate(&mut *serial, flash_br, 200) {
            Ok(true) => {
                on_progress(&FlashProgress::info("Connecting", 12.0, &format!("Baud rate set to {flash_br}")));
            }
            Ok(false) => {
                on_progress(&FlashProgress::info("Connecting", 12.0, "[WARN] Baud rate switch ACK failed — continuing at 115200"));
            }
            Err(e) => {
                on_progress(&FlashProgress::info("Connecting", 12.0, &format!("[WARN] set_baud_rate error: {e}")));
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        bail!("Flash cancelled by user");
    }

    let mid = match get_flash_mid(&mut *serial) {
        Ok(m) => {
            on_progress(&FlashProgress::info("Connecting", 13.0, &format!("Flash MID: 0x{m:06x}")));
            m
        }
        Err(e) => {
            on_progress(&FlashProgress::info("Connecting", 13.0, &format!("[WARN] GetFlashMID: {e}")));
            0
        }
    };

    on_progress(&FlashProgress::info("Connecting", 14.0, "Unprotecting flash…"));
    if let Err(e) = unprotect_flash(&mut *serial, mid) {
        on_progress(&FlashProgress::info("Connecting", 14.0, &format!("[WARN] Unprotect: {e}")));
    } else {
        on_progress(&FlashProgress::info("Connecting", 15.0, "Flash unprotected"));
    }

    if cancel.load(Ordering::Relaxed) {
        bail!("Flash cancelled by user");
    }

    let fw_end_pct = if script_payload.is_some() { 80.0f32 } else { 98.0f32 };
    flash_data(&mut *serial, &rom_data, bl_addr, 15.0, fw_end_pct, "Firmware", &cancel, &on_progress)?;

    if cancel.load(Ordering::Relaxed) {
        bail!("Flash cancelled by user");
    }

    if let Some((script_data, script_addr)) = script_payload {
        flash_data(&mut *serial, &script_data, script_addr, 80.0, 98.0, "Script", &cancel, &on_progress)?;
    }

    reboot_and_close(serial);
    on_progress(&FlashProgress::done_ok("Flash complete! Device is rebooting."));
    Ok(vec![])
}

// ─── Script synthesis ─────────────────────────────────────────────────────────

const SCRIPT_VCS_DIRS: &[&str] = &[".git", ".svn", ".hg"];

/// Recursively collect files under script folders. VCS directories are skipped.
fn collect_script_files_recursive(folders: &[&Path]) -> Result<Vec<std::path::PathBuf>> {
    use walkdir::WalkDir;
    let mut files = Vec::new();
    for folder in folders {
        anyhow::ensure!(folder.exists(), "Cannot read script folder: {}", folder.display());
        for entry in WalkDir::new(folder).into_iter().filter_entry(|e| {
            !e.file_type().is_dir() || {
                let name = e.file_name().to_string_lossy();
                !SCRIPT_VCS_DIRS.iter().any(|d| name.eq_ignore_ascii_case(d))
            }
        }) {
            let entry = entry.with_context(|| format!("Cannot walk script folder: {}", folder.display()))?;
            if entry.file_type().is_file() {
                files.push(entry.into_path());
            }
        }
    }
    Ok(files)
}

/// Build a LuaDB script.bin from Lua files in `folders`.
///
/// Subdirectories are included. LuaDB 按文件名查找（`require("lcd_drv")`），
/// 因此入口名用 basename；同名文件后者覆盖前者。`extra_entries` 是最终字节，
/// 在目录产物之后合入（ctx.json 等）；`force_bk_crc` 用于保留 trun 对 BK
/// 强制 CRC 的历史行为。
pub fn build_script_image(folders: &[&Path], info: &SocInfo, luac_debug: Option<u8>, extra_entries: &[luatos_luadb::LuadbEntry], force_bk_crc: bool) -> Result<Vec<u8>> {
    let use_bkcrc = info.use_bkcrc() || force_bk_crc;
    let use_luac = info.script_use_luac();
    let bitw = info.script_bitw();
    let debug_mode = luac_debug.unwrap_or_else(|| info.script_debug_mode());

    let mut by_name: std::collections::BTreeMap<String, std::path::PathBuf> = std::collections::BTreeMap::new();
    for path in collect_script_files_recursive(folders)? {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        if let Some(prev) = by_name.insert(name.clone(), path.clone()) {
            log::warn!("script name collision: {name} ({} overwritten by {})", prev.display(), path.display());
        }
    }

    let mut entries: std::collections::BTreeMap<String, Vec<u8>> = std::collections::BTreeMap::new();

    for (name, path) in by_name {
        let data = std::fs::read(&path).with_context(|| format!("Cannot read {}", path.display()))?;

        // Compile .lua files if use_luac is enabled
        let (final_name, final_data) = if use_luac && name.ends_with(".lua") && !name.ends_with(".luac") {
            let chunk_name = format!("@{}", name);
            let bytecode = luatos_luadb::build::compile_lua_bytes(&data, &chunk_name, debug_mode, bitw).with_context(|| format!("Failed to compile {}", path.display()))?;
            let luac_name = format!("{}c", name); // .lua → .luac
            log::info!("compiled {} (bitw={}, debug_mode={})", name, bitw, debug_mode);
            (luac_name, bytecode)
        } else {
            (name, data)
        };

        entries.insert(final_name, final_data);
    }

    for entry in extra_entries {
        entries.insert(entry.basename().to_owned(), entry.data.clone());
    }

    if entries.is_empty() {
        bail!("No files found in script folders");
    }

    let entries: Vec<luatos_luadb::LuadbEntry> = entries.into_iter().map(|(filename, data)| luatos_luadb::LuadbEntry { filename, data }).collect();
    let mut data = luatos_luadb::pack_luadb(&entries)?;
    if use_bkcrc {
        data = luatos_luadb::add_bk_crc(&data);
    }

    log::info!("script.bin: {} bytes (bkcrc={}, luac={}, bitw={})", data.len(), use_bkcrc, use_luac, bitw);
    Ok(data)
}

// ─── Bootloader connection helper ─────────────────────────────────────────────

/// 以 ROM 的初始速率握手，不修改 Flash 状态寄存器。
fn enter_bootloader(port: &str, cancel: &AtomicBool, on_progress: &ProgressCallback) -> Result<Box<dyn serialport::SerialPort>> {
    crate::raw::check_cancel(cancel)?;
    on_progress(&FlashProgress::info("Connecting", 5.0, &format!("Opening {port} @ 115200…")));
    let mut serial = serialport::new(port, 115_200)
        .timeout(Duration::from_millis(200))
        .open()
        .with_context(|| format!("Cannot open serial port {port}"))?;

    on_progress(&FlashProgress::info("Connecting", 10.0, "Resetting device into bootloader…"));
    if !get_bus(&mut *serial)? {
        bail!("Cannot enter bootloader mode on {port}. Check cable and DTR/RTS wiring.");
    }
    on_progress(&FlashProgress::info("Connecting", 15.0, "Bootloader link established!"));
    crate::raw::check_cancel(cancel)?;
    Ok(serial)
}

fn connect_bootloader_link(port: &str, flash_br: u32, cancel: &AtomicBool, on_progress: &ProgressCallback) -> Result<Box<dyn serialport::SerialPort>> {
    let mut serial = enter_bootloader(port, cancel, on_progress)?;
    if flash_br != 115_200 {
        on_progress(&FlashProgress::info("Connecting", 18.0, &format!("Switching to {flash_br} bps…")));
        match set_baud_rate(&mut *serial, flash_br, 200) {
            Ok(true) => {
                on_progress(&FlashProgress::info("Connecting", 20.0, &format!("Baud rate set to {flash_br}")));
            }
            Ok(false) => {
                on_progress(&FlashProgress::info("Connecting", 20.0, "[WARN] Baud rate switch ACK failed — continuing at 115200"));
            }
            Err(e) => {
                on_progress(&FlashProgress::info("Connecting", 20.0, &format!("[WARN] set_baud_rate error: {e}")));
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        bail!("Flash cancelled by user");
    }

    Ok(serial)
}

/// 只读备份：Windows 上按当前端口的 USB 身份选模式，整个备份共用一个串口句柄。
pub(crate) fn dump_flash(port: &str, baud: DumpBaud, addr: u32, len: u64, cancel: &AtomicBool, on_progress: &ProgressCallback) -> Result<Vec<u8>> {
    #[cfg(windows)]
    let mode = windows_dump_mode(port, &serialport::available_ports().unwrap_or_default());
    #[cfg(not(windows))]
    let mode = FlashReadMode::SectorFirst;
    dump_flash_with_mode(port, baud, addr, len, cancel, on_progress, mode)
}

fn dump_flash_with_mode(port: &str, baud: DumpBaud, addr: u32, len: u64, cancel: &AtomicBool, on_progress: &ProgressCallback, mode: FlashReadMode) -> Result<Vec<u8>> {
    let baud = match (mode, baud) {
        (FlashReadMode::SmallPackets, DumpBaud::FromSoc(_)) => 115_200,
        (_, DumpBaud::FromSoc(rate) | DumpBaud::Explicit(rate)) => rate,
    };
    anyhow::ensure!(baud > 0, "读回波特率必须大于零");
    if mode == FlashReadMode::SmallPackets {
        on_progress(&FlashProgress::info(
            "Connecting",
            5.0,
            &format!("{port} 备份兼容模式：目标 {baud} bps，每包最多读取 255 字节"),
        ));
    }
    let mut serial = enter_bootloader(port, cancel, on_progress)?;
    if baud != 115_200 {
        anyhow::ensure!(set_baud_rate(&mut *serial, baud, 200)?, "未收到 {baud} bps 的有效切速应答，已停止备份");
        let host_baud = serial.baud_rate().context("读取主机串口速率失败")?;
        anyhow::ensure!(host_baud == baud, "目标速率 {baud} bps，主机实际配置 {host_baud} bps，已停止备份");
        on_progress(&FlashProgress::info("BaudRate", 20.0, &format!("{port} 已确认板端切速应答及主机波特率：{baud} bps")));
    }
    read_flash_range(&mut *serial, addr, len, cancel, mode, |read| {
        if read.is_multiple_of(SECTOR_SIZE * SECTORS_PER_BLOCK) || read as u64 == len {
            let pct = 20.0 + 79.0 * (read as f32 / len as f32);
            on_progress(&FlashProgress::info("RawDump", pct, &format!("已读回 {read}/{len} 字节")).with_region("raw"));
        }
    })
}

/// 擦写会话还需按 Flash 型号解除写保护；只读备份不走这一步。
fn connect_bootloader(port: &str, flash_br: u32, cancel: &AtomicBool, on_progress: &ProgressCallback) -> Result<Box<dyn serialport::SerialPort>> {
    let mut serial = connect_bootloader_link(port, flash_br, cancel, on_progress)?;
    match get_flash_mid(&mut *serial) {
        Ok(m) => {
            on_progress(&FlashProgress::info("Connecting", 22.0, &format!("Flash MID: 0x{m:06x}")));
            unprotect_flash(&mut *serial, m)?;
            on_progress(&FlashProgress::info("Connecting", 25.0, "Flash SR unprotected"));
        }
        Err(e) => {
            on_progress(&FlashProgress::info("Connecting", 22.0, &format!("[WARN] GetFlashMID: {e}")));
        }
    }

    Ok(serial)
}

// ─── Partition-level operations ───────────────────────────────────────────────

/// Flash only the script partition using native ISP protocol.
///
/// This is the most common operation during development:
///   get_bus → set_baud → unprotect → build LuaDB → erase+write at script_addr
pub fn flash_script_only(soc_path: &str, script_folders: &[&str], port: &str, cancel: Arc<AtomicBool>, on_progress: &ProgressCallback) -> Result<()> {
    flash_script_only_with_debug(soc_path, script_folders, port, cancel, on_progress, None)
}

/// 仅刷脚本并可覆盖 Lua 调试级别；原入口继续遵循 SOC 配置。
pub fn flash_script_only_with_debug(
    soc_path: &str,
    script_folders: &[&str],
    port: &str,
    cancel: Arc<AtomicBool>,
    on_progress: &ProgressCallback,
    luac_debug: Option<u8>,
) -> Result<()> {
    cancel.store(false, Ordering::Relaxed);
    on_progress(&FlashProgress::info("Preparing", 1.0, "Parsing SOC info…"));

    let info = luatos_soc::read_soc_info(soc_path)?;
    on_progress(&FlashProgress::info(
        "Preparing",
        3.0,
        &format!("Script addr: 0x{:06x}, baud: {}", info.script_addr(), info.flash_baud_rate()),
    ));

    on_progress(&FlashProgress::info("Building", 5.0, "Packing script LuaDB…"));
    let paths: Vec<&Path> = script_folders.iter().map(|f| Path::new(*f)).collect();
    let script_data = build_script_image(&paths, &info, luac_debug, &[], false)?;

    flash_script_data_impl(&info, &script_data, port, cancel, on_progress)
}

/// 刷写已经构建好的脚本镜像（LuaDB，可能已带 BK CRC）。
///
/// 该入口不接收目录，供 `trun` 等调用方把内存镜像直接交给 BSP。
pub fn flash_script_data(soc_path: &str, script_data: &[u8], port: &str, cancel: Arc<AtomicBool>, on_progress: &ProgressCallback) -> Result<()> {
    cancel.store(false, Ordering::Relaxed);
    let info = luatos_soc::read_soc_info(soc_path)?;
    flash_script_data_impl(&info, script_data, port, cancel, on_progress)
}

fn flash_script_data_impl(info: &SocInfo, script_data: &[u8], port: &str, cancel: Arc<AtomicBool>, on_progress: &ProgressCallback) -> Result<()> {
    let flash_br = info.flash_baud_rate();
    let script_addr = info.script_addr();

    on_progress(&FlashProgress::info("Preparing", 3.0, &format!("Script addr: 0x{script_addr:06x}, baud: {flash_br}")));
    crate::validate_script_image(info, script_data.len(), SECTOR_SIZE)?;

    // Connect bootloader
    let mut serial = connect_bootloader(port, flash_br, &cancel, on_progress)?;

    if cancel.load(Ordering::Relaxed) {
        bail!("Flash cancelled by user");
    }

    // Flash script
    flash_data(&mut *serial, script_data, script_addr, 30.0, 95.0, "Script", &cancel, on_progress)?;

    reboot_and_close(serial);
    on_progress(&FlashProgress::done_ok("Script flash complete! Device is rebooting."));
    Ok(())
}

/// Erase the filesystem partition (fill with 0xFF).
pub fn clear_filesystem(soc_path: &str, port: &str, cancel: Arc<AtomicBool>, on_progress: ProgressCallback) -> Result<()> {
    cancel.store(false, Ordering::Relaxed);
    on_progress(&FlashProgress::info("Preparing", 1.0, "Parsing SOC info…"));

    let file = std::fs::File::open(soc_path).with_context(|| format!("Cannot open {soc_path}"))?;
    let mut archive = zip::ZipArchive::new(file)?;
    let info: SocInfo = {
        let info_file = archive.by_name("info.json").context("info.json missing")?;
        serde_json::from_reader(info_file)?
    };

    let (fs_addr, fs_size) = info.filesystem_partition().context("Filesystem partition not found in info.json")?;
    let flash_br = info.flash_baud_rate();

    on_progress(&FlashProgress::info("Preparing", 3.0, &format!("FS partition: 0x{fs_addr:06x}, {fs_size} bytes")));

    let mut serial = connect_bootloader(port, flash_br, &cancel, &on_progress)?;

    if cancel.load(Ordering::Relaxed) {
        bail!("Flash cancelled by user");
    }

    let num_sectors = fs_size.div_ceil(SECTOR_SIZE);
    on_progress(&FlashProgress::info("Erasing", 30.0, &format!("Erasing {num_sectors} sectors at 0x{fs_addr:06x}…")));

    erase_range(&mut *serial, fs_addr, num_sectors, |done, total| {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let pct = 30.0 + 65.0 * (done as f32 / total as f32);
        on_progress(&FlashProgress::info("Erasing", pct, &format!("Filesystem erase {done}/{total}")));
        true
    })?;

    reboot_and_close(serial);
    on_progress(&FlashProgress::done_ok("Filesystem cleared! Device is rebooting."));
    Ok(())
}

/// Build LuaDB from script folders and flash to filesystem partition.
pub fn flash_filesystem(soc_path: &str, script_folders: &[&str], port: &str, cancel: Arc<AtomicBool>, on_progress: ProgressCallback) -> Result<()> {
    cancel.store(false, Ordering::Relaxed);
    on_progress(&FlashProgress::info("Preparing", 1.0, "Parsing SOC info…"));

    let file = std::fs::File::open(soc_path).with_context(|| format!("Cannot open {soc_path}"))?;
    let mut archive = zip::ZipArchive::new(file)?;
    let info: SocInfo = {
        let info_file = archive.by_name("info.json").context("info.json missing")?;
        serde_json::from_reader(info_file)?
    };

    let (fs_addr, fs_size) = info.filesystem_partition().context("Filesystem partition not found in info.json")?;
    let flash_br = info.flash_baud_rate();

    on_progress(&FlashProgress::info("Building", 3.0, "Packing filesystem LuaDB…"));
    let fs_data = {
        let paths: Vec<&Path> = script_folders.iter().map(|f| Path::new(*f)).collect();
        build_script_image(&paths, &info, None, &[], false)?
    };
    if fs_data.len() > fs_size {
        bail!("Filesystem data ({} bytes) exceeds partition ({} bytes)", fs_data.len(), fs_size);
    }

    let mut serial = connect_bootloader(port, flash_br, &cancel, &on_progress)?;

    if cancel.load(Ordering::Relaxed) {
        bail!("Flash cancelled by user");
    }

    flash_data(&mut *serial, &fs_data, fs_addr, 30.0, 95.0, "Filesystem", &cancel, &on_progress)?;

    reboot_and_close(serial);
    on_progress(&FlashProgress::done_ok("Filesystem flash complete! Device is rebooting."));
    Ok(())
}

/// Pack arbitrary directory files and download a raw resource partition.
pub fn flash_resources(soc_path: &str, resource_folders: &[&str], port: &str, cancel: Arc<AtomicBool>, on_progress: ProgressCallback) -> Result<Vec<String>> {
    cancel.store(false, Ordering::Relaxed);
    on_progress(&FlashProgress::info("Preparing", 1.0, "Parsing resource SOC info…").with_region("Resource"));
    let info = luatos_soc::read_soc_info(soc_path)?;
    anyhow::ensure!(info.family() == luatos_soc::ChipFamily::Bk72xx, "Resource download currently supports BK72xx only");
    let part = info.resource_partition()?;
    let fs_type = luatos_luadb::build::ResourceFsType::from_framed(part.framed);
    on_progress(
        &FlashProgress::info(
            "Building",
            3.0,
            &format!(
                "Resource: 0x{:08x}, {} bytes, {}; packing {}…",
                part.addr,
                part.size,
                fs_type.as_str(),
                if part.framed { "romfs + BK CRC framing" } else { "raw romfs" }
            ),
        )
        .with_region("Resource"),
    );
    let paths: Vec<&Path> = resource_folders.iter().map(Path::new).collect();
    let built = luatos_luadb::build::build_resource_image(&paths, part.size, fs_type)?;
    let data = built.data;
    let padded_size = data.len().checked_add(SECTOR_SIZE - 1).context("Resource image size overflow")? / SECTOR_SIZE * SECTOR_SIZE;
    anyhow::ensure!(padded_size <= part.size, "Resource sector padding exceeds partition");
    if cancel.load(Ordering::Relaxed) {
        bail!("Flash cancelled by user");
    }
    let mut serial = connect_bootloader(port, info.flash_baud_rate(), &cancel, &on_progress)?;
    flash_data(&mut *serial, &data, part.addr, 30.0, 95.0, "Resource", &cancel, &on_progress)?;
    reboot_and_close(serial);
    on_progress(&FlashProgress::done_ok("Resource flash complete! Device is rebooting.").with_region("Resource"));
    Ok(built.skipped)
}

/// Erase the FSKV (key-value) partition.
pub fn clear_fskv(soc_path: &str, port: &str, cancel: Arc<AtomicBool>, on_progress: ProgressCallback) -> Result<()> {
    cancel.store(false, Ordering::Relaxed);
    on_progress(&FlashProgress::info("Preparing", 1.0, "Parsing SOC info…"));

    let file = std::fs::File::open(soc_path).with_context(|| format!("Cannot open {soc_path}"))?;
    let mut archive = zip::ZipArchive::new(file)?;
    let info: SocInfo = {
        let info_file = archive.by_name("info.json").context("info.json missing")?;
        serde_json::from_reader(info_file)?
    };

    let (kv_addr, kv_size) = info.kv_partition().context("FSKV partition not found in info.json")?;
    let flash_br = info.flash_baud_rate();

    on_progress(&FlashProgress::info("Preparing", 3.0, &format!("FSKV partition: 0x{kv_addr:06x}, {kv_size} bytes")));

    let mut serial = connect_bootloader(port, flash_br, &cancel, &on_progress)?;

    if cancel.load(Ordering::Relaxed) {
        bail!("Flash cancelled by user");
    }

    let num_sectors = kv_size.div_ceil(SECTOR_SIZE);
    on_progress(&FlashProgress::info("Erasing", 30.0, &format!("Erasing {num_sectors} sectors at 0x{kv_addr:06x}…")));

    erase_range(&mut *serial, kv_addr, num_sectors, |done, total| {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let pct = 30.0 + 65.0 * (done as f32 / total as f32);
        on_progress(&FlashProgress::info("Erasing", pct, &format!("FSKV erase {done}/{total}")));
        true
    })?;

    reboot_and_close(serial);
    on_progress(&FlashProgress::done_ok("FSKV cleared! Device is rebooting."));
    Ok(())
}

// ─── Raw flash (任意地址) ────────────────────────────────────────────────────

/// BK7258 上的 raw flash 会话。
///
/// 复用同一批协议原语（`erase_range` / `write_sector_4k` / `check_crc`），
/// 只是把「分区」换成用户给定的地址区间。
pub struct Bk7258Raw {
    port: Box<dyn serialport::SerialPort>,
    cancel: Arc<AtomicBool>,
    on_progress: ProgressCallback,
}

/// 进入 BK7258 bootloader 并返回 raw 会话（已完成握手、切波特率、SR 去保护）。
///
/// `on_progress` 由会话持有，写入/擦除过程中的进度回调从这里发出。
/// `cancel` 由会话共享，Ctrl+C 触发的取消标志在写入长循环里能被读到。
pub fn open_raw(port: &str, flash_br: u32, cancel: Arc<AtomicBool>, on_progress: ProgressCallback) -> Result<Box<dyn crate::raw::RawFlashDevice>> {
    cancel.store(false, Ordering::Relaxed);
    let serial = connect_bootloader(port, flash_br, &cancel, &on_progress)?;
    Ok(Box::new(Bk7258Raw {
        port: serial,
        cancel,
        on_progress,
    }))
}

impl crate::raw::RawFlashDevice for Bk7258Raw {
    fn chip(&self) -> crate::raw::RawChip {
        crate::raw::RawChip::Bk7258
    }

    fn erase_granularity(&self) -> u64 {
        SECTOR_SIZE as u64
    }

    fn write_alignment(&self) -> u64 {
        crate::raw::RawChip::Bk7258.write_alignment()
    }

    fn progress(&self) -> &ProgressCallback {
        &self.on_progress
    }

    fn write(&mut self, addr: u32, data: &[u8]) -> Result<()> {
        let num_sectors = data.len().div_ceil(SECTOR_SIZE);
        for i in 0..num_sectors {
            if self.cancel.load(Ordering::Relaxed) {
                bail!("Flash cancelled by user");
            }
            let offset = i * SECTOR_SIZE;
            let end_off = (offset + SECTOR_SIZE).min(data.len());
            let addr_i = addr
                .checked_add(offset as u32)
                .ok_or_else(|| anyhow::anyhow!("Flash 地址溢出: start={addr:#x} offset={offset:#x}"))?;

            // 尾扇区不足 4K 时补 0xFF —— 与 flash_data 保持一致
            let mut sector = [0xFFu8; SECTOR_SIZE];
            sector[..end_off - offset].copy_from_slice(&data[offset..end_off]);

            let mut ok = false;
            for attempt in 0..3 {
                match write_sector_4k(&mut *self.port, addr_i, &sector)? {
                    true => {
                        ok = true;
                        break;
                    }
                    false => {
                        log::warn!("raw: retry write sector {} attempt {}", i, attempt + 1);
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
            if !ok {
                bail!("Write failed at 0x{addr_i:08x} after 3 retries");
            }

            let pct = 35.0 + 55.0 * ((i + 1) as f32 / num_sectors as f32);
            (self.on_progress)(&FlashProgress::info("RawWrite", pct, &format!("raw 写入扇区 {}/{} @ 0x{addr_i:08x}", i + 1, num_sectors)).with_region("raw"));
        }
        Ok(())
    }

    fn erase(&mut self, addr: u32, len: u64) -> Result<()> {
        let num_sectors = len.div_ceil(SECTOR_SIZE as u64) as usize;
        erase_range(&mut *self.port, addr, num_sectors, |done, total| {
            if self.cancel.load(Ordering::Relaxed) {
                return false;
            }
            let pct = 20.0 + 15.0 * (done as f32 / total as f32);
            (self.on_progress)(&FlashProgress::info("RawErase", pct, &format!("raw 擦除扇区 {done}/{total}")).with_region("raw"));
            true
        })
    }

    fn verify(&mut self, addr: u32, data: &[u8]) -> Result<crate::raw::VerifyResult> {
        if data.is_empty() {
            bail!("校验数据为空");
        }
        // SDK `FLASH_CMD_READ`(0x08) / `FLASH_CMD_SECTOR_READ`(0x09) 提供真读回，
        // 所以这里能直接在主机端比对，不需要依赖设备端 CRC。
        let actual = read_flash_range(&mut *self.port, addr, data.len() as u64, &self.cancel, FlashReadMode::SectorFirst, |_| {})?;
        let expected_digest = crate::md5_hex(data);
        if actual != data {
            let actual_digest = crate::md5_hex(&actual);
            // 找到第一个不一致的字节，便于定位
            let first_diff = actual.iter().zip(data.iter()).position(|(a, b)| a != b).unwrap_or(0);
            bail!(
                "回读比对失败：期望 md5={expected_digest}，实际 md5={actual_digest}，首个差异在 +0x{first_diff:x} \
                 (期望 {:02x}，实际 {:02x})",
                data[first_diff],
                actual[first_diff]
            );
        }
        Ok(crate::raw::VerifyResult::DigestMatched { digest: expected_digest })
    }

    fn read(&mut self, addr: u32, len: u64) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        read_flash_range(&mut *self.port, addr, len, &self.cancel, FlashReadMode::SectorFirst, |_| {})
    }

    fn reset(&mut self) {
        reboot_port(&mut *self.port);
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_backup_mode_matches_the_selected_port_and_usb_id() {
        use serialport::{SerialPortInfo, SerialPortType, UsbPortInfo};

        let usb = |port: &str, vid, pid| SerialPortInfo {
            port_name: port.into(),
            port_type: SerialPortType::UsbPort(UsbPortInfo {
                vid,
                pid,
                manufacturer: None,
                product: None,
                serial_number: None,
                interface: None,
            }),
        };
        let ports = [
            usb("COM17", 0x1a86, 0x7523),
            usb("COM8", 0x1a86, 0x55d3),
            usb("COM9", 0x0403, 0x7523),
            SerialPortInfo {
                port_name: "COM10".into(),
                port_type: SerialPortType::Unknown,
            },
        ];
        for name in ["COM17", "com17", r"\\.\COM17", "COM10", "COM99"] {
            assert_eq!(windows_dump_mode(name, &ports), FlashReadMode::SmallPackets, "{name}");
        }
        for name in ["COM8", r"\\.\com8", r"\\?\COM9"] {
            assert_eq!(windows_dump_mode(name, &ports), FlashReadMode::SectorFirst, "{name}");
        }
        assert_eq!(windows_dump_mode("COM8", &[]), FlashReadMode::SmallPackets);
    }

    #[test]
    fn small_read_rejects_wrong_command_or_length_before_reading_body() {
        let mut hdr = [0x04, 0x0e, 0xff, 0x01, 0xe0, 0xfc, 0xf4, 5, 1, 8, 0];
        assert_eq!(read_flash_rsp_hdr(&mut &hdr[..], 8, 255).unwrap(), 0);
        let mut with_late_link = LINK_CHECK_ACK.to_vec();
        with_late_link.extend_from_slice(&hdr);
        assert_eq!(read_flash_rsp_hdr(&mut &with_late_link[..], 8, 255).unwrap(), 0);
        assert!(read_flash_rsp_hdr(&mut &hdr[..], 9, 255).is_err());
        hdr[7..9].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(read_flash_rsp_hdr(&mut &hdr[..], 8, 255).is_err());
        hdr[7..9].copy_from_slice(&2u16.to_le_bytes());
        hdr[10] = 1;
        assert_eq!(read_flash_rsp_hdr(&mut &hdr[..], 8, 255).unwrap(), 1);
    }

    /// 通过伪终端走完整握手和备份。只接受 LinkCheck 和 0x08，逐包核对请求地址与输出。
    #[cfg(target_os = "linux")]
    #[test]
    fn compatible_dump_reads_eight_mib_without_switching_baud_or_sending_sector_reads() {
        use serialport::SerialPort;
        use std::io::Write;

        let (mut peer, slave) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_secs(5)).unwrap();
        let port_name = slave.name().unwrap();
        let addr = 0x1234u32;
        let image: Vec<_> = (0..8 * 1024 * 1024u32).map(|i| ((i ^ (i >> 11) ^ (i >> 17)) & 255) as u8).collect();
        std::thread::scope(|threads| {
            threads.spawn(|| {
                let mut offset = 0;
                while offset < image.len() {
                    let mut hdr = [0u8; 4];
                    peer.read_exact(&mut hdr).unwrap();
                    assert_eq!(hdr[..3], [1, 0xe0, 0xfc]);
                    if hdr[3] == 1 {
                        let mut cmd = [0u8; 1];
                        peer.read_exact(&mut cmd).unwrap();
                        assert_eq!(cmd, [0]);
                        peer.write_all(&[4, 0x0e, 5, 1, 0xe0, 0xfc, 1, 0]).unwrap();
                        continue;
                    }
                    assert_eq!(hdr[3], 0xff);
                    let mut cmd = [0u8; 9];
                    peer.read_exact(&mut cmd).unwrap();
                    assert_eq!(cmd[..4], [0xf4, 6, 0, 8]);
                    assert_eq!(cmd[4..8], (addr + offset as u32).to_le_bytes());
                    let size = usize::from(cmd[8]);
                    assert!((1..=255).contains(&size));
                    let [lo, hi] = (size as u16 + 6).to_le_bytes();
                    let mut reply = vec![4, 0x0e, 0xff, 1, 0xe0, 0xfc, 0xf4, lo, hi, 8, 0];
                    reply.extend_from_slice(&cmd[4..8]);
                    reply.extend_from_slice(&image[offset..offset + size]);
                    peer.write_all(&reply).unwrap();
                    offset += size;
                }
            });
            let progress: ProgressCallback = Box::new(|_| {});
            let data = dump_flash_with_mode(
                &port_name,
                DumpBaud::FromSoc(2_000_000),
                addr,
                image.len() as u64,
                &AtomicBool::new(false),
                &progress,
                FlashReadMode::SmallPackets,
            )
            .unwrap();
            assert!(data == image, "备份镜像与虚拟设备不一致");
        });
    }

    #[test]
    fn small_reads_cover_entire_sector_including_last_16_bytes() {
        let addr = 0xffff_f000;
        let expected: Vec<u8> = (0..SECTOR_SIZE).map(|i| (i % 251) as u8).collect();
        let mut next = 0;
        let data = read_small_chunks(addr, SECTOR_SIZE, |at, size| {
            let offset = (at - addr) as usize;
            assert_eq!(offset, next);
            next += usize::from(size);
            Ok(expected[offset..next].to_vec())
        })
        .unwrap();
        assert_eq!(data, expected);
    }

    /// 高速小包收到半个应答时必须丢弃旧数据，用原地址和长度重读，不能拼接两包。
    #[cfg(target_os = "linux")]
    #[test]
    fn compatible_dump_retries_partial_reply_at_explicit_baud() {
        use serialport::SerialPort;
        use std::io::Write;

        let (mut peer, slave) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_secs(5)).unwrap();
        let port = slave.name().unwrap();
        let addr = 0x1700u32;
        std::thread::scope(|threads| {
            threads.spawn(|| {
                let mut prefix = [0u8; 4];
                loop {
                    peer.read_exact(&mut prefix).unwrap();
                    assert_eq!(prefix[..3], [1, 0xe0, 0xfc]);
                    if prefix[3] != 1 {
                        break;
                    }
                    let mut cmd = [0u8; 1];
                    peer.read_exact(&mut cmd).unwrap();
                    assert_eq!(cmd, [0]);
                    peer.write_all(&LINK_CHECK_ACK).unwrap();
                }
                assert_eq!(prefix[3], 6);
                let mut speed = [0u8; 6];
                peer.read_exact(&mut speed).unwrap();
                assert_eq!(speed[0], 0x0f);
                assert_eq!(speed[1..5], 460800u32.to_le_bytes());
                let mut echo = vec![4, 0x0e, 9, 1, 0xe0, 0xfc];
                echo.extend_from_slice(&speed);
                peer.write_all(&echo).unwrap();
                let mut read_reply = vec![4, 0x0e, 0xff, 1, 0xe0, 0xfc, 0xf4, 10, 0, 8, 0];
                read_reply.extend_from_slice(&addr.to_le_bytes());
                for data in [&[0xff, 0xff][..], &[1, 2, 3, 4]] {
                    let mut tx = [0u8; 13];
                    peer.read_exact(&mut tx).unwrap();
                    assert_eq!(tx[..8], [1, 0xe0, 0xfc, 0xff, 0xf4, 6, 0, 8]);
                    assert_eq!(tx[8..12], addr.to_le_bytes());
                    assert_eq!(tx[12], 4);
                    peer.write_all(&read_reply).unwrap();
                    peer.write_all(data).unwrap();
                }
            });
            let progress: ProgressCallback = Box::new(|_| {});
            let data = dump_flash_with_mode(&port, DumpBaud::Explicit(460800), addr, 4, &AtomicBool::new(false), &progress, FlashReadMode::SmallPackets).unwrap();
            assert_eq!(data, [1, 2, 3, 4]);
        });
    }

    #[test]
    fn collect_script_files_includes_nested() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.lua"), b"--main").unwrap();
        std::fs::create_dir_all(dir.path().join("drv")).unwrap();
        std::fs::write(dir.path().join("drv").join("lcd_drv.lua"), b"--lcd").unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git").join("config"), b"skip").unwrap();

        let files = collect_script_files_recursive(&[dir.path()]).unwrap();
        let names: Vec<String> = files.iter().filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
        assert!(names.contains(&"main.lua".into()), "{names:?}");
        assert!(names.contains(&"lcd_drv.lua".into()), "{names:?}");
        assert!(!names.contains(&"config".into()), "{names:?}");
    }

    #[test]
    fn test_flash_sr_params_known_chips() {
        let (sz, cmds, mask) = flash_sr_params(0x144051);
        assert_eq!(sz, 1);
        assert_eq!(cmds, [0x05, 0xFF]);
        assert_eq!(mask, 0x007C);
    }

    #[test]
    fn test_flash_sr_params_heuristic() {
        // Unknown chip with capacity ≥ 0x14 → 2-byte SR
        let (sz, _, mask) = flash_sr_params(0x1500AA);
        assert_eq!(sz, 2);
        assert_eq!(mask, 0x407C);
    }

    #[test]
    fn test_flash_sr_params_remaining_known_chips() {
        // 0x1464C8 → 1 字节 SR，清 BP0-BP4（M1）
        assert_eq!(flash_sr_params(0x1464C8), (1, [0x05, 0xFF], 0x007C));
        // 0x15701C → 1 字节 SR，但仅清 BP0-BP1（0x003C）
        assert_eq!(flash_sr_params(0x15701C), (1, [0x05, 0xFF], 0x003C));
        // 0x1423C2 / 0x1523C2 → 2 字节 SR（读 SR1+SR2）
        assert_eq!(flash_sr_params(0x1423C2), (2, [0x05, 0x15], 0x3012));
        assert_eq!(flash_sr_params(0x1523C2), (2, [0x05, 0x15], 0x3012));
        // 0x1560C4 → 2 字节 SR，清 CMP + BP0-BP4（M2）
        assert_eq!(flash_sr_params(0x1560C4), (2, [0x05, 0x35], 0x407C));
    }

    #[test]
    fn test_flash_sr_params_default_capacity_heuristic() {
        // 未列入白名单：容量字节（mid>>16）< 0x14 → 1 字节 SR（M1 掩码）
        assert_eq!(flash_sr_params(0x100000), (1, [0x05, 0x35], 0x007C));
        assert_eq!(flash_sr_params(0x120000), (1, [0x05, 0x35], 0x007C));
        // 未列入白名单：容量字节 ≥ 0x14 → 2 字节 SR（M2 掩码）
        assert_eq!(flash_sr_params(0x1400FF), (2, [0x05, 0x35], 0x407C));
    }

    /// Non-destructive handshake test.
    /// Run with: `HW_PORT=COM24 cargo test -p luatos-flash bk_live_handshake -- --ignored --nocapture --exact`
    #[test]
    #[ignore = "requires Air8101 physically connected; set HW_PORT"]
    fn bk_live_handshake() {
        let port = std::env::var("HW_PORT").unwrap_or_else(|_| "COM6".into());
        println!("\n=== BK7231 live handshake test on {port} ===");

        let mut serial = serialport::new(&port, 115_200)
            .timeout(Duration::from_millis(200))
            .open()
            .unwrap_or_else(|e| panic!("open {port}: {e}"));

        println!("[1] get_bus …");
        let ok = get_bus(&mut *serial).expect("get_bus");
        assert!(ok, "Failed to enter bootloader");
        println!("    LinkCheck ACK ✓");

        println!("[2] set_baud_rate(2_000_000) …");
        let ok = set_baud_rate(&mut *serial, 2_000_000, 200).expect("set_baud_rate");
        assert!(ok, "Baud rate switch failed");
        println!("    Baud rate ✓");

        println!("[3] get_flash_mid …");
        let mid = get_flash_mid(&mut *serial).expect("get_flash_mid");
        println!("    MID = 0x{:06x} ✓", mid);
        assert_ne!(mid, 0);

        println!("[4] unprotect_flash …");
        unprotect_flash(&mut *serial, mid).expect("unprotect_flash");
        println!("    Unprotected ✓");

        println!("\n=== Handshake PASSED ===");
    }
}

#[cfg(test)]
mod resource_download_tests {
    use super::*;
    use std::io::Write;
    fn soc(v: &serde_json::Value) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let mut zip = zip::ZipWriter::new(&mut file);
        zip.start_file("info.json", zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(&serde_json::to_vec(v).unwrap()).unwrap();
        zip.finish().unwrap();
        file
    }
    #[test]
    fn invalid_inputs_fail_before_serial_connection() {
        let mut v = serde_json::json!({"chip":{"type":"bk72xx"},"rom":{"file":"rom.bin"},"script":{"file":"script.bin"},"download":{}});
        let folders = tempfile::tempdir().unwrap();
        let run = |v: &serde_json::Value| {
            let file = soc(v);
            flash_resources(
                file.path().to_str().unwrap(),
                &[folders.path().to_str().unwrap()],
                "NO_SUCH_SERIAL_PORT",
                Arc::new(AtomicBool::new(false)),
                Box::new(|_| {}),
            )
            .unwrap_err()
            .to_string()
        };
        assert!(run(&v).contains("rom.fs.res"));
        v["rom"]["fs"] = serde_json::json!({"res":{"offset":"0xcb0000","size":4,"type":"romfs","bkcrc":true}});
        std::fs::write(folders.path().join("large"), vec![0; 4096]).unwrap();
        assert!(run(&v).contains("exceeds partition"));
        v["rom"]["fs"] = serde_json::json!({"res":{"offset":"0xcb0000","size":4,"type":"luadb","bkcrc":false}});
        assert!(run(&v).contains("must be romfs"));
        v["chip"]["type"] = serde_json::json!("air6208");
        assert!(run(&v).contains("BK72xx only"));
    }

    // ─── 真机能力探针（需硬件，默认跳过，CI 不跑） ───────────────────────────

    /// 探测 BK7258 的 flash 读命令是否可用。
    ///
    /// 协议来源：SDK `cp/components/bk_download/dl_protocol.h`：
    /// ```c
    /// FLASH_CMD_WRITE        = 0x06,
    /// FLASH_CMD_SECTOR_WRITE = 0x07,
    /// FLASH_CMD_READ         = 0x08,   // addr(4) + size(u8)   → 回读 size 字节
    /// FLASH_CMD_SECTOR_READ  = 0x09,   // addr(4)              → 回读 0x1000 字节
    /// ```
    ///
    /// 若可用，则 `flash raw --verify` 可以从"只能记录设备端 CRC"升级为真正的
    /// 主机端读回比对，`flash dump` 也变得可行。
    ///
    /// 用法：`cargo test -p luatos-flash hw_probe_bk7258 -- --ignored --nocapture`
    /// 环境变量：`HW_PORT`（默认 COM12）、`HW_SOC`（默认 refs/soc_files 下的 Air8101 V2015）
    #[test]
    #[ignore = "需要真机 Air8101，改用 --ignored 显式运行"]
    fn hw_probe_bk7258_read() {
        let port = std::env::var("HW_PORT").unwrap_or_else(|_| "COM12".into());
        let soc = std::env::var("HW_SOC").unwrap_or_else(|_| "refs/soc_files/LuatOS-SoC_V2015_Air8101.soc".into());
        let info = luatos_soc::read_soc_info(&soc).expect("read soc info");
        let cancel = AtomicBool::new(false);
        let on_progress: ProgressCallback = Box::new(|p| println!("  [{}] {}", p.stage, p.message));
        let mut serial = connect_bootloader_link(&port, info.flash_baud_rate(), &cancel, &on_progress).expect("connect bootloader");

        let addr = info.script_addr();
        println!("\n>>> 目标地址 script_addr = 0x{addr:08X}");

        // ---- FLASH_CMD_READ (0x08)：addr(4) + size(u8) ----
        // LEN 含 CMD 字节本身：cmd_len = 1 + 4 + 1 = 6，handler 收到 param_len=5
        for size in [16u8, 255] {
            let [a0, a1, a2, a3] = addr.to_le_bytes();
            let tx = [0x01u8, 0xE0, 0xFC, 0xFF, 0xF4, 0x06, 0x00, 0x08, a0, a1, a2, a3, size];
            let _ = serial.clear(serialport::ClearBuffer::Input);
            serial.write_all(&tx).expect("tx");
            serial.flush().expect("flush");
            // 应答 = 11 字节头 + addr(4) + data(size)
            let mut buf = vec![0u8; 11 + 4 + size as usize];
            match read_exact_timeout(&mut *serial, &mut buf, Duration::from_secs(5)) {
                Ok(_) => {
                    let len = u16::from_le_bytes([buf[7], buf[8]]);
                    println!(
                        ">>> CMD 0x08 size={size}: len={} (expect {}) cmd=0x{:02X} status=0x{:02X} addr=0x{:08X}",
                        len,
                        size as u16 + 6,
                        buf[9],
                        buf[10],
                        u32::from_le_bytes([buf[11], buf[12], buf[13], buf[14]])
                    );
                    let data = &buf[15..15 + size as usize];
                    let preview: Vec<String> = data.iter().take(16).map(|b| format!("{b:02x}")).collect();
                    println!("    data[0..16]: {}", preview.join(" "));
                }
                Err(e) => println!(">>> CMD 0x08 size={size}: ERR {e}"),
            }
        }

        // ---- FLASH_CMD_SECTOR_READ (0x09)：addr(4) → 4096 字节 ----
        {
            let [a0, a1, a2, a3] = addr.to_le_bytes();
            // LEN = 1(cmd) + 4(addr) = 5，handler 收到 param_len=4
            let tx = [0x01u8, 0xE0, 0xFC, 0xFF, 0xF4, 0x05, 0x00, 0x09, a0, a1, a2, a3];
            let _ = serial.clear(serialport::ClearBuffer::Input);
            serial.write_all(&tx).expect("tx");
            serial.flush().expect("flush");
            let mut buf = vec![0u8; 11 + 4 + 4096];
            match read_exact_timeout(&mut *serial, &mut buf, Duration::from_secs(10)) {
                Ok(_) => {
                    let len = u16::from_le_bytes([buf[7], buf[8]]);
                    println!(
                        ">>> CMD 0x09: len={len} (expect 4102) cmd=0x{:02X} status=0x{:02X} addr=0x{:08X}",
                        buf[9],
                        buf[10],
                        u32::from_le_bytes([buf[11], buf[12], buf[13], buf[14]])
                    );
                    let data = &buf[15..4111];
                    let all_ff = data.iter().all(|&b| b == 0xFF);
                    let preview: Vec<String> = data.iter().take(16).map(|b| format!("{b:02x}")).collect();
                    println!("    4096 字节全为 0xFF? {all_ff}");
                    println!("    data[0..16]: {}", preview.join(" "));
                    println!("    md5(sector) = {}", crate::md5_hex(data));
                }
                Err(e) => println!(">>> CMD 0x09: ERR {e}"),
            }
        }

        // ---- 现有 CHECK_CRC (0x10) 对比 ----
        match check_crc(&mut *serial, addr, addr + 4095) {
            Ok(crc) => println!(">>> CMD 0x10 CHECK_CRC -> 0x{crc:08X}"),
            Err(e) => println!(">>> CMD 0x10 ERR {e}"),
        }

        let _ = serial.set_baud_rate(115_200);
    }
}
