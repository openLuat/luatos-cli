use std::borrow::Cow;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::atomic::AtomicBool;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serialport::{ClearBuffer, SerialPort, SerialPortType};

use super::{check_cancel, SECTOR_SIZE, WRITE_BLOCK_SIZE};

const SYNC: u8 = 0x08;
const FLASH_BEGIN: u8 = 0x02;
const FLASH_DATA: u8 = 0x03;
const WRITE_REG: u8 = 0x09;
const READ_REG: u8 = 0x0a;
const SPI_SET_PARAMS: u8 = 0x0b;
const SPI_ATTACH: u8 = 0x0d;
const CHANGE_BAUDRATE: u8 = 0x0f;
const SPI_FLASH_MD5: u8 = 0x13;
const GET_SECURITY_INFO: u8 = 0x14;

const SYNC_BAUD: u32 = 115_200;
// Windows uses the port timeout for writes too. An escaped 1 KiB block
// can take about 180 ms on the wire at the default sync baud.
const IO_TIMEOUT: Duration = Duration::from_millis(250);
const CMD_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_RESPONSE: usize = 256;
const SLIP_END: u8 = 0xc0;
const SLIP_ESCAPE: u8 = 0xdb;

const ROM_CONSOLE: u32 = 0x3fcd_f07c;
const EFUSE_BLOCK1_WORD3: u32 = 0x6000_8850;
const EFUSE_BLOCK1_WORD5: u32 = 0x6000_8858;
const USB_SERIAL_JTAG: u32 = 3;
const RTC_WDT_CONFIG0: u32 = 0x6000_8090;
const RTC_WDT_CONFIG1: u32 = 0x6000_8094;
const RTC_WDT_PROTECT: u32 = 0x6000_80a8;
const RTC_WDT_KEY: u32 = 0x50d8_3aa1;
const SWD_CONFIG: u32 = 0x6000_80ac;
const SWD_PROTECT: u32 = 0x6000_80b0;
const SWD_KEY: u32 = 0x8f1d_312a;
const SPI1_BASE: u32 = 0x6000_2000;
const SPI1_COMMAND: u32 = SPI1_BASE;
const SPI1_USER: u32 = SPI1_BASE + 0x18;
const SPI1_USER2: u32 = SPI1_BASE + 0x20;
const SPI1_MISO_BITS: u32 = SPI1_BASE + 0x28;
const SPI1_DATA: u32 = SPI1_BASE + 0x58;
const SPI1_EXECUTE_USER: u32 = 1 << 18;

pub(super) struct Rom<'a, T> {
    io: BufReader<T>,
    cancel: &'a AtomicBool,
    usb: bool,
}

impl<'a, T: Read + Write> Rom<'a, T> {
    fn new(io: T, cancel: &'a AtomicBool) -> Self {
        Self {
            io: BufReader::new(io),
            cancel,
            usb: false,
        }
    }

    fn command(&mut self, op: u8, data: &[u8], checksum: u32, timeout: Duration) -> Result<(u32, Vec<u8>)> {
        check_cancel(self.cancel)?;
        let request = command_frame(op, data, checksum);
        self.io.get_mut().write_all(&request).with_context(|| format!("发送 ESP32-C3 ROM 命令 0x{op:02x} 失败"))?;

        let deadline = Instant::now() + timeout;
        let mut slip = SlipReader::default();
        loop {
            check_cancel(self.cancel)?;
            ensure!(Instant::now() < deadline, "等待 ESP32-C3 ROM 命令 0x{op:02x} 应答超时");
            let received = match self.io.fill_buf() {
                Ok([]) => bail!("ESP32-C3 串口已关闭"),
                Ok(data) => data,
                Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => continue,
                Err(e) => return Err(e).context("读取 ESP32-C3 串口失败"),
            };
            let mut bytes_read = 0;
            let mut reply = None;
            for &byte in received {
                bytes_read += 1;
                if let Some(frame) = slip.push(byte) {
                    if let Some(parsed) = response(op, &frame) {
                        reply = Some(parsed);
                        break;
                    }
                }
            }
            self.io.consume(bytes_read);
            if let Some(result) = reply {
                return result;
            }
        }
    }

