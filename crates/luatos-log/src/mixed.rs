use crate::{SocFrame, SocLogDecoder};

const MAX_CANDIDATE_BYTES: usize = 2 * 8192 + 2;
const MAX_TEXT_CHUNK: usize = 16 * 1024;

#[derive(Debug)]
pub enum MixedLogEvent {
    Text(Vec<u8>),
    Soc(SocFrame),
}

pub struct MixedLogDecoder {
    text: Vec<u8>,
    candidate: Option<Vec<u8>>,
    recovery: bool,
    discard_non_text: bool,
}

impl MixedLogDecoder {
    pub fn new() -> Self {
        Self {
            text: Vec::new(),
            candidate: None,
            recovery: false,
            discard_non_text: false,
        }
    }

    pub fn feed(&mut self, data: &[u8]) -> Vec<MixedLogEvent> {
        let mut events = Vec::new();
        for &byte in data {
            if self.discard_non_text {
                if byte == 0xA5 {
                    self.discard_non_text = false;
                    self.candidate = Some(vec![0xA5]);
                    self.recovery = false;
                    continue;
                }
                if is_text_byte(byte) {
                    self.discard_non_text = false;
                } else {
                    continue;
                }
            }

            if self.candidate.is_some() {
                let mut closed = false;
                let mut overlong = false;
                if let Some(candidate) = self.candidate.as_mut() {
                    candidate.push(byte);
                    if self.recovery && !is_text_byte(byte) {
                        self.recovery = false;
                    }
                    closed = byte == 0xA5;
                    overlong = candidate.len() > MAX_CANDIDATE_BYTES;
                }

                if closed {
                    let candidate = self.candidate.take().unwrap_or_default();
                    if candidate.len() == 2 {
                        self.candidate = Some(vec![0xA5]);
                        self.recovery = true;
                        continue;
                    }
                    if let Some(frame) = SocLogDecoder::decode_one(&candidate) {
                        events.push(MixedLogEvent::Soc(frame));
                    } else {
                        // 合法的文本里可以出现 0xA5（例如日志打印 "left\xa5right"），这种候选原样
                        // 返回；但高速率下丢字节造成的坏帧全是二进制，不能再当文本输出成乱码。
                        let body = &candidate[..candidate.len() - 1];
                        if body.iter().all(|byte| is_text_byte(*byte)) {
                            events.push(MixedLogEvent::Text(body.to_vec()));
                        } else {
                            self.discard_non_text = true;
                        }
                    }
                    self.candidate = Some(vec![0xA5]);
                    self.recovery = true;
                    continue;
                }
                if overlong {
                    self.candidate = None;
                    self.recovery = false;
                    self.discard_non_text = true;
                }
                continue;
            }

            if byte == 0xA5 {
                Self::flush_text(&mut self.text, &mut events);
                self.candidate = Some(vec![0xA5]);
                self.recovery = false;
                continue;
            }
            self.text.push(byte);
            if byte == b'\n' || self.text.len() >= MAX_TEXT_CHUNK {
                Self::flush_text(&mut self.text, &mut events);
            }
        }

        if self.recovery {
            let recovered = self
                .candidate
                .as_ref()
                .filter(|candidate| candidate.len() > 1 && candidate[1..].iter().all(|byte| is_text_byte(*byte)))
                .map(|candidate| candidate[1..].to_vec());
            if let Some(text) = recovered {
                events.push(MixedLogEvent::Text(text));
                self.candidate = None;
                self.recovery = false;
            }
        }
        events
    }

    pub fn finish(&mut self) -> Vec<MixedLogEvent> {
        let mut events = Vec::new();
        Self::flush_text(&mut self.text, &mut events);
        if self.recovery {
            if let Some(candidate) = self
                .candidate
                .as_ref()
                .filter(|candidate| candidate.len() > 1 && candidate[1..].iter().all(|byte| is_text_byte(*byte)))
            {
                events.push(MixedLogEvent::Text(candidate[1..].to_vec()));
            }
        }
        self.candidate = None;
        self.recovery = false;
        events
    }

    fn flush_text(text: &mut Vec<u8>, events: &mut Vec<MixedLogEvent>) {
        if !text.is_empty() {
            events.push(MixedLogEvent::Text(std::mem::take(text)));
        }
    }
}

impl Default for MixedLogDecoder {
    fn default() -> Self {
        Self::new()
    }
}

