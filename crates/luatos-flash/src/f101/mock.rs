//! 测试用的内存 FEL 设备（把 nusb 换成纯内存的状态机）。

use std::collections::VecDeque;

use anyhow::Result;

use super::fel::{FelTransport, AWUC_LEN, AWUS_LEN, F101_CHIP_ID, FEL_READ, FEL_REQUEST_LEN, FEL_STATUS_LEN, FEL_VERSION, FEL_VERSION_LEN, FEL_WRITE, REQUEST_READ, REQUEST_WRITE};

/// 模拟 BROM：AWUC(0x12) 之后的一帧若是 16 字节 FEL 命令则为请求，否则是请求数据；
/// AWUC(0x11) 之后是数据帧或状态帧，每次数据帧后跟 13 字节 AWUS。
pub(crate) struct MockFelDevice {
    pub(crate) memory: Vec<u8>,
    version: [u8; FEL_VERSION_LEN],
    /// 下一条 OUT 数据是 FEL 请求（true）还是请求携带的数据（false）。
    awaiting_request: bool,
    last_command: u16,
    data_served: bool,
    /// 待响应的 IN 读取：(长度, 是否状态帧)。
    pending_in: Option<(usize, bool)>,
    expect_awus: bool,
    /// 记录收到的 AWUC 头。
    pub(crate) frames: Vec<[u8; AWUC_LEN]>,
    /// 记录收到的 FEL 请求（16 字节）。
    pub(crate) requests: Vec<[u8; FEL_REQUEST_LEN]>,
    /// 记录 FEL_WRITE 携带的数据块。
    pub(crate) payloads: Vec<Vec<u8>>,
    /// 预置的读响应（按 AWUC 读请求顺序消费），不足时按 `memory` 返回。
    pub(crate) scripted_reads: VecDeque<Vec<u8>>,
    /// 让下一次 bulk_in 返回指定长度的短包。
    pub(crate) short_read: Option<usize>,
    /// 把 AWUS magic 改坏，验证协议层校验。
    pub(crate) corrupt_awus: bool,
}

impl MockFelDevice {
    pub(crate) fn new(size: usize) -> Self {
        let mut version = [0u8; FEL_VERSION_LEN];
        version[..8].copy_from_slice(b"AWUS\0\0\0\0");
        version[8..12].copy_from_slice(&F101_CHIP_ID.to_le_bytes());
        version[12..16].copy_from_slice(&0x0000_1234u32.to_le_bytes());
        version[16..18].copy_from_slice(&1u16.to_le_bytes());
        version[20..24].copy_from_slice(&0x0002_0000u32.to_le_bytes());
        Self {
            memory: vec![0xffu8; size],
            version,
            awaiting_request: true,
            last_command: 0,
            data_served: false,
            pending_in: None,
            expect_awus: false,
            frames: Vec::new(),
            requests: Vec::new(),
            payloads: Vec::new(),
            scripted_reads: VecDeque::new(),
            short_read: None,
            corrupt_awus: false,
        }
    }

    /// 收到的 FEL 命令码序列。
    pub(crate) fn commands(&self) -> Vec<u32> {
        self.requests.iter().map(|frame| u32::from_le_bytes(frame[0..4].try_into().unwrap())).collect()
    }

    /// 收到的 FEL 请求里的 (命令, 地址, 长度)。
    pub(crate) fn request_tuples(&self) -> Vec<(u32, u32, u32)> {
        self.requests
            .iter()
            .map(|frame| {
                (
                    u32::from_le_bytes(frame[0..4].try_into().unwrap()),
                    u32::from_le_bytes(frame[4..8].try_into().unwrap()),
                    u32::from_le_bytes(frame[8..12].try_into().unwrap()),
                )
            })
            .collect()
    }
}

