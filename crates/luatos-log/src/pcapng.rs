use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::anyhow;

use crate::ip_capture::{CaptureClock, Direction, IpCaptureRecord, IP_CAPTURE_SNAPLEN};

const DEFAULT_MAX_FILE_BYTES: usize = 200 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PcapngEvent {
    Opened(PathBuf),
    Rotated(PathBuf),
}

#[derive(Debug, Clone)]
pub struct CaptureSummary {
    pub files: Vec<PathBuf>,
    pub packets: u64,
    pub missing_packets: u64,
    pub failed: bool,
    pub error: Option<String>,
}

pub struct PcapngWriter {
    directory: PathBuf,
    port_safe: String,
    started: String,
    next_index: u32,
    file: Option<BufWriter<File>>,
    current_size: usize,
    confirmed_size: usize,
    files: Vec<PathBuf>,
    interfaces: HashMap<u8, u32>,
    max_bytes: usize,
    clock: CaptureClock,
    packets: u64,
    failed: bool,
    error: Option<String>,
    closed: bool,
}

impl PcapngWriter {
    pub fn new(directory: &Path, port: &str) -> Self {
        Self::with_limit(directory, port, DEFAULT_MAX_FILE_BYTES)
    }

    pub fn with_limit(directory: &Path, port: &str, max_bytes: usize) -> Self {
        let port_safe = port.replace(|c: char| !c.is_alphanumeric() && c != '-' && c != '_', "_");
        Self {
            directory: directory.to_path_buf(),
            port_safe,
            started: chrono::Local::now().format("%Y%m%d_%H%M%S_%6f").to_string(),
            next_index: 0,
            file: None,
            current_size: 0,
            confirmed_size: 0,
            files: Vec::new(),
            interfaces: HashMap::new(),
            max_bytes,
            clock: CaptureClock::default(),
            packets: 0,
            failed: false,
            error: None,
            closed: false,
        }
    }

    pub fn observe_log(&mut self, message: &str, tick_ms: u64) {
        self.clock.observe_log(message, tick_ms);
    }

    pub fn append(&mut self, record: &IpCaptureRecord<'_>, now_us: u64) -> anyhow::Result<Vec<PcapngEvent>> {
        self.ensure_active()?;
        let timestamp = self.clock.timestamp(record, now_us);
        let minimum = encoded_shb_len() + encoded_idb_len(record.adapter) + encoded_epb_len(record.packet.len());
        if minimum > self.max_bytes {
            return Err(self.fail_with_message(format!("PCAPNG 单包块大小 {minimum} 超过文件限制 {}", self.max_bytes)));
        }

        let mut events = Vec::new();
        if self.file.is_none() {
            let rotated = !self.files.is_empty();
            self.open_new_file(rotated)?;
            events.push(self.open_event(rotated));
        }

        let needs_interface = !self.interfaces.contains_key(&record.adapter);
        let additional = (if needs_interface { encoded_idb_len(record.adapter) } else { 0 }) + encoded_epb_len(record.packet.len());
        if self.current_size + additional > self.max_bytes {
            self.flush()?;
            self.file.take();
            self.interfaces.clear();
            self.open_new_file(true)?;
            events.push(self.open_event(true));
        }

        let interface_id = if let Some(id) = self.interfaces.get(&record.adapter).copied() {
            id
        } else {
            let id = self.interfaces.len() as u32;
            self.write_bytes(&encode_idb(record.adapter))?;
            self.interfaces.insert(record.adapter, id);
            id
        };
        self.write_bytes(&encode_epb(record, interface_id, timestamp))?;
        self.packets = self.packets.saturating_add(1);
        Ok(events)
    }

    pub fn flush(&mut self) -> anyhow::Result<()> {
        self.ensure_active()?;
        let result = match self.file.as_mut() {
            Some(file) => file.flush(),
            None => return Ok(()),
        };
        result.map_err(|error| self.fail_io(error, "刷盘"))?;
        self.confirmed_size = self.current_size;
        Ok(())
    }

    pub fn close(&mut self) -> anyhow::Result<CaptureSummary> {
        if !self.closed {
            if !self.failed {
                let _ = self.flush();
            }
            self.file.take();
            self.closed = true;
        }
        Ok(self.summary())
    }

    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    fn ensure_active(&self) -> anyhow::Result<()> {
        if self.failed {
            return Err(anyhow!(self.error.clone().unwrap_or_else(|| "PCAPNG 写入已失败".to_string())));
        }
        if self.closed {
            return Err(anyhow!("PCAPNG 写入器已关闭"));
        }
        Ok(())
    }