fn is_text_byte(byte: u8) -> bool {
    matches!(byte, b'\n' | b'\r' | b'\t') || (0x20..=0x7E).contains(&byte) || byte >= 0x80
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_soc_command_frame(cmd: u32, payload: &[u8]) -> Vec<u8> {
        let mut body = vec![0u8; 24];
        body[12..16].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        body[16..20].copy_from_slice(&cmd.to_le_bytes());
        body.extend_from_slice(payload);
        let crc = crate::crc16_soc_log(&body);
        let mut wire = vec![0xA5];
        for byte in body.into_iter().chain(crc.to_le_bytes()) {
            match byte {
                0xA5 => wire.extend_from_slice(&[0xA6, 0x01]),
                0xA6 => wire.extend_from_slice(&[0xA6, 0x02]),
                other => wire.push(other),
            }
        }
        wire.push(0xA5);
        wire
    }

    fn text(events: &[MixedLogEvent]) -> Vec<u8> {
        events
            .iter()
            .filter_map(|event| match event {
                MixedLogEvent::Text(text) => Some(text.as_slice()),
                MixedLogEvent::Soc(_) => None,
            })
            .flatten()
            .copied()
            .collect()
    }

    #[test]
    fn separates_text_and_a5_without_leaking_frame_bytes() {
        let wire = build_soc_command_frame(21, &[1, 2, 3, 4]);
        let mut input = b"before\r\n".to_vec();
        input.extend_from_slice(&wire);
        input.extend_from_slice(b"after\r\n");
        let mut decoder = MixedLogDecoder::new();
        let events = decoder.feed(&input);
        assert_eq!(text(&events), b"before\r\nafter\r\n");
        assert!(events.iter().any(|event| matches!(event, MixedLogEvent::Soc(SocFrame::Cmd(c)) if c.cmd == 21)));
    }

    #[test]
    fn invalid_candidate_returns_original_text_once() {
        let mut decoder = MixedLogDecoder::new();
        let events = decoder.feed(b"left\xa5not-a-frame\xa5right\n");
        assert_eq!(text(&events), b"left\xa5not-a-frameright\n");
    }

    #[test]
    fn supports_arbitrary_split_points_and_shared_delimiter() {
        let first = build_soc_command_frame(21, &[1]);
        let second = build_soc_command_frame(20, &[2]);
        let mut input = first.clone();
        input.extend_from_slice(&second[1..]);
        input.extend_from_slice(b"tail\n");
        let mut decoder = MixedLogDecoder::new();
        let mut events = Vec::new();
        for byte in input {
            events.extend(decoder.feed(&[byte]));
        }
        let commands = events
            .iter()
            .filter_map(|event| match event {
                MixedLogEvent::Soc(SocFrame::Cmd(command)) => Some(command.cmd),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(commands, [21, 20]);
        assert_eq!(text(&events), b"tail\n");
    }

    #[test]
    fn consecutive_frames_with_double_delimiter_do_not_emit_a5_text() {
        let frame = build_soc_command_frame(21, &[1]);
        let mut input = frame.clone();
        input.extend_from_slice(&frame);
        let mut decoder = MixedLogDecoder::new();
        let events = decoder.feed(&input);
        assert_eq!(events.iter().filter(|event| matches!(event, MixedLogEvent::Soc(_))).count(), 2);
        assert!(text(&events).is_empty());
    }

    /// 高速率丢字节造成的坏帧是二进制，不能当成文本打印成乱码；随后正常的文本仍要输出。
    #[test]
    fn binary_corrupt_candidate_is_dropped() {
        let mut decoder = MixedLogDecoder::new();
        let events = decoder.feed(b"\xa5\x00\x01\x02\x03\xa5after\n");
        assert_eq!(text(&events), b"after\n");
    }

    #[test]
    fn overlong_candidate_is_dropped_without_polluting_text() {
        let mut decoder = MixedLogDecoder::new();
        let mut input = vec![0xA5];
        input.extend_from_slice(&[1; 2 * 8192 + 2]);
        input.extend_from_slice(b"visible\n");
        let events = decoder.feed(&input);
        assert_eq!(text(&events), b"visible\n");
    }

    #[test]
    fn finish_flushes_only_plain_text() {
        let mut decoder = MixedLogDecoder::new();
        assert!(decoder.feed(b"partial").is_empty());
        assert_eq!(text(&decoder.finish()), b"partial");

        let mut decoder = MixedLogDecoder::new();
        decoder.feed(&[0xA5, 0, 1, 2]);
        assert!(text(&decoder.finish()).is_empty());
    }
}
