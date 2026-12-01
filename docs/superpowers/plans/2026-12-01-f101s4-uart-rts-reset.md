# F101S4 UART 下载与 RTS 复位 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让 luatos-cli 在 RTS 接 RESET、DTR 不接的硬件上，通过 UART 完整刷写 F101S4 的 app/script 并验证启动，同时把 S3/S4 的完整 run 统一为只写 app/script。

**Architecture:** 在现有 `F101Package` 中显式区分 S3/S4，在现有 `f101::workflow` 状态机中按型号生成写入计划并禁止 S4 FEL。RTS 脉冲由同一个 `UartLoader` 会话执行，首次握手、分区重连和最终启动验证共用一条路径。

**Tech Stack:** Rust、anyhow、serde/serde_json、serialport、Cargo 内联单元测试、真实 COM38 UART 硬件。

**约束:** 不自动执行 Git 提交；只有用户明确要求时才提交。设计文档为 `docs/superpowers/specs/2026-12-01-f101s4-uart-rts-reset-design.md`。

> **2026-12-01 修订：启动标记兼容（最新，覆盖全文相关表述）。** 当前 SDK 的 `projects/luatos/main.c` 在 `main` 开头输出 `F101_CSDK_BOOT board=<board> model=<model> source=<source_id>`，Lua 启动成功后输出 `F101_CSDK_READY`；本文原先只写 `F101_BOOT` / `F101_UART_READY`。工具现在同时接受两代标记：
>
> - 当前应用：`F101_CSDK_BOOT ... source=<source_id>` + `F101_CSDK_READY`。
> - 旧 S3 固件：`F101_BOOT ... source=<source_id>` + `F101_UART_READY`。
>
> `source=` 仍必须与包内 `source_id` 完全一致，`starting at`、HELLO、COMMIT 等日志不能替代启动行；就绪标记必须是独立精确标记，`F101_CSDK_BOOT` 不算 ready。后文凡出现旧标记名处，均按本条理解为「两代标记同时接受」。该兼容已在 2026-12-01 的 F101S4 真机验收中实测（见 Task 6 结果）；S3 未做本轮回归。

> **2026-12-01 用户修订（执行前必读）：** S3/S4 的 Bootloader 是同一份代码，当前 SDK 的 S3 与 S4 101 包都没有 `res`。本文原有「保持 F101S3 行为不变、完整 run 仍写 app→script→res 并要求 `MAINTENANCE`」的任务**已作废**，统一改为：
>
> - S3/S4 的完整 `flash run` 都只写 app → script，只要求 `PARTITION`，不再要求维护能力。
> - 当前 SDK 的三镜像 S3 包可直接 Run；旧版 S3 包的 `res` 仍可解析，但 Run 忽略。
> - 只有显式写 `res` 才要求维护能力；`flash flash-res` 仍不支持。
> - S3 的 FEL 修 Bootloader 路径、S4 禁止 FEL 的边界不变。
>
> 后文与本节冲突的步骤一律按本节执行；设计文档已同步加同样的修订说明。

---

## 文件结构

- `crates/luatos-soc/src/chip.rs`：F101S4 芯片名归一化。
- `crates/luatos-soc/src/f101.rs`：S3/S4 format、型号判断、分型号完整镜像校验。
- `crates/luatos-flash/src/f101/uart.rs`：同一串口句柄上的 RTS 脉冲与波特率恢复。
- `crates/luatos-flash/src/f101/workflow.rs`：S4 写入计划、能力要求、FEL 禁止路径、RTS 重连和报告。
- `crates/luatos-flash/src/f101/mod.rs`：S3 完整刷机能力常量及模块注释。
- `crates/luatos-cli/src/reset_args.rs`：CLI RTS 参数到 `F101Options` 的映射。
- `crates/luatos-cli/src/cmd_flash.rs`：开放 F101 UART RTS、输出 RTS 复位来源。
- `crates/luatos-cli/src/cmd_soc.rs`：按实际型号显示固件包名称。
- `README.md`、`CHANGELOG.md`、`CLAUDE.md`、`docs/f101-flash-protocol.md`、`docs/luatos-cli-usage.md`、`docs/models/f101s3.md`：能力和接线说明。

### Task 1: 解析 F101S4 包

**Files:**
- Modify: `crates/luatos-soc/src/chip.rs`
- Modify: `crates/luatos-soc/src/f101.rs`
- Modify: `crates/luatos-cli/src/cmd_soc.rs`

