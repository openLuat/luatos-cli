# log-ffi 移除与日志口 IP 抓包 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [x]`) syntax for tracking.

**Goal:** 彻底移除 luatos-log-ffi，并在 luatos-cli 的显式日志命令中实现 cmd=21 统一分流、BK 文本/A5 混流解析和首包自动 PCAPNG 写入。

**Architecture:** `luatos-log` 负责 A5 帧事件、IP 记录、设备时钟与 PCAPNG；`luatos-serial` 继续只读字节并复用文本行切分；CLI 负责参数、事件输出和抓包生命周期。先独立移除 FFI，再按记录解析、PCAPNG、A5 事件、BK 混流、CLI 接入的顺序实施。

**Tech Stack:** Rust 2021、Cargo workspace、clap、anyhow、chrono、serde_json、tempfile、标准库文件 I/O。

**执行约束:** 不自动 Git commit；不修改三个上游仓库；不修改未跟踪的 `.workbuddy/`、`.hzv-eval/` 等目录。

---

## File map

- Delete: `crates/luatos-log-ffi/` — 整个 C ABI crate、头文件、示例和测试。
- Delete: `docs/luatos-log-c-abi.md` — C ABI 使用文档。
- Modify: `Cargo.toml`, `Cargo.lock`, `.codecov.yml`, `.github/copilot-instructions.md`, `.github/workflows/release.yml` — 移除 workspace、覆盖率和发布引用。
- Modify: `README.md`, `docs/luatos-cli-usage.md`, `CHANGELOG.md` — 移除 C ABI 使用说明并记录变更。
- Create: `crates/luatos-log/src/ip_capture.rs` — cmd=21 记录、时钟映射和序号统计。
- Create: `crates/luatos-log/src/pcapng.rs` — PCAPNG 块编码、接口映射、轮转和关闭。
- Create: `crates/luatos-log/src/mixed.rs` — BK 文本/A5 混流分流。
- Modify: `crates/luatos-log/src/lib.rs` — 导出模块并增加 `SocLogDecoder::feed_frames()`。
- Modify: `crates/luatos-serial/src/lib.rs` — 公开既有 `feed_log_bytes()` 供混流文本复用。
- Create: `crates/luatos-cli/src/log_capture.rs` — CLI 抓包会话、统计和输出。
- Modify: `crates/luatos-cli/src/main.rs` — 三个日志命令增加共享 PCAP 参数。
- Modify: `crates/luatos-cli/src/cmd_log.rs`, `cmd_flash.rs` — 接入统一事件与自动化无落盘分流。
- Create: `docs/netdrv-ip-capture.md` — 用户使用和文件格式说明。

### Task 1: 彻底移除 log-ffi

**Files:** Task 1 文件映射中列出的删除与修改文件。

- [x] **Step 1: 建立移除前基线**

Run:

```bash
cargo test --workspace
```

Expected: 现有测试全部通过；若存在与本次无关的失败，记录后继续，不修复无关问题。

- [x] **Step 2: 删除 crate、专用文档和 workspace 条目**

Run:

```bash
rm -r crates/luatos-log-ffi
rm docs/luatos-log-c-abi.md
```

根 `Cargo.toml` 的 members 删除：

```toml
"crates/luatos-log-ffi",
```

`.codecov.yml` 删除：

```yaml
  # C ABI 导出层 — 依赖外部 FFI 调用环境
  - "crates/luatos-log-ffi"
```

- [x] **Step 3: 删除 Release 的 FFI 构建与产物**

在 `.github/workflows/release.yml` 删除 matrix 中每个 `dll:` 项、Windows/Linux 的 `-p luatos-log-ffi` 构建、头文件和示例复制、FFI 压缩包与 artifact 上传，以及 macOS 的 FFI 双架构构建、`lipo` 和上传步骤。保留 `luatos-cli` 的构建和上传步骤。

Run:

```bash
cargo metadata --no-deps --format-version 1
```

Expected: 输出包的 `name` 不含 `luatos-log-ffi`，`Cargo.lock` 不再含该包。

- [x] **Step 4: 清理受维护文档并记录移除**

删除 README 的 `## C 共享库 (luatos-log-ffi)` 整节；`docs/luatos-cli-usage.md` 的 Release 描述改为：

```markdown
3. **GitHub Releases**:[github.com/wendal/luatos-cli/releases](https://github.com/wendal/luatos-cli/releases){:target="_blank"}(含各平台 luatos-cli 预编译包);
```