    fn words(&mut self, op: u8, words: &[u32]) -> Result<(u32, Vec<u8>)> {
        self.command(op, &pack_words(words), 0, CMD_TIMEOUT)
    }

    fn write_reg(&mut self, addr: u32, value: u32, mask: u32) -> Result<()> {
        self.words(WRITE_REG, &[addr, value, mask, 0])?;
        Ok(())
    }

    fn read_reg(&mut self, addr: u32) -> Result<u32> {
        Ok(self.words(READ_REG, &[addr])?.0)
    }

    fn chip_check(&mut self) -> Result<()> {
        let (_, security) = self.words(GET_SECURITY_INFO, &[]).context("读取 ESP32-C3 芯片 ID 失败")?;
        ensure!(security.len() >= 16, "设备 ROM 应答缺少 ESP32-C3 芯片 ID");
        let chip = word(&security[12..16]);
        ensure!(chip == 5, "设备 ROM 芯片 ID 为 {chip}，ESP32-C3 应为 5");
        let flags = word(&security[..4]);
        ensure!(
            flags & 0x05 == 0 && security[4].count_ones().is_multiple_of(2),
            "设备已启用安全启动、安全下载或 Flash 加密，无法写入明文 SOC"
        );
        Ok(())
    }

    pub(super) fn chip_revision(&mut self) -> Result<(u32, u32)> {
        let (word3, _) = self.words(READ_REG, &[EFUSE_BLOCK1_WORD3])?;
        let (word5, _) = self.words(READ_REG, &[EFUSE_BLOCK1_WORD5])?;
        let major = (word5 >> 24) & 3;
        let minor = ((word5 >> 23) & 1) << 3 | ((word3 >> 18) & 7);
        Ok((major, minor))
    }

    pub(super) fn setup_flash(&mut self, flash_size: u32) -> Result<()> {
        self.words(SPI_ATTACH, &[0, 0]).context("ESP32-C3 初始化 SPI Flash 失败")?;
        let flash_id = self.read_flash_id().context("读取 ESP32-C3 SPI Flash JEDEC ID 失败")?;
        if let Some(actual_size) = jedec_capacity(flash_id) {
            ensure!(actual_size >= flash_size, "设备 Flash 容量 {} 字节，小于固件需要的 {} 字节", actual_size, flash_size);
        } else {
            log::warn!("无法通过 JEDEC ID 0x{flash_id:06x} 识别 ESP32-C3 Flash 容量，使用 bootloader 声明的容量");
        }
        self.words(SPI_SET_PARAMS, &[0, flash_size, 65536, SECTOR_SIZE, 256, 0xffff])
            .context("ESP32-C3 设置 SPI Flash 参数失败")?;
        Ok(())
    }

    fn read_flash_id(&mut self) -> Result<u32> {
        // SPI1 发 8 位 JEDEC RDID (0x9f)，接收厂商、类型、容量三个字节。
        let user = self.read_reg(SPI1_USER)?;
        let user2 = self.read_reg(SPI1_USER2)?;
        let miso_bits = self.read_reg(SPI1_MISO_BITS)?;
        self.write_reg(SPI1_MISO_BITS, 24 - 1, u32::MAX)?;
        self.write_reg(SPI1_USER, (1 << 31) | (1 << 28), u32::MAX)?;
        self.write_reg(SPI1_USER2, (7 << 28) | 0x9f, u32::MAX)?;
        self.write_reg(SPI1_DATA, 0, u32::MAX)?;
        self.write_reg(SPI1_COMMAND, SPI1_EXECUTE_USER, u32::MAX)?;
        for _ in 0..10 {
            if self.read_reg(SPI1_COMMAND)? & SPI1_EXECUTE_USER == 0 {
                let id = self.read_reg(SPI1_DATA)? & 0xff_ffff;
                self.write_reg(SPI1_USER, user, u32::MAX)?;
                self.write_reg(SPI1_USER2, user2, u32::MAX)?;
                self.write_reg(SPI1_MISO_BITS, miso_bits, u32::MAX)?;
                ensure!(id != 0 && id != 0xff_ffff, "设备未返回有效的 SPI Flash JEDEC ID");
                return Ok(id);
            }
        }
        bail!("ESP32-C3 SPI Flash JEDEC 读取超时")
    }

