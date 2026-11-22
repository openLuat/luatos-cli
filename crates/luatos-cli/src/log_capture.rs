use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use luatos_log::ip_capture::{Direction, IpCaptureRecord, IP_CAPTURE_CMD};
use luatos_log::pcapng::{CaptureSummary, PcapngEvent, PcapngWriter};
use luatos_log::{LogEntry, SocFrame};

use crate::event::{self, MessageLevel};
use crate::OutputFormat;

pub struct LogCapture {
    writer: Option<PcapngWriter>,
    invalid_records: u64,
    interfaces: BTreeMap<u8, (u64, u64)>,
    packets: u64,
    format: OutputFormat,
    command: &'static str,
    reported_error: bool,
    finished: bool,
    cached_summary: Option<LogCaptureSummary>,
}

#[derive(Debug, Clone)]
pub struct LogCaptureSummary {
    pub files: Vec<PathBuf>,
    pub packets: u64,
    pub missing_packets: u64,
    pub invalid_records: u64,
    pub interfaces: BTreeMap<u8, (u64, u64)>,
    pub failed: bool,
    pub error: Option<String>,
}

impl LogCapture {
    pub fn new(no_pcap: bool, directory: Option<&Path>, port: &str, format: OutputFormat, command: &'static str) -> anyhow::Result<Self> {
        let directory = directory.unwrap_or_else(|| Path::new("./pcap"));
        Ok(Self {
            writer: if no_pcap { None } else { Some(PcapngWriter::new(directory, port)) },
            invalid_records: 0,
            interfaces: BTreeMap::new(),
            packets: 0,
            format,
            command,
            reported_error: false,
            finished: false,
            cached_summary: None,
        })
    }

    pub fn handle_frame(&mut self, frame: SocFrame) -> Option<LogEntry> {
        match frame {
            SocFrame::Log(entry, header) => {
                if let Some(writer) = self.writer.as_mut() {
                    writer.observe_log(&entry.message, header.ms);
                }
                Some(entry)
            }
            SocFrame::Cmd(command) => {
                if command.cmd != IP_CAPTURE_CMD {
                    return None;
                }
                if command.len as usize != command.payload.len() {
                    self.invalid_records = self.invalid_records.saturating_add(1);
                    return None;
                }
                let Some(record) = IpCaptureRecord::parse(&command.payload) else {
                    self.invalid_records = self.invalid_records.saturating_add(1);
                    return None;
                };
                if self.reported_error || self.finished {
                    return None;
                }
                if let Some(writer) = self.writer.as_mut() {
                    let now_us = chrono::Utc::now().timestamp_micros().max(0) as u64;
                    match writer.append(&record, now_us) {
                        Ok(events) => {
                            self.record_packet(&record);
                            self.emit_file_events(events);
                        }
                        Err(error) => self.report_error(error),
                    }
                } else {
                    self.record_packet(&record);
                }
                None
            }
        }
    }

    pub fn flush(&mut self) {
        if self.reported_error || self.finished {
            return;
        }
        if let Some(writer) = self.writer.as_mut() {
            if let Err(error) = writer.flush() {
                self.report_error(error);
            }
        }
    }

    pub fn finish(&mut self) -> LogCaptureSummary {
        if let Some(summary) = self.cached_summary.clone() {
            return summary;
        }
        self.finished = true;
        let close_result = self.writer.as_mut().map(|writer| writer.close());
        let capture = if let Some(result) = close_result {
            match result {
                Ok(summary) => summary,
                Err(error) => {
                    self.report_error(error);
                    CaptureSummary {
                        files: self.writer.as_ref().map(|writer| writer.files().to_vec()).unwrap_or_default(),
                        packets: self.packets,
                        missing_packets: 0,
                        failed: true,
                        error: Some("PCAPNG 关闭失败".to_string()),
                    }
                }
            }
        } else {
            CaptureSummary {
                files: Vec::new(),
                packets: self.packets,
                missing_packets: 0,
                failed: false,
                error: None,
            }
        };
        let summary = LogCaptureSummary {
            files: capture.files,
            packets: self.packets,
            missing_packets: capture.missing_packets,
            invalid_records: self.invalid_records,
            interfaces: self.interfaces.clone(),
            failed: capture.failed,
            error: capture.error,
        };
        self.emit_summary(&summary);
        self.cached_summary = Some(summary.clone());
        summary
    }

    fn record_packet(&mut self, record: &IpCaptureRecord<'_>) {
        self.packets = self.packets.saturating_add(1);
        let counts = self.interfaces.entry(record.adapter).or_default();
        match record.direction {
            Direction::Rx => counts.0 = counts.0.saturating_add(1),
            Direction::Tx => counts.1 = counts.1.saturating_add(1),
        }
    }

    fn emit_file_events(&self, events: Vec<PcapngEvent>) {
        for event in events {
            let (message, path) = match event {
                PcapngEvent::Opened(path) => ("IP 抓包文件", path),
                PcapngEvent::Rotated(path) => ("IP 抓包轮转", path),
            };
            if let Err(error) = event::emit_message(&self.format, self.command, MessageLevel::Info, format!("{message} → {}", path.display())) {
                log::warn!("输出抓包文件路径失败: {error}");
            }
        }
    }