- [ ] **Step 1: 写芯片别名和真实 S4 包的失败测试**

在 `chip.rs` 的 `known_names_map_to_variants` 和 `matching_is_case_insensitive` 增加：

```rust
assert_eq!(ChipFamily::from_chip_type("f101s4"), ChipFamily::F101);
assert_eq!(ChipFamily::from_chip_type("F101S4"), ChipFamily::F101);
```

在 `f101.rs` 测试模块增加：

```rust
const REAL_S4_SOC: &str = r"D:\github\luatos-sdk-f101s3\soc_types\F101S4\101\LuatOS-SoC_V1001_F101S4_101.soc";

#[test]
fn real_f101s4_soc_loads_and_validates() {
    if !std::path::Path::new(REAL_S4_SOC).exists() {
        eprintln!("Skipping: {REAL_S4_SOC} not found");
        return;
    }
    let info = crate::read_soc_info(REAL_S4_SOC).expect("read_soc_info");
    assert_eq!(info.family(), ChipFamily::F101);
    assert_eq!(info.rom.file, "app.img");
    assert_eq!(info.download.app_addr.as_deref(), Some("0x20000"));
    let package = F101Package::load_from_soc(REAL_S4_SOC).expect("S4 package");
    assert!(package.is_s4());
    assert_eq!(package.partitions().len(), 7);
    assert_eq!(package.images().len(), 3);
    assert!(package.image("res").is_none());
    package.require_run_images().expect("S4 不需要 res");
}

#[test]
fn s4_metadata_uses_its_own_format() {
    let mut metadata = test_metadata();
    metadata["format"] = serde_json::json!(F101S4_FORMAT);
    metadata["chip"] = serde_json::json!({"type": "f101s4"});
    metadata["images"].as_array_mut().unwrap().retain(|image| image["partition"] != "res");
    let (_file, result) = load_with(metadata);
    let package = result.expect("合法 S4 包");
    assert!(package.is_s4());
    package.require_run_images().unwrap();
}
```

- [ ] **Step 2: 运行测试并确认当前实现失败**

Run: `cargo test -p luatos-soc f101s4 -- --nocapture`

Expected: 编译失败（`F101S4_FORMAT`/`is_s4` 尚不存在），或真实包仍报 `missing field rom`；不得在未看到失败时直接进入实现。

- [ ] **Step 3: 实现 S4 format、型号判断和分型号镜像要求**

在 `chip.rs` 把映射改为：

```rust
"f101" | "f101s3" | "f101s4" => ChipFamily::F101,
```

在 `f101.rs` 增加并应用：

```rust
pub const F101S3_FORMAT: &str = "f101s3-partitioned-soc-v1";
pub const F101S4_FORMAT: &str = "f101s4-partitioned-soc-v1";
pub const F101_FORMAT: &str = F101S3_FORMAT;
pub const F101S3_RUN_PARTITIONS: [&str; 4] = ["bootloader", "app", "script", "res"];
pub const F101S4_RUN_PARTITIONS: [&str; 3] = ["bootloader", "app", "script"];
pub const F101_RUN_PARTITIONS: [&str; 4] = F101S3_RUN_PARTITIONS;

impl F101Info {
    pub fn is_s4(&self) -> bool {
        self.chip.chip_type.eq_ignore_ascii_case("f101s4")
    }
}

impl F101Package {
    pub fn is_s4(&self) -> bool {
        self.info.is_s4()
    }

    pub fn require_run_images(&self) -> Result<()> {
        let required: &[&str] = if self.is_s4() { &F101S4_RUN_PARTITIONS } else { &F101S3_RUN_PARTITIONS };
        for partition in required {
            self.require_image(partition)?;
        }
        Ok(())
    }
}
```

`validate_header` 接受两个 format，并保证 format 与芯片型号一致：

```rust
let format_matches = match self.format.as_str() {
    F101S3_FORMAT => !self.is_s4(),
    F101S4_FORMAT => self.is_s4(),
    _ => false,
};
ensure!(format_matches, "不支持的 F101 SOC 格式/型号组合: format={} chip={}", self.format, self.chip.chip_type);
```

`is_f101_info` 的 format 判断改为 `matches!(format, F101S3_FORMAT | F101S4_FORMAT)`。`cmd_soc.rs` 的 Firmware 行使用 `if f101.is_s4() { "F101S4" } else { "F101S3" }`，不再固定打印 S3。