    pub(super) fn write_flash(&mut self, offset: u32, data: &[u8], mut written: impl FnMut(usize)) -> Result<()> {
        let blocks = data.len().div_ceil(WRITE_BLOCK_SIZE);
        let write_len = (blocks * WRITE_BLOCK_SIZE) as u32;
        let begin = pack_words(&[write_len, blocks as u32, WRITE_BLOCK_SIZE as u32, offset, 0]);
        self.command(FLASH_BEGIN, &begin, 0, size_timeout(write_len, 30))
            .with_context(|| format!("擦除 0x{offset:x} 处 Flash 区域失败"))?;
        let mut payload = vec![0xff; 16 + WRITE_BLOCK_SIZE];
        payload[..4].copy_from_slice(&(WRITE_BLOCK_SIZE as u32).to_le_bytes());
        payload[8..16].fill(0);
        for (seq, chunk) in data.chunks(WRITE_BLOCK_SIZE).enumerate() {
            payload[4..8].copy_from_slice(&(seq as u32).to_le_bytes());
            payload[16..16 + chunk.len()].copy_from_slice(chunk);
            payload[16 + chunk.len()..].fill(0xff);
            let checksum = payload[16..].iter().fold(0xef, |checksum, byte| checksum ^ byte);
            self.command(FLASH_DATA, &payload, checksum.into(), CMD_TIMEOUT)
                .with_context(|| format!("写入 0x{offset:x} 处 Flash 第 {seq} 块失败"))?;
            written(chunk.len());
        }
        Ok(())
    }

    pub(super) fn verify_flash(&mut self, offset: u32, data: &[u8]) -> Result<()> {
        // ROM 写入补 0xFF。按 esptool 的 4 字节镜像对齐校验末尾。
        let data = if data.len().is_multiple_of(4) {
            Cow::Borrowed(data)
        } else {
            let mut padded = Vec::with_capacity(data.len().next_multiple_of(4));
            padded.extend_from_slice(data);
            padded.resize(data.len().next_multiple_of(4), 0xff);
            Cow::Owned(padded)
        };
        let len = data.len() as u32;
        let (_, digest) = self.command(SPI_FLASH_MD5, &pack_words(&[offset, len, 0, 0]), 0, size_timeout(len, 8))?;
        ensure!(
            digest.eq_ignore_ascii_case(crate::md5_hex(&data).as_bytes()),
            "ESP32-C3 Flash MD5 校验失败，偏移 0x{offset:x}，长度 {len} 字节"
        );
        Ok(())
    }

    fn disable_usb_watchdogs(&mut self) -> Result<()> {
        self.write_reg(RTC_WDT_PROTECT, RTC_WDT_KEY, u32::MAX)?;
        self.write_reg(RTC_WDT_CONFIG0, 0, u32::MAX)?;
        self.write_reg(RTC_WDT_PROTECT, 0, u32::MAX)?;
        self.write_reg(SWD_PROTECT, SWD_KEY, u32::MAX)?;
        self.write_reg(SWD_CONFIG, 1 << 31, 1 << 31)?;
        self.write_reg(SWD_PROTECT, 0, u32::MAX)
    }
}

impl<'a> Rom<'a, Box<dyn SerialPort>> {
    pub(super) fn connect(name: &str, baud: u32, cancel: &'a AtomicBool) -> Result<Self> {
        check_cancel(cancel)?;
        ensure!(baud > 0, "ESP32-C3 下载波特率必须大于 0");
        let port = serialport::new(name, SYNC_BAUD)
            .timeout(IO_TIMEOUT)
            .dtr_on_open(false)
            .open()
            .with_context(|| format!("无法打开 ESP32-C3 串口 {name}"))?;
        let mut rom = Self::new(port, cancel);
        let usb_hint = is_usb_port(name);
        if let Err(error) = rom.sync() {
            check_cancel(cancel)?;
            log::debug!("ESP32-C3 串口 {name} 首次同步：{error:#}");
            if let Err(error) = enter_bootloader(rom.io.get_mut().as_mut(), usb_hint) {
                log::debug!("ESP32-C3 串口 {name} 自动进入下载模式：{error:#}");
            }
            let mut synchronized = Err(error);
            for _ in 0..5 {
                check_cancel(cancel)?;
                synchronized = rom.sync();
                if synchronized.is_ok() {
                    break;
                }
            }
            synchronized.context("无法连接 ESP32-C3 ROM，请按住 BOOT 后按一下 EN，再松开 BOOT 并重试")?;
        }
        rom.chip_check()?;
        rom.usb = rom.read_reg(ROM_CONSOLE).context("读取 ESP32-C3 ROM 下载接口失败")? & 0xff == USB_SERIAL_JTAG;
        if rom.usb {
            rom.disable_usb_watchdogs().context("配置 ESP32-C3 USB 下载看门狗失败")?;
        } else if baud != SYNC_BAUD {
            rom.words(CHANGE_BAUDRATE, &[baud, 0]).with_context(|| format!("ESP32-C3 无法切换到 {baud} 波特率"))?;
            rom.io.get_mut().set_baud_rate(baud)?;
            sleep(Duration::from_millis(50));
            rom.clear_input()?;
        }
        Ok(rom)
    }

