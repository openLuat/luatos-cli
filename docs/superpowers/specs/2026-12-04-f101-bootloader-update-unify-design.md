# F101 S3/S4 统一刷机与 Bootloader 双通道更新设计

## 背景与目标

SDK 的 101 分区表在 2026-12-04 改为六段（`bootloader`/`app`/`script`/`upgrade`/`littlefs`/`kv`）：`littlefs` 从 `0xC20000` 到 `0xFEFFFF`（3904 KiB），`kv` 挪到 NOR 末尾 `0xFF0000`（64 KiB），`reserved` 取消。`soc_types/F101S3|F101S4/101/*.soc` 已按新表重打。

设备上已装的加载器按它自己编译时的 `f101_partition_config.h` 上报 `PARTINFO`。老设备仍报 `kv=0xE70000`、`littlefs=0xE80000`，与新包不符。当前 `luatos-cli` 的行为有三个问题：

- 几何不符只在该分区被写/擦时才报错；`flash run` 只写 app/script（几何未变），会「成功」刷入新固件，而新固件按新布局挂载 littlefs/kv，读到的是旧数据或保留区内容。
- 报错文案只说几何不一致，不提示更新加载器。
- S4 在 `flash_bootloader`、`Plan::BootloaderOnly`、`connect_uart`、`update_bootloader_via_fel` 与 CLI 层被单独拒绝走 FEL，与 S3 行为不一致。

目标：

1. S3 与 S4 的刷机逻辑完全一致，不再有任何 S4 专用分支。
2. 检测到需要更新 Bootloader 时，先尝试 UART 维护写；不成功就找 FEL 设备；没有 FEL 设备就尝试进入 FEL 模式，然后刷 Bootloader。
3. 握手后一次性全量比对 `PARTINFO` 与包内 `partitions.json`，把布局不符纳入「需要更新」的触发条件。

## 方案选择

采用「抽出独立的 Bootloader 更新器」：新增 `crates/luatos-flash/src/f101/bootloader.rs`，把判定、失败分类与更新编排关进一个边界清晰、可单测的模块，`Session` 只负责握手后调用它并记录证据。

不采用就地扩展 `Session`：`workflow.rs` 已有 3764 行，把握手/比对/维护写/FEL 探测/进入 FEL/回连继续堆进去会让状态机难以测试。不采用把两条通道抽象成对等 `BootloaderChannel` trait：目前只有两条固定顺序的通道，抽象层级过度。

## 模块边界

`crates/luatos-flash/src/f101/bootloader.rs` 只包含三样东西：

1. `assess(package, hello, partinfo, required) -> Option<UpdateTrigger>`：纯函数，无硬件。
2. `classify(error) -> Fallback`：纯函数，区分主机侧与设备侧失败。
3. `update(session, trigger, image) -> Result<UpdateOutcome>`：编排，固定顺序 UART → FEL 探测 → 进入 FEL → 写 → 回连。

`update` 直接借用 `Session` 的 `pub(crate)` 方法（`open_loader`、`enter_uart_mode`、`handshake`、`reenter_loader`、FEL 写入与 `release_controller`），不新增 trait 间接层；现有 `FakeBackend` + `LoaderScript` 夹具即可驱动。

`Session` 侧改动只有三处：握手成功后调用 `assess`；需要更新时调用 `update`；把结果写进 `F101Report`。

## 需要更新的判定

`UpdateTrigger` 三类：

- `NoLoader`：握手窗口内没有任何加载器应答。
- `MissingCapabilities`：加载器缺少本次操作所需的能力位。
- `LayoutMismatch`：全量比对 `PARTINFO` 与包内 `partitions.json` 后，任一分区的 offset/size 不符，或包内分区在 `PARTINFO` 中缺项（含 `PARTINFO` 条目数不足）。

比对在握手成功后、任何写入之前一次性完成，覆盖包内全部分区，而不是只比本次要写的分区。这样 `flash run` 也能发现 kv/littlefs 布局已旧。比对结果为空表示不需要更新。