- [ ] **Step 4: 运行解析测试和 S3 回归**

Run: `cargo test -p luatos-soc f101 -- --nocapture`

Expected: 所有 F101 测试通过；真实 S3 仍要求 4 个镜像，真实 S4 通过 3 个镜像校验。

Run: `cargo run -q -p luatos-cli -- soc info 'D:\github\luatos-sdk-f101s3\soc_types\F101S4\101\LuatOS-SoC_V1001_F101S4_101.soc'`

Expected: 输出 `Chip: f101s4`、7 个分区、3 个镜像和正确 source_id，无 `missing field rom`。

### Task 2: S4 工作流只写 app/script 且禁止 FEL

**Files:**
- Modify: `crates/luatos-flash/src/f101/mod.rs`
- Modify: `crates/luatos-flash/src/f101/workflow.rs`

- [ ] **Step 1: 写 S4 写入计划、能力和 FEL 拒绝的失败测试**

在 `workflow.rs` 测试模块扩展现有 `Fixture`：`new`/`with_images` 继续传 `f101s3`，新增 `Fixture::s4()` 调用同一构造函数并传 `f101s4`。构造函数按型号选择 format；S4 不生成 res 分区，在原 res 范围生成 reserved 分区，镜像列表只传 bootloader/app/script：

把现有 `Fixture::build` 的签名改为 `fn build(names: &[&str], source_id: Option<&str>, chip_type: &str) -> Self`，`new`/`with_images` 的调用补第三个参数 `"f101s3"`，并加入：

```rust
fn s4() -> Self {
    Self::build(&["bootloader", "app", "script"], Some(SOURCE_ID), "f101s4")
}
```

在 `build` 内，用下面两段完整代码替换现有 partitions 循环和 metadata 字面量；文件、ZIP、archive 和 package 的现有构造语句保持原样：

```rust
let s4 = chip_type == "f101s4";
let mut partitions = serde_json::Map::new();
for (name, offset, size) in TEST_PARTITIONS {
    let name = if s4 && name == "res" { "reserved" } else { name };
    partitions.insert(name.to_string(), serde_json::json!({"offset": offset, "size": size}));
}
let images: Vec<serde_json::Value> = files
    .iter()
    .filter(|(partition, ..)| names.contains(partition))
    .map(|(partition, file, data)| {
        let (_, offset, size) = TEST_PARTITIONS.iter().find(|(name, ..)| name == partition).expect("测试分区存在");
        serde_json::json!({
            "partition": partition,
            "file": file,
            "offset": offset,
            "size": size,
            "bytes": data.len(),
            "sha256": sha256_hex(data),
        })
    })
    .collect();
```

```rust
let metadata = serde_json::json!({
    "format": if s4 { "f101s4-partitioned-soc-v1" } else { "f101s3-partitioned-soc-v1" },
    "firmware_type": 101,
    "chip": {"type": chip_type},
    "source_id": source_id,
    "flash_size": FLASH_SIZE,
    "partitions": partitions,
    "images": images,
});
```

新增测试直接使用现有 `execute` 注入 fake backend：

```rust
#[test]
fn s4_run_writes_app_and_script_without_maintenance_capability() {
    let fixture = Fixture::s4();
    let mut archive = fixture.archive();
    let mut backend = FakeBackend::new(vec![LoaderScript::uart(CAP_PARTITION)]);
    let (progress, _log) = progress_log();
    let cancel = backend.cancel();
    let report = execute(&mut backend, F101Request::Run { script_overlay: None }, &fixture.package, &mut archive, &options(None), &progress, cancel).unwrap();
    let names: Vec<&str> = report.writes.iter().map(|write| write.partition.as_str()).collect();
    assert_eq!(names, ["app", "script"]);
    assert!(report.fel.is_none());
    assert_eq!(backend.log.borrow().loader_opens, 2);
}

#[test]
fn s4_missing_uart_never_falls_back_to_fel() {
    let fixture = Fixture::s4();
    let mut archive = fixture.archive();
    let mut backend = FakeBackend::new(vec![LoaderScript::missing()]);
    let (progress, _log) = progress_log();
    let cancel = backend.cancel();
    let error = execute(&mut backend, F101Request::Run { script_overlay: None }, &fixture.package, &mut archive, &options(None), &progress, cancel).unwrap_err();
    assert!(format!("{error:#}").contains("F101S4"));
    assert!(backend.log.borrow().bootloader_flashes.is_empty());
    assert_eq!(backend.log.borrow().fel_probes, 0);
}

#[test]
fn s4_bootloader_only_is_rejected_before_hardware() {
    let fixture = Fixture::s4();
    let mut archive = fixture.archive();
    let mut backend = FakeBackend::new(vec![]);
    let (progress, _log) = progress_log();
    let cancel = backend.cancel();
    let error = execute(&mut backend, F101Request::BootloaderOnly, &fixture.package, &mut archive, &options(None), &progress, cancel).unwrap_err();
    assert!(format!("{error:#}").contains("不支持"));
    assert!(backend.log.borrow().events.is_empty());
}
```