项目贡献者说明中的 crate 总数由 12 改为 11，并删除 log-ffi 条目；`.github/copilot-instructions.md` 同步删除。CHANGELOG 当前版本新增：

```markdown
- 移除 `luatos-log-ffi` crate、C ABI 示例/文档及 Release 动态库产物；`luatos-log` 的 Rust 日志解析能力保持不变。
```

- [x] **Step 5: 验证移除没有破坏 workspace**

Run:

```bash
cargo test --workspace
cargo check --release -p luatos-cli
```

Expected: 全部通过；受维护构建文件和当前使用文档中不再出现 `luatos_log_ffi`、`pySoclogAnalyze`。历史 CHANGELOG、设计/计划存档和未跟踪目录允许保留历史引用。

### Task 2: cmd=21 记录解析、时钟与序号

**Files:**
- Create: `crates/luatos-log/src/ip_capture.rs`
- Modify: `crates/luatos-log/src/lib.rs`

- [x] **Step 1: 写失败的记录解析测试**

在 `ip_capture.rs` 先写测试和固定 20 字节记录构造器：

```rust
#[test]
fn parses_truncated_ipv4_and_ipv6_without_full_headers() {
    let v4 = record(4, 1, 0, 7, 1000, 68, 1);
    let parsed = IpCaptureRecord::parse(&v4).unwrap();
    assert_eq!(parsed.adapter, 1);
    assert_eq!(parsed.direction, Direction::Rx);
    assert_eq!(parsed.sequence, 7);
    assert_eq!(parsed.original_len, 68);
    assert_eq!(parsed.packet, &[0x45]);

    let v6 = record(6, 2, 1, 8, 1010, 40, 8);
    assert!(IpCaptureRecord::parse(&v6).is_some());
}

#[test]
fn rejects_invalid_version_direction_flags_and_lengths() {
    assert!(IpCaptureRecord::parse(&[]).is_none());
    assert!(IpCaptureRecord::parse(&record(4, 1, 2, 1, 0, 20, 20)).is_none());
    assert!(IpCaptureRecord::parse(&record(4, 1, 0, 1, 0, 19, 19)).is_none());
    assert!(IpCaptureRecord::parse(&record(5, 1, 0, 1, 0, 20, 20)).is_none());
}
```

`record()` 是 `ip_capture.rs` 中 `#[cfg(test)] pub(crate)` 的模块级辅助函数，生成 version=1、flags=0、指定 adapter/direction/sequence/tick/original_len/captured_len 的合法头；包首字节由 IP 版本生成，PCAPNG 测试也复用该辅助函数。

- [x] **Step 2: 运行测试并确认编译失败**

Run:

```bash
cargo test -p luatos-log ip_capture::tests
```

Expected: FAIL，类型 `IpCaptureRecord` 和 `Direction` 尚未实现。

- [x] **Step 3: 实现严格但支持截断包的记录解析**

实现以下公开接口，所有多字节字段使用 `from_le_bytes`：

```rust
pub const IP_CAPTURE_CMD: u32 = 21;
pub const IP_CAPTURE_HEADER_LEN: usize = 20;
pub const IP_CAPTURE_SNAPLEN: usize = 1500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction { Rx, Tx }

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
        if data.len() <= IP_CAPTURE_HEADER_LEN || data[0] != 1 || data[2] > 1 || data[3] != 0 { return None; }
        let original_len = u16::from_le_bytes(data[16..18].try_into().ok()?);
        let captured_len = u16::from_le_bytes(data[18..20].try_into().ok()?) as usize;
        let packet = &data[IP_CAPTURE_HEADER_LEN..];
        if captured_len == 0 || captured_len > IP_CAPTURE_SNAPLEN || captured_len > original_len as usize || captured_len != packet.len() { return None; }
        let minimum = match packet[0] >> 4 { 4 => 20, 6 => 40, _ => return None };
        if original_len < minimum { return None; }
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
```

- [x] **Step 4: 写时钟、重启和序号测试**