    fn open_event(&self, rotated: bool) -> PcapngEvent {
        let path = self.files.last().cloned().unwrap_or_default();
        if rotated {
            PcapngEvent::Rotated(path)
        } else {
            PcapngEvent::Opened(path)
        }
    }

    fn open_new_file(&mut self, _rotated: bool) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.directory).map_err(|error| self.fail_io(error, "创建目录"))?;
        loop {
            self.next_index = self.next_index.saturating_add(1);
            let filename = format!("{}_{}_ip_{:03}.pcapng", self.started, self.port_safe, self.next_index);
            let path = self.directory.join(filename);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    self.file = Some(BufWriter::with_capacity(64 * 1024, file));
                    self.current_size = 0;
                    self.confirmed_size = 0;
                    self.files.push(path);
                    self.interfaces.clear();
                    self.write_bytes(&encode_shb())?;
                    self.flush()?;
                    return Ok(());
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(self.fail_io(error, "创建文件")),
            }
        }
    }

    fn write_bytes(&mut self, data: &[u8]) -> anyhow::Result<()> {
        let result = match self.file.as_mut() {
            Some(file) => file.write_all(data),
            None => return Err(self.fail_with_message("PCAPNG 文件未打开".to_string())),
        };
        result.map_err(|error| self.fail_io(error, "写入"))?;
        self.current_size = self.current_size.saturating_add(data.len());
        Ok(())
    }

    fn fail_io(&mut self, error: std::io::Error, stage: &str) -> anyhow::Error {
        let path = self
            .files
            .last()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| self.directory.display().to_string());
        self.fail_with_message(format!("PCAPNG {stage}失败: {path}: {error}"))
    }

    fn fail_with_message(&mut self, message: String) -> anyhow::Error {
        self.failed = true;
        self.error = Some(message.clone());
        if let Some(mut file) = self.file.take() {
            let _ = file.flush();
            let _ = file.get_ref().set_len(self.confirmed_size as u64);
        }
        anyhow!(message).context("PCAPNG 写入已禁用")
    }

    fn summary(&self) -> CaptureSummary {
        CaptureSummary {
            files: self.files.clone(),
            packets: self.packets,
            missing_packets: self.clock.missing_packets(),
            failed: self.failed,
            error: self.error.clone(),
        }
    }
}

fn encoded_shb_len() -> usize {
    28
}

fn encoded_idb_len(adapter: u8) -> usize {
    encode_idb(adapter).len()
}

fn encoded_epb_len(captured_len: usize) -> usize {
    44 + align4(captured_len)
}

fn align4(len: usize) -> usize {
    (len + 3) & !3
}

fn block(kind: u32, body: Vec<u8>) -> Vec<u8> {
    let total_len = (body.len() + 12) as u32;
    let mut data = Vec::with_capacity(body.len() + 12);
    data.extend_from_slice(&kind.to_le_bytes());
    data.extend_from_slice(&total_len.to_le_bytes());
    data.extend_from_slice(&body);
    data.extend_from_slice(&total_len.to_le_bytes());
    data
}

fn option(code: u16, value: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(4 + align4(value.len()));
    data.extend_from_slice(&code.to_le_bytes());
    data.extend_from_slice(&(value.len() as u16).to_le_bytes());
    data.extend_from_slice(value);
    data.resize(4 + align4(value.len()), 0);
    data
}

fn end_of_options() -> Vec<u8> {
    option(0, &[])
}

fn encode_shb() -> Vec<u8> {
    let mut body = Vec::with_capacity(16);
    body.extend_from_slice(&0x1A2B3C4Du32.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&(-1i64).to_le_bytes());
    block(0x0A0D0D0A, body)
}

fn encode_idb(adapter: u8) -> Vec<u8> {
    let name = format!("netdrv-{adapter}");
    let mut body = Vec::new();
    body.extend_from_slice(&101u16.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&(IP_CAPTURE_SNAPLEN as u32).to_le_bytes());
    body.extend_from_slice(&option(2, name.as_bytes()));
    body.extend_from_slice(&option(9, &[6]));
    body.extend_from_slice(&end_of_options());
    block(1, body)
}