- [ ] **Step 2: 运行工作流测试并确认失败**

Run: `cargo test -p luatos-flash f101::workflow::tests::s4_ -- --nocapture`

Expected: 当前 S4 计划仍要求 res、仍要求 CAP_MAINTENANCE，或测试构造器尚未存在而编译失败。

- [ ] **Step 3: 实现分型号计划与能力要求**

把 `F101Request::required_capabilities` 改为接收包：

```rust
fn required_capabilities(&self, package: &F101Package) -> u32 {
    match self {
        Self::Run { .. } if package.is_s4() => CAP_PARTITION,
        Self::Run { .. } => RUN_REQUIRED_CAPABILITIES,
        Self::Script { .. } => CAP_PARTITION,
        Self::WritePartition { partition, .. } if *partition == "res" => CAP_PARTITION | CAP_MAINTENANCE,
        Self::WritePartition { .. } => CAP_PARTITION,
        Self::ErasePartitions { .. } => CAP_PARTITION,
        Self::BootloaderOnly => 0,
    }
}
```

`execute` 使用 `request.required_capabilities(package)`。`Plan::prepare` 对 S4 BootloaderOnly 直接 `bail!("F101S4 的 flash bootloader 暂不支持：请使用已安装的兼容 Bootloader 通过 UART 下载")`。Run 的错误文案按型号列出必需镜像，先构造 app/script，再仅对非 S4 追加：

```rust
if !package.is_s4() {
    writes.push(PlannedWrite {
        partition: "res".to_string(),
        image: package.image_bytes("res", archive)?,
        custom: false,
    });
}
```

- [ ] **Step 4: 在所有 FEL 入口前增加 S4 防线**

在 `connect_uart` 即将调用 `update_bootloader_via_fel` 的分支，以及 `update_bootloader_via_fel` 开头加入：

```rust
ensure!(
    !self.package.is_s4(),
    "F101S4 不支持通过 FEL 恢复 Bootloader：请确认已安装兼容 Bootloader、RTS→RESET 接线与 UART 连接；原始握手/能力错误见上文"
);
```

S3 路径不变。S4 在握手失败或能力不足时不得枚举 USB，也不得读取或写入 SPI NOR。

- [ ] **Step 5: 运行 S4 和现有 workflow 回归**

Run: `cargo test -p luatos-flash f101::workflow -- --nocapture`

Expected: S4 新测试和现有 S3 测试全部通过，现有 app → script → res 顺序断言不变。

### Task 3: 在同一 UART 会话实现 RTS 复位

**Files:**
- Modify: `crates/luatos-flash/src/f101/uart.rs`
- Modify: `crates/luatos-flash/src/f101/workflow.rs`

- [ ] **Step 1: 写 RTS 顺序和复位来源的失败测试**

在 workflow 测试的 `FakeLoader` 事件日志中记录 `rts@<session>`，并增加：