设备 `PARTINFO` 里多出的、包内没有的条目不算不符（加载器可以暴露本工具不使用的分区）。只有包内分区缺项或几何不符才算 `LayoutMismatch`。

## 授权

`F101Options` 增加 `update_bootloader: bool`，CLI 开关 `--update-bootloader`，语义是「仅授权」：

- 检测到触发且未授权：报错停下，错误信息列出触发原因并提示加 `--update-bootloader`（或改用 `flash bootloader`）。不碰硬件。
- 检测到触发且已授权：进入更新流程。
- 未检测到触发：无论如何都不动 Bootloader。

`--update-bootloader` 作用于 `flash run`、`flash script`、`flash-fs`、`clear-fs`、`clear-kv`。

## 更新流程

触发为 `NoLoader` 时没有可用的 UART 会话，跳过第 1 步，直接从第 2 步开始。`MissingCapabilities` 与 `LayoutMismatch` 都从第 1 步开始。

### 第 1 步 · UART 维护写

`uart.rs` 新增 `UartLoader::write_bootloader_maintenance`，与 `write_partition_inner` 并列。

主机侧前置检查，任一不过立即 `Abort`（不碰硬件）：

- 镜像非空；
- 包内 `bootloader` 镜像的 bytes 与 SHA-256 核对（复用 `verify_package_image`）；
- 镜像不超 `bootloader` 分区容量；
- `egon_image_valid()` 通过（复用 `mod.rs` 现有实现，与设备侧 `boot_image_valid` 逐条对齐）。

设备侧要求：`hello` 具备 `CAP_MAINTENANCE`；`PARTINFO` 的 bootloader 条目带 `PARTITION_FLAG_MAINTENANCE`。缺能力或缺标志归类为设备侧失败，降级 FEL。

命令顺序：`MAINTAIN(4)` → `BEGIN`（20 字节：size / crc32 / packed_size / codec / id=4）→ `DATA` → `COMMIT`。`COMMIT` 不自动重发，等设备整区读回核对。编码沿用 `choose_payload`（设备支持且更小时才 deflate）。

### 第 2 步 · 找 FEL 设备

`backend.fel_present()` 探测。已存在 FEL 设备时直接使用，不再执行进入 FEL 的复位序列。

### 第 3 步 · 进入 FEL 模式

探测不到时进入。有控制器走 `controller.enter_fel(CH EN / CH FEL 序列 + 轮询 1F3A:EFE8)`；无控制器打印人工提示并 `wait_manual_fel` 轮询。探测错误沿用现有分类：可重试的继续等，fatal 立即冒泡。

### 第 4 步 · 写 Bootloader

沿用现有 `flash_bootloader()`：擦除 → 写入 → 整包读回 SHA-256。S3/S4 同一份实现。

### 第 5 步 · 松开 FEL 并回连

`release_controller()`（FEL 触点会短路 NOR 片选，必须松开）→ `reenter_loader()`（真正复位 → 重新握手 → 重新 `assess`）。

回连后的判定分两种：

- **握手失败**（设备可能已无法从 NOR 启动）：按设备侧失败处理，降级到第 2 步用 FEL 重写。
- **握手成功但 `assess` 仍不一致**（能力仍缺或几何仍不符）：**报错停下，不再二次写 Bootloader**——来回擦写只会增加变砖概率，这种情况交给人处理。

更新成功后继续原操作（写 app/script、擦除分区等），后续写入前仍按全量比对结果确认几何一致。

## 失败分类与降级边界

`classify()` 判定为 `Abort`（主机侧）：

- 包内 bytes/SHA-256 不符；
- eGON 结构非法；
- 镜像超分区容量或为空。

`classify()` 判定为 `Fel`（设备侧与通信）：
- 缺 `CAP_MAINTENANCE` 或 bootloader 条目缺 `PARTITION_FLAG_MAINTENANCE`；
- `MAINTAIN` 被拒；
- `BEGIN` 返回 UNSUPPORTED / BAD_IMAGE；
- `DATA` 超时或断线；
- `COMMIT` 失败或超时（此时可能已擦写一半，必须靠 FEL 恢复）；
- 回连握手失败。