    fn clear_input(&mut self) -> Result<()> {
        let buffered = self.io.buffer().len();
        self.io.consume(buffered);
        self.io.get_mut().clear(ClearBuffer::Input).context("清理 ESP32-C3 串口接收缓冲区失败")
    }

    fn sync(&mut self) -> Result<()> {
        self.clear_input()?;
        let mut data = [0x55; 36];
        data[..4].copy_from_slice(&[0x07, 0x07, 0x12, 0x20]);
        self.command(SYNC, &data, 0, Duration::from_millis(300))?;
        Ok(())
    }

    pub(super) fn reset(&mut self) -> Result<()> {
        if self.usb {
            // USB 的 RTS 复位不会重新采样 BOOT。RTC 看门狗能进行完整系统复位。
            self.write_reg(RTC_WDT_PROTECT, RTC_WDT_KEY, u32::MAX)?;
            self.write_reg(RTC_WDT_CONFIG1, 2000, u32::MAX)?;
            self.write_reg(RTC_WDT_CONFIG0, (1 << 31) | (5 << 28) | (1 << 8) | 2, u32::MAX)?;
            self.write_reg(RTC_WDT_PROTECT, 0, u32::MAX)?;
            sleep(Duration::from_millis(500));
        } else {
            let port = self.io.get_mut();
            port.write_data_terminal_ready(false)?;
            port.write_request_to_send(true)?;
            sleep(Duration::from_millis(100));
            port.write_request_to_send(false)?;
        }
        Ok(())
    }
}

fn is_usb_port(name: &str) -> bool {
    serialport::available_ports()
        .unwrap_or_default()
        .into_iter()
        .any(|port| port.port_name.eq_ignore_ascii_case(name) && matches!(port.port_type, SerialPortType::UsbPort(info) if info.vid == 0x303a && info.pid == 0x1001))
}

fn enter_bootloader(port: &mut dyn SerialPort, usb: bool) -> Result<()> {
    let wait = || sleep(Duration::from_millis(100));
    if usb {
        port.write_request_to_send(false)?;
        port.write_data_terminal_ready(false)?;
        wait();
        port.write_data_terminal_ready(true)?;
        port.write_request_to_send(false)?;
        wait();
        port.write_request_to_send(true)?;
        port.write_data_terminal_ready(false)?;
        port.write_request_to_send(true)?;
        wait();
        port.write_data_terminal_ready(false)?;
        port.write_request_to_send(false)?;
    } else {
        port.write_data_terminal_ready(false)?;
        port.write_request_to_send(true)?;
        wait();
        port.write_data_terminal_ready(true)?;
        port.write_request_to_send(false)?;
        wait();
        port.write_data_terminal_ready(false)?;
    }
    Ok(())
}

fn size_timeout(size: u32, seconds_per_mb: u32) -> Duration {
    CMD_TIMEOUT.max(Duration::from_secs_f64(f64::from(size) * f64::from(seconds_per_mb) / 1_000_000.0))
}

fn jedec_capacity(id: u32) -> Option<u32> {
    let code = (id >> 16) as u8;
    // 容量字节通常为 log2(字节数)。部分厂商使用 0x32..0x3a，或 0x20..0x22。
    let exponent = match code {
        0x12..=0x1c => code,
        0x32..=0x3a => code - 0x20,
        0x20..=0x22 => code - 6,
        _ => return None,
    };
    Some(1 << exponent)
}