```rust
#[test]
fn rts_reset_precedes_every_hello_and_reports_final_rts() {
    let fixture = Fixture::new();
    let mut archive = fixture.archive();
    let mut backend = FakeBackend::new(vec![LoaderScript::uart(NO_RESET_CAPABILITIES)]);
    let (progress, _log) = progress_log();
    let cancel = backend.cancel();
    let mut options = options(None);
    options.rts_reset = Some(Duration::from_millis(100));
    let report = execute(&mut backend, F101Request::Run { script_overlay: None }, &fixture.package, &mut archive, &options, &progress, cancel).unwrap();
    let state = backend.log.borrow();
    let position = |needle: &str| state.events.iter().position(|event| event == needle).unwrap_or_else(|| panic!("缺少 {needle}"));
    for session in 1..=3 {
        assert!(position(&format!("rts@{session}")) < position(&format!("hello@{session}")));
    }
    assert_eq!(report.boot.unwrap().reset, ResetSource::Rts);
    assert_eq!(state.events.iter().filter(|event| event.starts_with("rts@")).count(), 4);
}

#[test]
fn s4_rts_reset_precedes_both_loader_hellos() {
    let fixture = Fixture::s4();
    let mut archive = fixture.archive();
    let mut backend = FakeBackend::new(vec![LoaderScript::uart(CAP_PARTITION)]);
    let (progress, _log) = progress_log();
    let cancel = backend.cancel();
    let mut options = options(None);
    options.rts_reset = Some(Duration::from_millis(100));
    execute(&mut backend, F101Request::Run { script_overlay: None }, &fixture.package, &mut archive, &options, &progress, cancel).unwrap();
    let state = backend.log.borrow();
    let position = |needle: &str| state.events.iter().position(|event| event == needle).unwrap_or_else(|| panic!("缺少 {needle}"));
    for session in 1..=2 {
        assert!(position(&format!("rts@{session}")) < position(&format!("hello@{session}")));
    }
}
```

两个用例的 fake HELLO 都不含 `CAP_DEVICE_CONTROL`，最终验证因此走 RTS；S3 用例的三个入口加最终启动复位共四次 RTS，S4 用例的两个入口各一次。

- [ ] **Step 2: 运行 RTS 测试并确认失败**

Run: `cargo test -p luatos-flash rts_reset -- --nocapture`

Expected: 编译失败，因 `F101Options::rts_reset`、`ResetSource::Rts` 和 loader RTS 方法尚不存在。

- [ ] **Step 3: 在 UART 传输层加入 RTS 脉冲**

在 `UartLink` 增加默认拒绝方法，避免无关 fake 被迫实现硬件能力：

```rust
fn rts_reset(&mut self, _pulse: Duration) -> Result<()> {
    bail!("当前 F101 UART 链路不支持 RTS 复位")
}
```

在 `UartLink for SerialLink` 实现：

```rust
fn rts_reset(&mut self, pulse: Duration) -> Result<()> {
    self.port.write_request_to_send(true).context("拉高 F101 RTS 以触发 RESET 失败")?;
    std::thread::sleep(pulse);
    self.port.write_request_to_send(false).context("拉低 F101 RTS 以释放 RESET 失败")?;
    Ok(())
}
```

在 `UartLoader<L>` 增加：

```rust
pub fn rts_reset(&mut self, pulse: Duration) -> Result<()> {
    self.link.set_baud(DEFAULT_BAUD)?;
    self.baud = DEFAULT_BAUD;
    self.link.rts_reset(pulse)
}
```

这样最终启动日志恢复为 115200，且 RTS 在现有句柄上脉冲，不重新打开 COM 口。

- [ ] **Step 4: 把 RTS 接入工作流配置与状态机**

在 `F101Options` 和 `F101Config` 增加：

```rust
pub rts_reset: Option<Duration>,
```

默认 `None`。校验增加：

```rust
ensure!(control_port.is_none() || self.rts_reset.is_none(), "F101 的 --rts-reset 与 --control-port 不能同时使用");
ensure!(self.rts_reset.is_none_or(|pulse| !pulse.is_zero()), "F101 RTS 复位脉宽必须大于 0 ms");
```

在 `LoaderSession` 增加同名 `rts_reset` 方法，生产实现转发 `UartLoader::rts_reset`。测试 `options` 的 struct 字面量补 `rts_reset: None`，`FakeLoader` 实现：

```rust
fn rts_reset(&mut self, _pulse: Duration) -> Result<()> {
    self.check_session()?;
    let mut log = self.log.borrow_mut();
    log.committed = false;
    log.events.push(format!("rts@{}", self.session_id));
    Ok(())
}
```

将 `enter_uart_mode` 改为接收 `loader: &mut dyn LoaderSession`，优先执行：

```rust
if let Some(pulse) = self.config.rts_reset {
    self.emit(0.0, &format!("RTS 复位到 UART：RTS 高 {} ms 后拉低", pulse.as_millis()));
    return loader.rts_reset(pulse).context("F101 RTS 复位失败");
}
```

首次 `connect_uart` 和 `reenter_loader` 都在 `open_loader` 后、`handshake` 前调用它。`ResetSource` 增加 `Rts`。`verify_boot` 在无设备 RESET 时按 RTS → 控制器 → 人工的顺序选择，RTS 分支调用 `loader.rts_reset(pulse)` 并记录 `ResetSource::Rts`。