```rust
#[test]
fn clock_is_monotonic_and_counts_only_forward_gaps() {
    let mut clock = CaptureClock::default();
    assert_eq!(clock.timestamp(&IpCaptureRecord::parse(&record(4, 1, 0, 10, 5_000, 20, 20)).unwrap(), 1_000_000), 1_000_000);
    assert_eq!(clock.timestamp(&IpCaptureRecord::parse(&record(4, 1, 0, 11, 5_010, 20, 20)).unwrap(), 1_000_100), 1_010_000);
    assert_eq!(clock.timestamp(&IpCaptureRecord::parse(&record(4, 1, 0, 12, 5_009, 20, 20)).unwrap(), 1_000_200), 1_010_000);
    assert_eq!(clock.missing_packets(), 0);
    clock.timestamp(&IpCaptureRecord::parse(&record(4, 1, 0, 15, 5_020, 20, 20)).unwrap(), 1_000_300);
    assert_eq!(clock.missing_packets(), 2);
}

#[test]
fn boot_log_resets_clock_and_sequence_baseline() {
    let mut clock = CaptureClock::default();
    clock.timestamp(&IpCaptureRecord::parse(&record(4, 1, 0, 100, 9_000, 20, 20)).unwrap(), 1_000_000);
    clock.observe_log("I/main LuatOS@Air1601", 5);
    assert_eq!(clock.timestamp(&IpCaptureRecord::parse(&record(4, 1, 0, 1, 10, 20, 20)).unwrap(), 2_000_000), 2_000_000);
    assert_eq!(clock.missing_packets(), 0);
}
```

- [x] **Step 5: 实现 CaptureClock 并运行测试**

接口固定为：

```rust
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
    pub fn observe_log(&mut self, message: &str, tick_ms: u64);
    pub fn timestamp(&mut self, record: &IpCaptureRecord<'_>, now_us: u64) -> u64;
    pub fn missing_packets(&self) -> u64;
}
```

按规格实现首包映射、`soc poweron:`/`I/main LuatOS@`/`BASEINFO:` 重启、tick+sequence 联合回退、未来 5 秒重映射、u32 序号回绕和单调钳制。

Run:

```bash
cargo test -p luatos-log ip_capture::tests
```

Expected: PASS。

### Task 3: PCAPNG 写入器

**Files:**
- Create: `crates/luatos-log/src/pcapng.rs`
- Modify: `crates/luatos-log/src/lib.rs`

- [x] **Step 1: 写独立块读取器和失败测试**

测试读取器按小端逐块读取 `type/len/trailing_len`，不调用生产块编码函数。至少写：

```rust
#[test]
fn first_packet_creates_raw_ip_interfaces_with_direction() {
    let tmp = tempfile::tempdir().unwrap();
    let mut writer = PcapngWriter::with_limit(tmp.path(), "COM7", 4096);
    writer.append(&record(4, 2, 0, 1, 1000, 68, 20), 1_000_000).unwrap();
    writer.append(&record(4, 2, 1, 2, 1010, 68, 20), 1_001_000).unwrap();
    writer.close().unwrap();
    let data = std::fs::read(writer.files()[0].clone()).unwrap();
    let blocks = read_blocks(&data);
    assert_eq!(blocks[0].block_type, 0x0A0D0D0A);
    assert_eq!(blocks[1].link_type(), Some(101));
    assert_eq!(blocks[2].direction_flags(), Some(1));
    assert_eq!(blocks[3].direction_flags(), Some(2));
    assert_eq!(blocks[2].original_len(), Some(68));
    assert_eq!(blocks[2].captured_len(), Some(20));
}

#[test]
fn no_packet_means_no_file() {
    let tmp = tempfile::tempdir().unwrap();
    let writer = PcapngWriter::new(tmp.path(), "COM7");
    assert!(writer.files().is_empty());
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}
```

- [x] **Step 2: 运行测试并确认失败**

Run:

```bash
cargo test -p luatos-log pcapng::tests
```

Expected: FAIL，`PcapngWriter` 尚未实现。

- [x] **Step 3: 实现 PCAPNG 块和文件生命周期**

固定接口：

```rust
pub enum PcapngEvent { Opened(PathBuf), Rotated(PathBuf) }

pub struct CaptureSummary {
    pub files: Vec<PathBuf>,
    pub packets: u64,
    pub missing_packets: u64,
    pub failed: bool,
    pub error: Option<String>,
}

impl PcapngWriter {
    pub fn new(directory: &Path, port: &str) -> Self;
    pub fn with_limit(directory: &Path, port: &str, max_bytes: usize) -> Self;
    pub fn observe_log(&mut self, message: &str, tick_ms: u64);
    pub fn append(&mut self, record: &IpCaptureRecord<'_>, now_us: u64) -> anyhow::Result<Vec<PcapngEvent>>;
    pub fn flush(&mut self) -> anyhow::Result<()>;
    pub fn close(&mut self) -> anyhow::Result<CaptureSummary>;
    pub fn files(&self) -> &[PathBuf];
}
```