fn encode_epb(record: &IpCaptureRecord<'_>, interface_id: u32, timestamp_us: u64) -> Vec<u8> {
    let mut body = Vec::with_capacity(encoded_epb_len(record.packet.len()) - 12);
    body.extend_from_slice(&interface_id.to_le_bytes());
    body.extend_from_slice(&((timestamp_us >> 32) as u32).to_le_bytes());
    body.extend_from_slice(&(timestamp_us as u32).to_le_bytes());
    body.extend_from_slice(&(record.packet.len() as u32).to_le_bytes());
    body.extend_from_slice(&(record.original_len as u32).to_le_bytes());
    body.extend_from_slice(record.packet);
    body.resize(20 + align4(record.packet.len()), 0);
    let flags = match record.direction {
        Direction::Rx => 1u32,
        Direction::Tx => 2u32,
    };
    body.extend_from_slice(&option(2, &flags.to_le_bytes()));
    body.extend_from_slice(&end_of_options());
    block(6, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ip_capture::record;

    #[derive(Debug)]
    struct Block<'a> {
        kind: u32,
        body: &'a [u8],
    }

    impl<'a> Block<'a> {
        fn link_type(&self) -> u16 {
            u16::from_le_bytes(self.body[0..2].try_into().unwrap())
        }

        fn interface_id(&self) -> u32 {
            u32::from_le_bytes(self.body[0..4].try_into().unwrap())
        }

        fn timestamp_us(&self) -> u64 {
            let high = u32::from_le_bytes(self.body[4..8].try_into().unwrap()) as u64;
            let low = u32::from_le_bytes(self.body[8..12].try_into().unwrap()) as u64;
            (high << 32) | low
        }

        fn captured_len(&self) -> u32 {
            u32::from_le_bytes(self.body[12..16].try_into().unwrap())
        }

        fn original_len(&self) -> u32 {
            u32::from_le_bytes(self.body[16..20].try_into().unwrap())
        }

        fn direction(&self) -> u32 {
            let captured = self.captured_len() as usize;
            let mut offset = 20 + (captured + 3) / 4 * 4;
            while offset + 4 <= self.body.len() {
                let code = u16::from_le_bytes(self.body[offset..offset + 2].try_into().unwrap());
                let len = u16::from_le_bytes(self.body[offset + 2..offset + 4].try_into().unwrap()) as usize;
                offset += 4;
                if code == 0 {
                    break;
                }
                assert!(offset + len <= self.body.len());
                if code == 2 {
                    assert_eq!(len, 4);
                    return u32::from_le_bytes(self.body[offset..offset + 4].try_into().unwrap());
                }
                offset += (len + 3) / 4 * 4;
            }
            panic!("missing epb_flags")
        }
    }

    fn read_blocks(data: &[u8]) -> Vec<Block<'_>> {
        let mut blocks = Vec::new();
        let mut offset = 0;
        while offset < data.len() {
            assert!(offset + 12 <= data.len(), "partial block header");
            let kind = u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap());
            let len = u32::from_le_bytes(data[offset + 4..offset + 8].try_into().unwrap()) as usize;
            assert!(len >= 12 && len % 4 == 0 && offset + len <= data.len());
            let trailing = u32::from_le_bytes(data[offset + len - 4..offset + len].try_into().unwrap());
            assert_eq!(len as u32, trailing);
            blocks.push(Block {
                kind,
                body: &data[offset + 8..offset + len - 4],
            });
            offset += len;
        }
        blocks
    }

    fn count_epbs(path: &Path) -> usize {
        read_blocks(&std::fs::read(path).unwrap()).iter().filter(|block| block.kind == 6).count()
    }

    #[test]
    fn first_packet_creates_raw_ip_interfaces_with_direction() {
        let tmp = tempfile::tempdir().unwrap();
        let mut writer = PcapngWriter::with_limit(tmp.path(), "COM7", 4096);
        writer
            .append(&crate::ip_capture::IpCaptureRecord::parse(&record(4, 2, 0, 1, 1000, 68, 20)).unwrap(), 1_000_000)
            .unwrap();
        writer
            .append(&crate::ip_capture::IpCaptureRecord::parse(&record(4, 2, 1, 2, 1010, 68, 20)).unwrap(), 1_001_000)
            .unwrap();
        writer.close().unwrap();

        let data = std::fs::read(&writer.files()[0]).unwrap();
        let blocks = read_blocks(&data);
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0].kind, 0x0A0D0D0A);
        assert_eq!(blocks[1].kind, 1);
        assert_eq!(blocks[1].link_type(), 101);
        assert!(blocks[1].body.windows(8).any(|window| window == b"netdrv-2"));
        assert_eq!(blocks[2].interface_id(), 0);
        assert_eq!(blocks[2].direction(), 1);
        assert_eq!(blocks[2].captured_len(), 20);
        assert_eq!(blocks[2].original_len(), 68);
        assert_eq!(blocks[2].timestamp_us(), 1_000_000);
        assert_eq!(blocks[3].direction(), 2);
        assert_eq!(blocks[3].timestamp_us(), 1_010_000);
    }

    #[test]
    fn multiple_adapters_have_distinct_interface_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let mut writer = PcapngWriter::with_limit(tmp.path(), "COM7", 4096);
        writer
            .append(&crate::ip_capture::IpCaptureRecord::parse(&record(4, 2, 0, 1, 1000, 68, 20)).unwrap(), 1_000_000)
            .unwrap();
        writer
            .append(&crate::ip_capture::IpCaptureRecord::parse(&record(4, 4, 1, 2, 1010, 68, 20)).unwrap(), 1_001_000)
            .unwrap();
        writer.close().unwrap();
        let data = std::fs::read(&writer.files()[0]).unwrap();
        let blocks = read_blocks(&data);
        assert_eq!(blocks.iter().filter(|block| block.kind == 1).count(), 2);
        let packets = blocks.iter().filter(|block| block.kind == 6).collect::<Vec<_>>();
        assert_eq!(packets[0].interface_id(), 0);
        assert_eq!(packets[1].interface_id(), 1);
    }

    #[test]
    fn no_packet_means_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        let writer = PcapngWriter::new(tmp.path(), "COM7");
        assert!(writer.files().is_empty());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn rotates_before_a_complete_record_exceeds_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let packet_len = 20;
        let limit = encoded_shb_len() + encoded_idb_len(2) + 2 * encoded_epb_len(packet_len);
        let mut writer = PcapngWriter::with_limit(tmp.path(), "COM7", limit);
        for (sequence, tick) in [(1, 1000), (2, 1010), (3, 1020)] {
            writer
                .append(
                    &crate::ip_capture::IpCaptureRecord::parse(&record(4, 2, 1, sequence, tick, 68, packet_len)).unwrap(),
                    1_000_000 + tick,
                )
                .unwrap();
        }
        writer.close().unwrap();
        assert_eq!(writer.files().len(), 2);
        assert!(writer.files().iter().all(|path| std::fs::metadata(path).unwrap().len() as usize <= limit));
        assert_eq!(count_epbs(&writer.files()[0]), 2);
        assert_eq!(count_epbs(&writer.files()[1]), 1);
    }

    #[test]
    fn write_failure_truncates_to_last_successful_flush() {
        let tmp = tempfile::tempdir().unwrap();
        let mut writer = PcapngWriter::with_limit(tmp.path(), "COM7", 4096);
        writer
            .append(&crate::ip_capture::IpCaptureRecord::parse(&record(4, 2, 0, 1, 1000, 68, 20)).unwrap(), 1_000_000)
            .unwrap();
        let path = writer.files()[0].clone();
        writer.fail_with_message("injected write failure".to_string());
        let data = std::fs::read(path).unwrap();
        assert_eq!(data.len(), encoded_shb_len());
        assert_eq!(read_blocks(&data).len(), 1);
    }

    #[test]
    fn output_failure_is_sticky_and_does_not_create_retry_files() {
        let tmp = tempfile::tempdir().unwrap();
        let blocked = tmp.path().join("blocked");
        std::fs::write(&blocked, b"not a directory").unwrap();
        let mut writer = PcapngWriter::new(&blocked, "COM7");
        let data = record(4, 2, 0, 1, 1000, 68, 20);
        let packet = crate::ip_capture::IpCaptureRecord::parse(&data).unwrap();
        assert!(writer.append(&packet, 1_000_000).is_err());
        assert!(writer.append(&packet, 1_001_000).is_err());
        assert!(writer.files().is_empty());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }
}