- [ ] **Step 5: 运行 UART 与 workflow 全部回归**

Run: `cargo test -p luatos-flash f101 -- --nocapture`

Expected: RTS 顺序、最终复位来源、S3/S4 计划和既有软件 RESET/automatic 回退测试全部通过。

### Task 4: 接通 CLI 参数和报告

**Files:**
- Modify: `crates/luatos-cli/src/reset_args.rs`
- Modify: `crates/luatos-cli/src/cmd_flash.rs`

- [ ] **Step 1: 写参数映射和硬件前校验测试**

在 `reset_args.rs` 测试增加：

```rust
#[test]
fn f101_rts_reset_reaches_options() {
    let cmd = parse(&["--rts-reset", "--rts-reset-ms", "250"]).unwrap();
    let options = cmd.reset.f101_options("COM38");
    assert_eq!(options.rts_reset, Some(std::time::Duration::from_millis(250)));
    assert!(options.validate().is_ok());
}

#[test]
fn f101_rts_and_controller_are_rejected_before_hardware() {
    let cmd = parse(&["--rts-reset", "--control-port", "COM15"]).unwrap();
    let error = cmd.reset.f101_options("COM38").validate().unwrap_err();
    assert!(format!("{error:#}").contains("不能同时使用"));
}
```

在 `cmd_flash.rs` 将既有“F101 拒绝 RTS”测试改成：带真实 S4 包和无效串口时，错误应走到 `打开 F101 目标串口`，而不是 `F101 不支持 --rts-reset`。

- [ ] **Step 2: 运行 CLI 定向测试并确认失败**

Run: `cargo test -p luatos-cli f101_rts -- --nocapture`

Expected: 当前 options 没有 RTS 字段或 CLI 仍提前拒绝。

- [ ] **Step 3: 实现参数映射、移除 UART 拒绝并输出 RTS 来源**

`ResetArgs::f101_options` 构造时增加：

```rust
rts_reset: self.rts_reset.then(|| std::time::Duration::from_millis(self.rts_reset_ms)),
```

删除 `f101_prepare` 和 `f101_flash_partition` 中对 `f101_reject_rts_reset` 的调用；`flash bootloader` 可继续拒绝 RTS，因为它不能代替 FEL 控制。更新 `ResetArgs` 注释，说明 RTS 可用于 F101 UART，控制口仍用于 EN/FEL。

`f101_emit_report` 增加：

```rust
ResetSource::Rts => "目标串口 RTS",
```

`verify_boot` 的进度文本同样加入 RTS 对应文案。

- [ ] **Step 4: 运行 CLI F101 回归**

Run: `cargo test -p luatos-cli f101 -- --nocapture`

Expected: RTS 参数进入工作流，S4 不再被参数层拒绝，S3 既有测试保持通过。

### Task 5: 更新能力文档

**Files:**
- Modify: `README.md`
- Modify: `CHANGELOG.md`
- Modify: `CLAUDE.md`
- Modify: `docs/f101-flash-protocol.md`
- Modify: `docs/luatos-cli-usage.md`
- Modify: `docs/models/f101s3.md`

- [ ] **Step 1: 更新支持范围和示例**

README 支持表加入 F101S4 UART 刷机，快速开始增加：

```bash
luatos-cli flash run --soc LuatOS-SoC_V1001_F101S4_101.soc --port COM38 --rts-reset
```

明确 S4 当前不写 res、不支持 `flash bootloader`/FEL 自动恢复；RTS 只接 RESET，DTR 不需要，RTS 也不能让设备进入 FEL。CHANGELOG 新增条目，CLAUDE 的芯片范围和 F101 描述同步。

- [ ] **Step 2: 更新协议和型号文档**

在协议文档记录 S4 format、三分区镜像要求、S4 只要求 CAP_PARTITION、所有 FEL 入口拒绝，以及“打开串口 → RTS 高 → 延时 → RTS 低 → HELLO”的时序。删除“当前不支持 F101S4”和“F101 一律不支持 --rts-reset”的旧描述，保留 S3 控制器与人工操作流程。

- [ ] **Step 3: 检查文档不再自相矛盾**

Run: `git diff --check`

Expected: 无空白错误。人工搜索 `不支持 F101S4` 与 `F101 不支持 --rts-reset`，剩余的只能是不能再成立的旧测试名/历史说明；现行能力文档必须全部改成新边界。

