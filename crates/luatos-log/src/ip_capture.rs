pub const IP_CAPTURE_CMD: u32 = 21;
pub const IP_CAPTURE_HEADER_LEN: usize = 20;
pub const IP_CAPTURE_SNAPLEN: usize = 1500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Rx,
    Tx,
}

#[derive(Debug, Clone)]
pub struct IpCaptureRecord<'a> {
    pub adapter: u8,
    pub direction: Direction,
    pub sequence: u32,
    pub device_tick_ms: u64,
    pub original_len: u16,
    pub packet: &'a [u8],
}

impl<'a> IpCaptureRecord<'a> {
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        if data.len() <= IP_CAPTURE_HEADER_LEN || data[0] != 1 || data[2] > 1 || data[3] != 0 {
            return None;
        }
        let original_len = u16::from_le_bytes(data[16..18].try_into().ok()?);
        let captured_len = u16::from_le_bytes(data[18..20].try_into().ok()?) as usize;
        let packet = &data[IP_CAPTURE_HEADER_LEN..];
        if captured_len == 0 || captured_len > IP_CAPTURE_SNAPLEN || captured_len > original_len as usize || captured_len != packet.len() {
            return None;
        }
        let minimum = match packet[0] >> 4 {
            4 => 20,
            6 => 40,
            _ => return None,
        };
        if original_len < minimum {
            return None;
        }
        Some(Self {
            adapter: data[1],
            direction: if data[2] == 0 { Direction::Rx } else { Direction::Tx },
            sequence: u32::from_le_bytes(data[4..8].try_into().ok()?),
            device_tick_ms: u64::from_le_bytes(data[8..16].try_into().ok()?),
            original_len,
            packet,
        })
    }
}

#[derive(Default)]
pub struct CaptureClock {
    tick_origin: Option<u64>,
    wall_origin_us: u64,
    high_tick: u64,
    last_timestamp_us: u64,
    last_sequence: Option<u32>,
    missing_packets: u64,
}

impl CaptureClock {
    pub fn observe_log(&mut self, message: &str, tick_ms: u64) {
        let boot = message.contains("soc poweron:") || message.starts_with("I/main LuatOS@");
        let restarted_baseinfo = message.starts_with("BASEINFO:") && tick_ms < 1000 && self.high_tick > 2000;
        if boot || restarted_baseinfo {
            self.reset();
        }
    }

    pub fn timestamp(&mut self, record: &IpCaptureRecord<'_>, now_us: u64) -> u64 {
        let sequence_restarted = self.last_sequence.is_some_and(|previous| record.sequence < previous && record.sequence < 1024);
        if record.device_tick_ms.saturating_add(1000) < self.high_tick && sequence_restarted {
            self.reset();
        }
        if self.tick_origin.is_none() {
            self.tick_origin = Some(record.device_tick_ms);
            self.wall_origin_us = now_us.max(self.last_timestamp_us);
        }
        let tick_origin = self.tick_origin.unwrap_or(record.device_tick_ms);
        let mut timestamp = self.wall_origin_us.saturating_add(record.device_tick_ms.saturating_sub(tick_origin).saturating_mul(1000));
        if timestamp > now_us.saturating_add(5_000_000) {
            self.tick_origin = Some(record.device_tick_ms);
            self.wall_origin_us = now_us.max(self.last_timestamp_us);
            timestamp = self.wall_origin_us;
        }
        timestamp = timestamp.max(self.last_timestamp_us);
        self.last_timestamp_us = timestamp;
        self.high_tick = self.high_tick.max(record.device_tick_ms);
        if let Some(previous) = self.last_sequence {
            let delta = record.sequence.wrapping_sub(previous);
            if 1 < delta && delta < 0x8000_0000 {
                self.missing_packets = self.missing_packets.saturating_add((delta - 1) as u64);
            }
            if delta < 0x8000_0000 {
                self.last_sequence = Some(record.sequence);
            }
        } else {
            self.last_sequence = Some(record.sequence);
        }
        timestamp
    }

    pub fn missing_packets(&self) -> u64 {
        self.missing_packets
    }

    fn reset(&mut self) {
        self.tick_origin = None;
        self.high_tick = 0;
        self.last_sequence = None;
    }
}