实现要求：

- SHB：type `0x0A0D0D0A`、byte-order magic `0x1A2B3C4D`、version 1.0、section length -1。
- IDB：LinkType 101、SnapLen 1500，选项含 `if_name=netdrv-<adapter>`、`if_tsresol=6` 和 endofopt。
- EPB：type 6，时间戳高低 32 位、interface_id、captured/original length、32 位 packet padding，标准 `epb_flags` option code 2，RX=1、TX=2。
- 通用 `block(type, body)` 同时写首尾 total length；options 也按 32 位填充。
- 使用 `OpenOptions::new().write(true).create_new(true)`，默认上限 `200 * 1024 * 1024`。
- 新 adapter 的 IDB 与首个 EPB 一起计算轮转空间；轮转后清空接口映射但保留 `CaptureClock`。
- 首包才建目录和文件；SHB 立即 flush；每个新块前保存已确认长度，失败时截断并进入 failed 状态。

- [x] **Step 4: 增加轮转、多网卡和错误测试**

```rust
#[test]
fn rotates_before_a_complete_record_exceeds_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let packet_len = 20;
    let limit = encoded_shb_len() + encoded_idb_len(2) + 2 * encoded_epb_len(packet_len);
    let mut writer = PcapngWriter::with_limit(tmp.path(), "COM7", limit);
    writer.append(&record(4, 2, 0, 1, 1000, 68, packet_len), 1_000_000).unwrap();
    writer.append(&record(4, 2, 1, 2, 1010, 68, packet_len), 1_001_000).unwrap();
    writer.append(&record(4, 2, 1, 3, 1020, 68, packet_len), 1_002_000).unwrap();
    writer.close().unwrap();
    assert_eq!(writer.files().len(), 2);
    assert!(writer.files().iter().all(|p| std::fs::metadata(p).unwrap().len() as usize <= limit));
    assert_eq!(count_epbs(&writer.files()[0]), 2);
    assert_eq!(count_epbs(&writer.files()[1]), 1);
}
```

`encoded_shb_len()`、`encoded_idb_len(adapter)`、`encoded_epb_len(captured_len)` 是生产文件中供块编码和本测试共用的私有长度函数；`count_epbs(path)` 使用独立块读取器统计 type=6。另测同名文件不被覆盖、写盘失败后第二次 `append()` 不重试。

Run:

```bash
cargo test -p luatos-log pcapng::tests
```

Expected: PASS，所有文件可由独立块读取器完整读完，无半块。

### Task 4: A5 帧事件接口

**Files:**
- Modify: `crates/luatos-log/src/lib.rs`

- [x] **Step 1: 写命令帧流式测试**

复用测试模块现有 `build_soc_frame`：

```rust
#[test]
fn feed_frames_returns_commands_while_feed_still_filters_them() {
    let mut payload = vec![0u8; 24];
    payload[12..16].copy_from_slice(&4u32.to_le_bytes());
    payload[16..20].copy_from_slice(&21u32.to_le_bytes());
    payload.extend_from_slice(&[1, 2, 0, 0]);
    let wire = build_soc_frame(&payload);

    let mut events = SocLogDecoder::new();
    let frames = events.feed_frames(&wire);
    assert!(matches!(&frames[0], SocFrame::Cmd(c) if c.cmd == 21 && c.len == 4 && c.payload.len() == 4));

    let mut compatibility = SocLogDecoder::new();
    assert!(compatibility.feed(&wire).is_empty());
}
```

再测试把同一帧按每个字节拆分输入，以及普通 cmd=0 仍返回 `SocFrame::Log`。

- [x] **Step 2: 运行测试并确认失败**

Run:

```bash
cargo test -p luatos-log feed_frames_returns_commands
```

Expected: FAIL，`feed_frames` 不存在。

- [x] **Step 3: 提取唯一完整帧解码入口**

增加：

```rust
pub fn feed_frames(&mut self, data: &[u8]) -> Vec<SocFrame>;

pub fn feed(&mut self, data: &[u8]) -> Vec<LogEntry> {
    self.feed_frames(data).into_iter().filter_map(|frame| match frame {
        SocFrame::Log(entry, _) => Some(entry),
        SocFrame::Cmd(_) => None,
    }).collect()
}

fn decode_unescaped_frame(data: &[u8]) -> Option<SocFrame>;
```