### Task 6: 全量验证与 COM38 真机验收

**Files:**
- Verify: 上述全部源码和文档
- Hardware: `D:\github\luatos-sdk-f101s3\soc_types\F101S4\101\LuatOS-SoC_V1001_F101S4_101.soc`
- Hardware: COM38，RTS→RESET，DTR 不接，兼容 Bootloader 已安装

- [x] **Step 1: 运行标准静态检查、测试和发布构建**

Run: `cargo fmt --all -- --check`

Expected: PASS；若格式不符，先运行 `cargo fmt --all`，再复查实际 diff。

Run: `cargo clippy --workspace -- -D warnings`

Expected: PASS，零 warning。

Run: `cargo test --workspace`

Expected: PASS；不忽略、不跳过失败测试。

Run: `cargo build --release -p luatos-cli`

Expected: PASS，生成当前源码对应的 `target/release/luatos-cli.exe`。

结果（2026-12-01）：fmt 与 release 构建通过，`cargo test --workspace` 807 passed / 0 failed。标准 clippy 仍只被未改动的 `crates/luatos-flash/src/esp32/layout.rs:250`（`chunks_exact_to_as_chunks`）阻塞；放行该单条 lint 后其余检查通过，**不记为标准 clippy 全绿**。

- [x] **Step 2: 用发布二进制复核 S4 包**

Run: `./target/release/luatos-cli.exe soc info 'D:\github\luatos-sdk-f101s3\soc_types\F101S4\101\LuatOS-SoC_V1001_F101S4_101.soc'`

Expected: S4 format、source_id、7 分区、3 镜像均正确。

- [x] **Step 3: 在 COM38 执行完整真机刷写**

先确认其他串口工具已关闭，然后运行：

```bash
./target/release/luatos-cli.exe flash run \
  --soc 'D:\github\luatos-sdk-f101s3\soc_types\F101S4\101\LuatOS-SoC_V1001_F101S4_101.soc' \
  --port COM38 --rts-reset --rts-reset-ms 100 --baud 115200 --tail-log-secs 10
```

Expected: 首次及第二次会话都在 RTS 后 HELLO 成功；只写 app/script；两者 COMMIT 和设备读回通过；没有 FEL 或 Bootloader 写入；捕获 source_id 为 `a2fa9b8030b173871fe3b8523a295cc87b31275c9a9dba2e525e61e65e5920dc` 的启动行与独立就绪标记——当前 SDK 应用为 `F101_CSDK_BOOT ... source=` + `F101_CSDK_READY`，旧 S3 固件为 `F101_BOOT ... source=` + `F101_UART_READY`，工具两代都接受，任一组合都算通过；`F101_CSDK_BOOT` 本身不能当就绪标记。

结果（2026-12-01）：通过。只写 app/script（app 2496960 字节 crc32=0x1B721F19、script 38480 字节 crc32=0xFC9368DC，均 deflate、COMMIT 与设备读回通过），Bootloader 未改动、无 FEL；两次加载器入口 RTS 100 ms 成功，最终复位来源为设备 `RESET`（不是 RTS），报告 `rts_reset_ms=100`；工作流捕获匹配 `source_id` 的 `F101_CSDK_BOOT` 与 `F101_CSDK_READY`。初始包应用控制台在 UART4（PE2/PE3），用户重建同口固件后反汇编确认改用 UART1（PB0/PB1）。现场有 `LittleFS mount failed (-84), preserved` 警告，文件系统未验证。

- [x] **Step 4: 失败时保留证据并定位，不改判成功**

若 RTS 后无 HELLO，记录实际串口输出，依次核对 COM38 占用、TX/RX/GND、RTS 有效电平和 Bootloader 版本；不得去掉启动验证后宣称通过。若 app 已 COMMIT 而 script 失败，报告已写分区和未写分区，不重复擦除无关区域。

结果：本次两次 RTS 入口与两次 COMMIT 均一次成功，未触发失败分支。

- [ ] **Step 5: 检查工作区并汇总**

Run: `git status --short`

Expected: 只保留本任务源码/文档修改和原有未跟踪目录；删除本次测试产生且不需要的日志/临时文件。最终分别列出自动化测试结果、app/script 设备读回结果、启动标记结果，以及仍未实现的 S4 FEL/PSRAM 范围。

状态：未完成，等待最终审查后再勾选。