#[cfg(test)]
pub(crate) fn record(ip_version: u8, adapter: u8, direction: u8, sequence: u32, tick_ms: u64, original_len: u16, captured_len: usize) -> Vec<u8> {
    let mut data = vec![0u8; 20 + captured_len];
    data[0] = 1;
    data[1] = adapter;
    data[2] = direction;
    data[4..8].copy_from_slice(&sequence.to_le_bytes());
    data[8..16].copy_from_slice(&tick_ms.to_le_bytes());
    data[16..18].copy_from_slice(&original_len.to_le_bytes());
    data[18..20].copy_from_slice(&(captured_len as u16).to_le_bytes());
    if captured_len > 0 {
        data[20] = match ip_version {
            4 => 0x45,
            6 => 0x60,
            other => other << 4,
        };
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(data: &[u8]) -> IpCaptureRecord<'_> {
        IpCaptureRecord::parse(data).unwrap()
    }

    #[test]
    fn parses_truncated_ipv4_and_ipv6_without_full_headers() {
        let v4 = record(4, 1, 0, 7, 1000, 68, 1);
        let parsed_v4 = parsed(&v4);
        assert_eq!(parsed_v4.adapter, 1);
        assert_eq!(parsed_v4.direction, Direction::Rx);
        assert_eq!(parsed_v4.sequence, 7);
        assert_eq!(parsed_v4.device_tick_ms, 1000);
        assert_eq!(parsed_v4.original_len, 68);
        assert_eq!(parsed_v4.packet, &[0x45]);

        let v6 = record(6, 2, 1, 8, 1010, 40, 8);
        let parsed_v6 = parsed(&v6);
        assert_eq!(parsed_v6.direction, Direction::Tx);
        assert_eq!(parsed_v6.packet.len(), 8);
        assert_eq!(parsed_v6.packet[0], 0x60);
    }

    #[test]
    fn rejects_invalid_version_direction_flags_and_lengths() {
        assert!(IpCaptureRecord::parse(&[]).is_none());
        assert!(IpCaptureRecord::parse(&record(4, 1, 2, 1, 0, 20, 20)).is_none());
        assert!(IpCaptureRecord::parse(&record(4, 1, 0, 1, 0, 19, 19)).is_none());
        assert!(IpCaptureRecord::parse(&record(5, 1, 0, 1, 0, 20, 20)).is_none());
        assert!(IpCaptureRecord::parse(&record(4, 1, 0, 1, 0, 20, 0)).is_none());
        assert!(IpCaptureRecord::parse(&record(4, 1, 0, 1, 0, 20, 21)).is_none());
        assert!(IpCaptureRecord::parse(&record(4, 1, 0, 1, 0, 1600, 1501)).is_none());

        let mut bad_record_version = record(4, 1, 0, 1, 0, 20, 20);
        bad_record_version[0] = 2;
        assert!(IpCaptureRecord::parse(&bad_record_version).is_none());

        let mut bad_flags = record(4, 1, 0, 1, 0, 20, 20);
        bad_flags[3] = 1;
        assert!(IpCaptureRecord::parse(&bad_flags).is_none());

        let mut bad_captured_len = record(4, 1, 0, 1, 0, 20, 20);
        bad_captured_len.pop();
        assert!(IpCaptureRecord::parse(&bad_captured_len).is_none());
    }

    #[test]
    fn clock_is_monotonic_and_counts_only_forward_gaps() {
        let mut clock = CaptureClock::default();
        assert_eq!(clock.timestamp(&parsed(&record(4, 1, 0, 10, 5_000, 20, 20)), 1_000_000), 1_000_000);
        assert_eq!(clock.timestamp(&parsed(&record(4, 1, 0, 11, 5_010, 20, 20)), 1_000_100), 1_010_000);
        assert_eq!(clock.timestamp(&parsed(&record(4, 1, 0, 12, 5_009, 20, 20)), 1_000_200), 1_010_000);
        assert_eq!(clock.missing_packets(), 0);
        clock.timestamp(&parsed(&record(4, 1, 0, 15, 5_020, 20, 20)), 1_000_300);
        assert_eq!(clock.missing_packets(), 2);
    }

    #[test]
    fn sequence_wrap_is_not_a_gap() {
        let mut clock = CaptureClock::default();
        clock.timestamp(&parsed(&record(4, 1, 0, u32::MAX, 9_000, 20, 20)), 1_000_000);
        clock.timestamp(&parsed(&record(4, 1, 0, 0, 9_010, 20, 20)), 1_001_000);
        clock.timestamp(&parsed(&record(4, 1, 0, 1, 9_020, 20, 20)), 1_002_000);
        assert_eq!(clock.missing_packets(), 0);
    }

    #[test]
    fn boot_log_resets_clock_and_sequence_baseline() {
        let mut clock = CaptureClock::default();
        clock.timestamp(&parsed(&record(4, 1, 0, 100, 9_000, 20, 20)), 1_000_000);
        clock.observe_log("I/main LuatOS@Air1601", 5);
        assert_eq!(clock.timestamp(&parsed(&record(4, 1, 0, 1, 10, 20, 20)), 2_000_000), 2_000_000);
        assert_eq!(clock.missing_packets(), 0);
    }

    #[test]
    fn tick_and_sequence_rollback_detects_reboot_without_log() {
        let mut clock = CaptureClock::default();
        clock.timestamp(&parsed(&record(4, 1, 0, 100, 9_000, 20, 20)), 1_000_000);
        assert_eq!(clock.timestamp(&parsed(&record(4, 1, 0, 1, 10, 20, 20)), 2_000_000), 2_000_000);
        assert_eq!(clock.missing_packets(), 0);
    }

    #[test]
    fn discontinuous_device_clock_remaps_to_host_time() {
        let mut clock = CaptureClock::default();
        clock.timestamp(&parsed(&record(4, 1, 0, 1, 5_000, 20, 20)), 1_000_000);
        assert_eq!(clock.timestamp(&parsed(&record(4, 1, 0, 2, 600_000, 20, 20)), 1_000_100), 1_000_100);
    }
}