`feed_frames` 沿用现有 8 KiB 流式缓冲和转义状态；闭合后调用 `decode_unescaped_frame`。`decode_one` 完成边界查找和反转义后也调用同一函数，消除 CRC/header/cmd 分支重复。命令帧仍保留声明 `len` 与实际 `payload`，CLI 必须比较二者以拒绝截断的 cmd=21。

- [x] **Step 4: 运行 luatos-log 全量测试**

Run:

```bash
cargo test -p luatos-log
```

Expected: 新测试与所有既有 SOC/EC718/RDA/文本测试通过。

### Task 5: BK 文本/A5 混流解码器

**Files:**
- Create: `crates/luatos-log/src/mixed.rs`
- Modify: `crates/luatos-log/src/lib.rs`
- Modify: `crates/luatos-serial/src/lib.rs`

- [x] **Step 1: 写混流失败测试**

测试模块中的 `build_soc_command_frame(cmd, payload)` 先构造 24 字节头，在 `[12..16]` 写 payload 长度、`[16..20]` 写 cmd，追加 payload 和 `crc16_soc_log`，最后按 A5/A6 规则转义并加首尾 A5；它不复用被测的 Mixed 解码逻辑。

```rust
#[test]
fn separates_text_and_a5_without_leaking_frame_bytes() {
    let wire = build_soc_command_frame(21, &[1, 2, 3, 4]);
    let mut input = b"before\r\n".to_vec();
    input.extend_from_slice(&wire);
    input.extend_from_slice(b"after\r\n");
    let mut decoder = MixedLogDecoder::new();
    let events = decoder.feed(&input);
    let text = events.iter().filter_map(|e| match e { MixedLogEvent::Text(t) => Some(t), _ => None }).flatten().copied().collect::<Vec<_>>();
    assert_eq!(text, b"before\r\nafter\r\n");
    assert!(events.iter().any(|e| matches!(e, MixedLogEvent::Soc(SocFrame::Cmd(c)) if c.cmd == 21)));
}

#[test]
fn invalid_candidate_returns_original_text_once() {
    let mut decoder = MixedLogDecoder::new();
    let events = decoder.feed(b"left\xa5not-a-frame\xa5right\n");
    let text = events.iter().filter_map(|e| match e { MixedLogEvent::Text(t) => Some(t), _ => None }).flatten().copied().collect::<Vec<_>>();
    assert_eq!(text, b"left\xa5not-a-frameright\n");
}
```

补充任意字节拆帧、连续 `A5...A5A5...A5`、8 KiB 上限和 `finish()` 只 flush 帧外文本的测试。

- [x] **Step 2: 运行测试并确认失败**

Run:

```bash
cargo test -p luatos-log mixed::tests
```

Expected: FAIL，`MixedLogDecoder` 和事件类型不存在。

- [x] **Step 3: 实现候选帧状态机**

固定接口：

```rust
pub enum MixedLogEvent {
    Text(Vec<u8>),
    Soc(SocFrame),
}

pub struct MixedLogDecoder {
    text: Vec<u8>,
    candidate: Option<Vec<u8>>,
}

impl MixedLogDecoder {
    pub fn new() -> Self;
    pub fn feed(&mut self, data: &[u8]) -> Vec<MixedLogEvent>;
    pub fn finish(&mut self) -> Vec<MixedLogEvent>;
}
```

实现规则：帧外 A5 开始前先 emit 文本；候选含起始/结束 A5；完整候选调用 `SocLogDecoder::decode_one()`；合法帧 emit `Soc` 并退出候选，非法帧将除末尾 A5 外的原始字节 emit 为 `Text`，末尾 A5 留作下一候选；候选有线长度超过 `2 * 8192 + 2` 时丢弃并退出候选，不交给文本。`finish()` 丢弃未闭合二进制候选，只返回帧外文本。

把 `luatos-serial::feed_log_bytes` 改为 `pub fn`，函数体和既有测试不变，供 CLI 对 `Text(Vec<u8>)` 继续按 16 KiB 行上限切分。

- [x] **Step 4: 运行混流和串口测试**

Run:

```bash
cargo test -p luatos-log mixed::tests
cargo test -p luatos-serial
```

Expected: PASS，无重复文本、无帧内换行泄漏。