impl FelTransport for MockFelDevice {
    fn bulk_out(&mut self, data: &[u8]) -> Result<()> {
        if data.len() == AWUC_LEN && &data[..4] == b"AWUC" {
            let frame: [u8; AWUC_LEN] = data.try_into().unwrap();
            let request = u16::from_le_bytes(frame[16..18].try_into().unwrap());
            let length = u32::from_le_bytes(frame[8..12].try_into().unwrap()) as usize;
            assert_eq!(u32::from_le_bytes(frame[18..22].try_into().unwrap()) as usize, length, "length2 必须等于 length");
            assert_eq!(u32::from_le_bytes(frame[12..16].try_into().unwrap()), 0x0c00_0000);
            self.frames.push(frame);
            match request {
                REQUEST_READ => {
                    assert!(length > 0, "读请求长度不能为 0");
                    // FEL_READ/FEL_VERSION 先回数据再回状态；其余命令只有状态帧。
                    let is_data = matches!(self.last_command, FEL_READ | FEL_VERSION) && !self.data_served;
                    self.pending_in = Some((length, !is_data));
                }
                REQUEST_WRITE if length == 0 => self.expect_awus = true,
                REQUEST_WRITE => {}
                other => panic!("未知 AWUC request 0x{other:04x}"),
            }
            return Ok(());
        }

        if self.awaiting_request {
            assert_eq!(data.len(), FEL_REQUEST_LEN, "FEL 请求帧必须是 16 字节");
            let mut frame = [0u8; FEL_REQUEST_LEN];
            frame.copy_from_slice(data);
            let command = u32::from_le_bytes(frame[0..4].try_into().unwrap());
            assert!(command <= u16::MAX as u32, "FEL 命令码超出 16 位");
            self.last_command = command as u16;
            self.data_served = false;
            self.requests.push(frame);
            // 只有 FEL_WRITE 会在请求之后追加数据帧。
            self.awaiting_request = self.last_command != FEL_WRITE;
            self.expect_awus = true;
            return Ok(());
        }

        assert_eq!(self.last_command, FEL_WRITE, "只有 FEL_WRITE 会携带数据");
        let address = u32::from_le_bytes(self.requests.last().unwrap()[4..8].try_into().unwrap()) as usize;
        assert!(address + data.len() <= self.memory.len(), "写越界: 0x{address:X}+{}", data.len());
        self.memory[address..address + data.len()].copy_from_slice(data);
        self.payloads.push(data.to_vec());
        self.awaiting_request = true;
        self.expect_awus = true;
        Ok(())
    }

    fn bulk_in(&mut self, len: usize) -> Result<Vec<u8>> {
        if let Some(forced) = self.short_read.take() {
            return Ok(vec![0u8; forced.min(len)]);
        }
        if let Some((pending, is_status)) = self.pending_in.take() {
            assert_eq!(pending, len, "AWUC 声明的读取长度与 bulk_in 不符");
            self.expect_awus = true;
            if is_status {
                assert_eq!(len, FEL_STATUS_LEN, "状态帧长度应为 8");
                return Ok(vec![0u8; len]);
            }
            assert!(!self.data_served, "同一次请求只回一次数据帧");
            self.data_served = true;
            if let Some(data) = self.scripted_reads.pop_front() {
                assert_eq!(data.len(), len, "预置读响应长度与请求不符");
                return Ok(data);
            }
            let request = *self.requests.last().expect("读取前必须先发 FEL 请求");
            let address = u32::from_le_bytes(request[4..8].try_into().unwrap()) as usize;
            return Ok(match self.last_command {
                FEL_VERSION => {
                    assert_eq!(len, FEL_VERSION_LEN);
                    self.version.to_vec()
                }
                FEL_READ => {
                    assert!(address + len <= self.memory.len(), "读越界: 0x{address:X}+{len}");
                    self.memory[address..address + len].to_vec()
                }
                _ => vec![0u8; len],
            });
        }
        assert!(self.expect_awus, "非预期的 IN 读取: {len} 字节");
        assert_eq!(len, AWUS_LEN, "AWUS 读取长度应为 13");
        self.expect_awus = false;
        let mut awus = *b"AWUS\0\0\0\0\0\0\0\0\0";
        if self.corrupt_awus {
            awus[3] = b'X';
        }
        Ok(awus.to_vec())
    }
}