    fn report_error(&mut self, error: anyhow::Error) {
        if self.reported_error {
            return;
        }
        self.reported_error = true;
        if let Err(output_error) = event::emit_message(&self.format, self.command, MessageLevel::Error, format!("{error:#}")) {
            log::warn!("输出抓包错误失败: {output_error}");
        }
    }

    fn emit_summary(&self, summary: &LogCaptureSummary) {
        if summary.files.is_empty() && summary.packets == 0 && summary.invalid_records == 0 && !summary.failed {
            return;
        }
        match self.format {
            OutputFormat::Text => {
                eprintln!(
                    "IP 抓包汇总: {} 包, 推定丢失 {}, 非法记录 {}{}",
                    summary.packets,
                    summary.missing_packets,
                    summary.invalid_records,
                    if summary.failed { ", 写入失败" } else { "" }
                );
                for (adapter, (rx, tx)) in &summary.interfaces {
                    eprintln!("  netdrv-{adapter}: RX {rx}, TX {tx}");
                }
                for path in &summary.files {
                    eprintln!("  {}", path.display());
                }
                if let Some(error) = &summary.error {
                    eprintln!("  错误: {error}");
                }
            }
            OutputFormat::Json | OutputFormat::Jsonl => {
                let value = serde_json::json!({
                    "type": "ip_capture_summary",
                    "command": self.command,
                    "packets": summary.packets,
                    "missing_packets": summary.missing_packets,
                    "invalid_records": summary.invalid_records,
                    "interfaces": summary.interfaces,
                    "files": summary.files,
                    "failed": summary.failed,
                    "error": summary.error,
                });
                match self.format {
                    OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_string())),
                    OutputFormat::Jsonl => {
                        if let Err(error) = event::emit_jsonl_event(&self.format, value) {
                            log::warn!("输出抓包汇总失败: {error}");
                        }
                    }
                    OutputFormat::Text => unreachable!(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use luatos_log::SocCmdFrame;

    fn valid_record() -> Vec<u8> {
        let mut data = vec![0u8; 40];
        data[0] = 1;
        data[1] = 2;
        data[4..8].copy_from_slice(&1u32.to_le_bytes());
        data[8..16].copy_from_slice(&1000u64.to_le_bytes());
        data[16..18].copy_from_slice(&20u16.to_le_bytes());
        data[18..20].copy_from_slice(&20u16.to_le_bytes());
        data[20] = 0x45;
        data
    }

    fn command_frame(cmd: u32, payload: &[u8]) -> SocFrame {
        SocFrame::Cmd(SocCmdFrame {
            ms: 0,
            address: 0,
            len: payload.len() as u32,
            cmd,
            sn: 0,
            msg_type: 0,
            cpu: 255,
            payload: payload.to_vec(),
        })
    }

    #[test]
    fn disabled_capture_still_consumes_cmd21_without_files() {
        let tmp = tempfile::tempdir().unwrap();
        let mut session = LogCapture::new(true, Some(tmp.path()), "COM7", OutputFormat::Text, "log.test").unwrap();
        assert!(session.handle_frame(command_frame(21, &valid_record())).is_none());
        assert!(session.finish().files.is_empty());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn mismatched_outer_length_is_invalid_and_does_not_create_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut session = LogCapture::new(false, Some(tmp.path()), "COM7", OutputFormat::Text, "log.test").unwrap();
        let mut frame = command_frame(21, &valid_record());
        if let SocFrame::Cmd(ref mut command) = frame {
            command.len += 1;
        }
        assert!(session.handle_frame(frame).is_none());
        assert_eq!(session.invalid_records, 1);
        assert!(session.finish().files.is_empty());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn first_valid_record_creates_one_pcapng() {
        let tmp = tempfile::tempdir().unwrap();
        let mut session = LogCapture::new(false, Some(tmp.path()), "COM7", OutputFormat::Text, "log.test").unwrap();
        assert!(session.handle_frame(command_frame(21, &valid_record())).is_none());
        let summary = session.finish();
        assert_eq!(summary.files.len(), 1);
        assert_eq!(summary.packets, 1);
        assert_eq!(summary.interfaces.get(&2), Some(&(1, 0)));
        let data = std::fs::read(&summary.files[0]).unwrap();
        assert_eq!(u32::from_le_bytes(data[0..4].try_into().unwrap()), 0x0A0D0D0A);
        assert!(!summary.failed);
    }

    #[test]
    fn invalid_record_does_not_create_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut session = LogCapture::new(false, Some(tmp.path()), "COM7", OutputFormat::Text, "log.test").unwrap();
        assert!(session.handle_frame(command_frame(21, &[0; 20])).is_none());
        assert_eq!(session.invalid_records, 1);
        assert!(session.finish().files.is_empty());
    }
}