### Task 6: CLI 抓包会话与三个显式命令

**Files:**
- Create: `crates/luatos-cli/src/log_capture.rs`
- Modify: `crates/luatos-cli/src/main.rs`
- Modify: `crates/luatos-cli/src/cmd_log.rs`

- [x] **Step 1: 写参数冲突和会话行为测试**

在 `log_capture.rs` 测试中验证：

```rust
#[test]
fn disabled_capture_still_consumes_cmd21_without_files() {
    let tmp = tempfile::tempdir().unwrap();
    let mut session = LogCapture::new(true, Some(tmp.path()), "COM7", OutputFormat::Text, "log.test").unwrap();
    let entry = session.handle_frame(command_frame(21, &valid_record()));
    assert!(entry.is_none());
    assert!(session.finish().files.is_empty());
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[test]
fn mismatched_outer_length_is_invalid_and_does_not_create_file() {
    let tmp = tempfile::tempdir().unwrap();
    let mut session = LogCapture::new(false, Some(tmp.path()), "COM7", OutputFormat::Text, "log.test").unwrap();
    let mut frame = command_frame(21, &valid_record());
    if let SocFrame::Cmd(ref mut c) = frame { c.len += 1; }
    assert!(session.handle_frame(frame).is_none());
    assert_eq!(session.invalid_records, 1);
    assert!(session.finish().files.is_empty());
}
```

Clap 层用 `LogCommands::try_parse_from` 或等价现有解析入口验证 `--no-pcap` 与 `--pcap-dir` 冲突。

- [x] **Step 2: 运行测试并确认失败**

Run:

```bash
cargo test -p luatos-cli log_capture
```

Expected: FAIL，`LogCapture` 不存在。

- [x] **Step 3: 实现 LogCapture 和共享参数**

`main.rs` 增加：

```rust
#[derive(clap::Args, Debug, Clone, Default)]
pub struct PcapArgs {
    #[arg(long)]
    pub no_pcap: bool,
    #[arg(long, conflicts_with = "no_pcap")]
    pub pcap_dir: Option<String>,
}
```

在 `View`、`ViewBinary`、`Record` 中分别增加 `#[command(flatten)] pcap: PcapArgs` 并传入对应函数。

`log_capture.rs` 固定接口：

```rust
pub struct LogCapture {
    writer: Option<PcapngWriter>,
    invalid_records: u64,
    interfaces: BTreeMap<u8, (u64, u64)>,
    format: OutputFormat,
    command: &'static str,
    reported_error: bool,
    finished: bool,
}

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
    pub fn new(no_pcap: bool, directory: Option<&Path>, port: &str, format: OutputFormat, command: &'static str) -> anyhow::Result<Self>;
    pub fn handle_frame(&mut self, frame: SocFrame) -> Option<LogEntry>;
    pub fn flush(&mut self);
    pub fn finish(&mut self) -> LogCaptureSummary;
}
```

`LogCapture::finish()` 将 writer 的 `CaptureSummary` 与自己的 invalid/interface 统计合并。测试中的 `valid_record()` 直接构造与 Task 2 相同的 20 字节头加 IPv4 包；`command_frame(cmd, payload)` 构造 `SocCmdFrame { ms: 0, address: 0, len: payload.len() as u32, cmd, sn: 0, msg_type: 0, cpu: 255, payload: payload.to_vec() }` 并返回 `SocFrame::Cmd`。

`Log` 分支调用 writer 的 `observe_log(message, header.ms)` 并返回 entry；cmd=21 先检查 `c.len as usize == c.payload.len()`，再解析记录并 append；其他 cmd 返回 None。目录缺省 `Path::new("./pcap")`。文件建立/轮转用现有 event 输出路径，错误只报告一次并禁用 writer；finish 输出包数、各 adapter RX/TX、非法记录、推定丢失、文件和失败状态。

- [x] **Step 4: 接入 log view-binary 的 SOC 分支**

把 SOC 分支的 `dec.feed(data)` 改为 `dec.feed_frames(data)`，逐帧交给 `LogCapture::handle_frame()`；返回的普通日志继续 `emit_log_entry` 和智能诊断。每个串口读取批次结束调用 `flush()`，串流结束调用 `finish()`。EC718 和 raw `--save` 分支保持原行为。

- [x] **Step 5: 接入 log view 与 log record 的文本分支**