fn pack_words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().unwrap())
}

fn command_frame(op: u8, data: &[u8], checksum: u32) -> Vec<u8> {
    let headers = [0, op];
    let len = (data.len() as u16).to_le_bytes();
    let checksum = checksum.to_le_bytes();
    let mut frame = Vec::with_capacity(10 + data.len());
    frame.push(SLIP_END);
    for &byte in headers.iter().chain(&len).chain(&checksum).chain(data) {
        match byte {
            SLIP_END => frame.extend_from_slice(&[SLIP_ESCAPE, 0xdc]),
            SLIP_ESCAPE => frame.extend_from_slice(&[SLIP_ESCAPE, 0xdd]),
            _ => frame.push(byte),
        }
    }
    frame.push(SLIP_END);
    frame
}

fn response(op: u8, frame: &[u8]) -> Option<Result<(u32, Vec<u8>)>> {
    if frame.len() < 8 || frame[..2] != [1, op] {
        return None;
    }
    let payload = &frame[8..];
    let declared = u16::from_le_bytes([frame[2], frame[3]]) as usize;
    if declared != payload.len() || payload.len() < 4 {
        return Some(Err(anyhow::anyhow!("ESP32-C3 ROM 命令 0x{op:02x} 应答长度无效")));
    }
    let (body, status) = payload.split_at(payload.len() - 4);
    if status[0] != 0 {
        return Some(Err(anyhow::anyhow!(
            "ESP32-C3 ROM 命令 0x{op:02x} 失败，状态 0x{:02x}，错误 0x{:02x}",
            status[0],
            status[1]
        )));
    }
    Some(Ok((word(&frame[4..8]), body.to_vec())))
}

#[derive(Default)]
struct SlipReader {
    frame: Vec<u8>,
    in_frame: bool,
    escaped: bool,
}