两条通道都失败时，错误信息必须写明「设备可能已无法从 NOR 启动，需要按住 FEL 上电」。

## S3/S4 统一

删除全部 S4 专用分支与 `S4_NO_FEL_RECOVERY` 常量：

- `crates/luatos-flash/src/f101/mod.rs` 中 `flash_bootloader` 的 `is_s4()` 拒绝；
- `crates/luatos-flash/src/f101/workflow.rs` 中 `Plan::BootloaderOnly`、`connect_uart`、`update_bootloader_via_fel` 的 S4 分支；
- `crates/luatos-cli/src/cmd_flash.rs` 中 `cmd_flash_bootloader` 的 S4 检查与 `--rts-reset` 拒绝。

`F101Package::is_s4()` 保留：`soc info` 显示型号、PSRAM 字段仍使用它，但刷机路径不再据此分支。

`flash bootloader` 子命令统一走同一个 `bootloader::update()`：打开目标串口先试 UART 维护写，失败降级 FEL。该命令本身就是显式更新，不需要 `--update-bootloader`。

## 报告

`F101Report` 增加 `bootloader_update: Option<BootloaderUpdateRecord>`，字段为 `trigger`、`channel`（`Uart` / `Fel`）、`readback_verified`。现有 `bootloader_updated` 与 `fel` 字段保留以兼容 JSON 输出。文本报告增加一行「Bootloader: 经 UART 维护写更新 / 经 FEL 更新 / 未改动（原因）」。

## 文档

- `docs/f101-flash-protocol.md`：Bootloader 更新双通道、S4 不再特殊、`PARTINFO` 全量比对。
- `docs/models/f101s3.md`（及 S4 相关文档）：同步分区表与更新流程。
- `CHANGELOG.md`：记一条。

同时修掉本次分区表变动暴露的既有问题：

- `crates/luatos-soc/src/f101.rs` 的 `real_f101s3_soc_loads_and_validates` / `real_f101s4_soc_loads_and_validates` 断言改为新布局（6 分区、`fs_addr=0xC20000`、`nvm_addr=0xFF0000`、kv/littlefs 偏移）。
- `luatos-soc` 与 `luatos-flash` 的夹具分区表统一到新布局。
- 文档中的旧分区表（`reserved` / kv `0xE70000` / littlefs `0xE80000`）。

## 测试

纯函数单测：

- `assess` 的三种触发与无触发；
- 全量比对：一致、偏移不符、缺项、条目数不足；
- `classify`：主机侧 `Abort` 与设备侧 `Fel`。

`uart.rs`：

- Bootloader 维护写：`MAINTAIN` 先于 `BEGIN`、`BEGIN` 带 id=4；
- 缺 `CAP_MAINTENANCE` 被拒；
- eGON 非法被拒；
- 包内 SHA 不符被拒。

`workflow.rs`（`FakeBackend` + `LoaderScript`）：

- UART 维护写成功；
- UART 失败 + FEL 已存在 → FEL 写 → 回连；
- UART 失败 + 无 FEL → 进入 FEL → 写 → 回连；
- UART 写完但回连握手失败 → 降级 FEL 重写；
- 回连成功但 `assess` 仍不一致 → 报错停下，不再写 Bootloader；
- 未授权时报错且不碰硬件；
- 主机侧校验失败不降级；
- 回连后仍不一致报错停下；
- S3 与 S4 用同一套脚本断言。

## 验收

- `cargo test -p luatos-soc`、`cargo test -p luatos-flash` 全绿（含两个真实 `.soc` 测试）。
- `cargo clippy` 无新增告警。
- 真机：老布局设备 + 新 `.soc` 执行 `flash run --update-bootloader`，能观察到 UART 维护写（或降级 FEL）后回连、几何一致、app/script 写入并启动。