非 RDA 的 `log view` 和整个 `log record` 改用 `stream_binary + MixedLogDecoder`。`MixedLogEvent::Text` 调用公开的 `feed_log_bytes()`，行回调继续原 dispatcher、终端输出、智能诊断、LogWriter；`MixedLogEvent::Soc` 交给 `LogCapture`。串流结束先处理 `mixed.finish()`，再 flush/finish capture。

RDA8910 分支保持原解码器。`log record --output` 仍只控制普通日志，PCAP 默认目录不跟随它。

- [x] **Step 6: 运行 CLI 测试**

Run:

```bash
cargo test -p luatos-cli log_capture
cargo test -p luatos-cli cmd_log
```

Expected: PASS；参数冲突被 clap 拒绝，无合法记录不建文件，普通日志事件行为不变。

### Task 7: 自动化入口、文档与全量验收

**Files:**
- Modify: `crates/luatos-cli/src/cmd_log.rs`
- Modify: `crates/luatos-cli/src/cmd_flash.rs`
- Create: `docs/netdrv-ip-capture.md`
- Modify: `README.md`, `CHANGELOG.md`, `docs/models/air8101-bk72xx.md`, `docs/models/air1601-air1604.md`

- [x] **Step 1: 自动化路径只分流不落盘**

`capture_log_lines()` 和 `tail_log_after_flash()` 的 SOC 分支改用 `feed_frames()`，只处理 `SocFrame::Log`；文本分支改用 `MixedLogDecoder` 和 `feed_log_bytes()`，不创建 `LogCapture` 或 PCAPNG。现有 RDA/EC718 路径不变。

Run:

```bash
cargo test -p luatos-cli
```

Expected: 所有测试通过，自动化函数没有新增抓包参数或文件输出。

- [x] **Step 2: 编写用户文档并同步项目说明**

`docs/netdrv-ip-capture.md` 至少包含：

````markdown
# 日志口 IP 抓包

```bash
luatos-cli log view-binary --port COM10 --baud 6000000 --probe
luatos-cli log view --port COM11 --baud 2000000 --pcap-dir captures
luatos-cli log record --port COM11 --output logs --no-pcap
```

收到首条合法 cmd=21 才建立 PCAPNG，默认目录 `./pcap`。文件使用 LINKTYPE_RAW，IDB 区分网卡，EPB flags 区分 RX/TX；单文件 200 MiB 轮转。`trun` 和刷机后续接不自动建文件。
````

README 的日志特性和快速开始加入上述能力；模组表将 Air8101、Air1601–1604 的日志列更新为“文本/二进制 + IP 抓包”（按各自行原格式）；CHANGELOG 当前版本记录统一分流、PCAPNG 和参数。型号文档链接新指南。

- [x] **Step 3: 运行完整标准回归**

Run:

```bash
cargo fmt --all -- --check
cargo clippy --workspace -- -D warnings
cargo test --workspace
cargo check --release -p luatos-cli
```

Expected: 四条命令全部成功，无新 warning。

- [x] **Step 4: 做最终差异与产物检查**

Run:

```bash
git status --short
```

Expected: 只有两份规格、一份计划、实现/文档的预期修改；没有测试生成日志、PCAPNG、临时目录或 FFI 构建产物。保留用户已有未跟踪目录，不删除。

- [x] **Step 5: 真机验收并明确未验证项**

在 Air1601 + CH390、Air8101 + Wi-Fi STA 分别执行 DHCP/HTTP 和 128/1500 字节抓包，使用 Wireshark 检查接口、方向、截断、时间和普通日志；测试 Ctrl+C、断连、重启和重连。

Expected: PCAPNG 可完整打开，网卡/RX/TX 正确，无普通日志乱码，重连生成新文件。若当前会话无法访问硬件或 Wireshark，必须明确标记“真机与 Wireshark 未验证”，不能以单元测试替代声明通过。

实际结果（2026-11-22）：Air1602 V1033 + CH390 两次抓包为 25/28 包，Air8101 V2023 + Wi-Fi STA 两次为 24/25 包；HTTP 均为 200，推定丢失和非法记录均为 0。Wireshark 4.6.10 确认 LINKTYPE_RAW、netdrv-4/netdrv-2、RX/TX、128 字节截断、1500 字节完整包及严格递增时间戳。Ctrl+Break 正常收尾，设备重启和主机重连后生成新文件。Air8101 设备 DHCP 成功，但其抓包流未包含 DHCP 记录，后续 DNS/HTTP 记录完整。