impl SlipReader {
    fn push(&mut self, byte: u8) -> Option<Vec<u8>> {
        if byte == SLIP_END {
            let packet = if self.in_frame && !self.escaped && !self.frame.is_empty() {
                Some(std::mem::take(&mut self.frame))
            } else {
                None
            };
            self.frame.clear();
            self.in_frame = true;
            self.escaped = false;
            return packet;
        }
        if !self.in_frame {
            return None;
        }
        if self.escaped {
            match byte {
                0xdc => self.frame.push(SLIP_END),
                0xdd => self.frame.push(SLIP_ESCAPE),
                _ => self.in_frame = false,
            }
            self.escaped = false;
        } else if byte == SLIP_ESCAPE {
            self.escaped = true;
        } else {
            self.frame.push(byte);
        }
        if self.frame.len() > MAX_RESPONSE {
            self.in_frame = false;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Link {
        receive: io::Cursor<Vec<u8>>,
        sent: Vec<u8>,
    }

    impl Read for Link {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.receive.read(bytes)
        }
    }

    impl Write for Link {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.sent.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn rom_response(op: u8, data: &[u8], status: [u8; 4]) -> Vec<u8> {
        let mut response = command_frame(op, &[data, &status].concat(), 0);
        response[1] = 1;
        response
    }

    fn frames(raw: &[u8]) -> Vec<Vec<u8>> {
        // 请求的数据块大于 ROM 应答上限，仅在测试中独立解析请求。
        raw.split(|&byte| byte == SLIP_END)
            .filter(|part| !part.is_empty())
            .map(|part| {
                let mut part = part.iter().copied();
                let mut frame = Vec::new();
                while let Some(byte) = part.next() {
                    frame.push(match byte {
                        SLIP_ESCAPE => match part.next().unwrap() {
                            0xdc => SLIP_END,
                            0xdd => SLIP_ESCAPE,
                            unexpected => panic!("无效的 SLIP 转义 0x{unexpected:02x}"),
                        },
                        _ => byte,
                    });
                }
                frame
            })
            .collect()
    }

    #[test]
    fn native_flash_packet_padding_and_md5() {
        let data = vec![0xdb; WRITE_BLOCK_SIZE + 3];
        let mut padded = data.clone();
        padded.push(0xff);
        let mut incoming = b"ROM boot log\r\n".to_vec();
        incoming.extend(rom_response(SYNC, &[], [0; 4]));
        incoming.extend(rom_response(FLASH_BEGIN, &[], [0; 4]));
        incoming.extend(rom_response(FLASH_DATA, &[], [0; 4]));
        incoming.extend(rom_response(FLASH_DATA, &[], [0; 4]));
        incoming.extend(rom_response(SPI_FLASH_MD5, crate::md5_hex(&padded).as_bytes(), [0; 4]));
        let cancel = AtomicBool::new(false);
        let mut rom = Rom::new(
            Link {
                receive: io::Cursor::new(incoming),
                sent: Vec::new(),
            },
            &cancel,
        );
        let mut written = 0;
        rom.write_flash(0x200000, &data, |len| written += len).unwrap();
        rom.verify_flash(0x200000, &data).unwrap();
        assert_eq!(written, data.len());

        let commands = frames(&rom.io.get_ref().sent);
        assert_eq!(
            commands.iter().map(|frame| frame[1]).collect::<Vec<_>>(),
            [FLASH_BEGIN, FLASH_DATA, FLASH_DATA, SPI_FLASH_MD5]
        );
        assert_eq!(&commands[0][8..], pack_words(&[2048, 2, 1024, 0x200000, 0]));
        assert_eq!(&commands[2][8..24], pack_words(&[1024, 1, 0, 0]));
        assert_eq!(&commands[2][24..27], &[0xdb; 3]);
        assert!(commands[2][27..].iter().all(|&b| b == 0xff));
        assert_eq!(word(&commands[2][4..8]), 0xef ^ 0xdb ^ 0xff);
        assert_eq!(&commands[3][8..], pack_words(&[0x200000, padded.len() as u32, 0, 0]));
    }

    #[test]
    fn jedec_capacity_codes_cover_common_c3_flash() {
        assert_eq!(jedec_capacity(0x15_40_c8), Some(2 * 1024 * 1024));
        assert_eq!(jedec_capacity(0x16_40_ef), Some(4 * 1024 * 1024));
        assert_eq!(jedec_capacity(0x36_40_62), Some(4 * 1024 * 1024));
        assert_eq!(jedec_capacity(0x20_40_ef), Some(64 * 1024 * 1024));
        assert_eq!(jedec_capacity(0xff_40_ef), None);
    }

    #[test]
    fn bad_chip_or_secure_mode_rejected_before_write() {
        let cancel = AtomicBool::new(false);
        for (chip, secure_flags, flash_crypt_count) in [(9, 0, 0), (5, 1, 0), (5, 4, 0), (5, 0, 1)] {
            let mut security = pack_words(&[secure_flags, flash_crypt_count, 0, chip, 0]);
            let input = rom_response(GET_SECURITY_INFO, &security, [0; 4]);
            let mut rom = Rom::new(
                Link {
                    receive: io::Cursor::new(input),
                    sent: Vec::new(),
                },
                &cancel,
            );
            assert!(rom.chip_check().is_err());
            assert_eq!(frames(&rom.io.get_ref().sent).len(), 1);

            security[0] = 0;
            security[4] = 0;
            security[12] = 5;
            let input = rom_response(GET_SECURITY_INFO, &security, [0; 4]);
            let mut rom = Rom::new(
                Link {
                    receive: io::Cursor::new(input),
                    sent: Vec::new(),
                },
                &cancel,
            );
            assert!(rom.chip_check().is_ok());
        }
    }

    #[test]
    fn rom_error_and_wrong_digest_are_rejected() {
        let cancel = AtomicBool::new(false);
        let input = rom_response(SPI_FLASH_MD5, &[], [1, 9, 0, 0]);
        let mut rom = Rom::new(
            Link {
                receive: io::Cursor::new(input),
                sent: Vec::new(),
            },
            &cancel,
        );
        assert!(rom.verify_flash(0x8000, b"test").unwrap_err().to_string().contains("0x09"));

        let input = rom_response(SPI_FLASH_MD5, b"ffffffffffffffffffffffffffffffff", [0; 4]);
        let mut rom = Rom::new(
            Link {
                receive: io::Cursor::new(input),
                sent: Vec::new(),
            },
            &cancel,
        );
        assert!(rom.verify_flash(0x8000, b"test").unwrap_err().to_string().contains("MD5"));
    }
}
