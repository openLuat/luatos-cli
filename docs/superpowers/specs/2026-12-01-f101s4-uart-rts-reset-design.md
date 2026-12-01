# F101S4 UART 下载与 RTS 复位设计

## 2026-12-01 修订：启动标记兼容（最新，覆盖全文相关表述）

当前 SDK 的 `projects/luatos/main.c` 在 `main` 开头输出 `F101_CSDK_BOOT board=<board> model=<model> source=<source_id>`，Lua 启动成功后输出 `F101_CSDK_READY`；本文原先只写 `F101_BOOT` / `F101_UART_READY`。工具现在同时接受两代标记：

- 当前应用：`F101_CSDK_BOOT ... source=<source_id>` + `F101_CSDK_READY`。
- 旧 S3 固件：`F101_BOOT ... source=<source_id>` + `F101_UART_READY`。

判定强度不变：`source=` 仍必须与包内 `source_id` 完全一致，`starting at`、HELLO、COMMIT 等日志不能替代启动行；就绪标记必须是独立精确标记，`F101_CSDK_BOOT` 不算 ready。后文凡出现旧标记名处，均按本节理解为「两代标记同时接受」。标记兼容已在 2026-12-01 的 F101S4 真机验收中实测（见文末最终验收结果）；S3 未做本轮回归。

## 背景与目标

本设计开始时，F101 实现只接受 F101S3 的 `f101s3-partitioned-soc-v1` 包，并明确拒绝 `--rts-reset`。F101S4 的 101 包使用 `f101s4-partitioned-soc-v1`，包含 bootloader、app、script 三个镜像，没有 res 镜像。目标设备已在 COM38 接入兼容 Bootloader，RTS 连接 RESET，DTR 未连接。

本次目标是让 `luatos-cli flash run` 能通过 COM38 完整写入 F101S4 的 app 和 script 分区，在每个分区提交后自动用 RTS 重新进入加载器，并最终核对设备读回和启动标记。S4 的 USB FEL、PSRAM 初始化及 Bootloader 烧录不在本次范围内。

## 2026-12-01 用户修订（覆盖本文原设计）

用户确认：S3/S4 的 Bootloader 是同一份代码，当前 SDK 的 S3 与 S4 101 包都没有 `res`。因此本文原设计中「S3 行为保持不变、完整 run 仍写 app → script → res 并要求维护能力」被撤销，统一改为：

- S3/S4 的完整 `flash run` 都只写 app → script，只要求 `PARTITION`，不要求 `MAINTENANCE`。
- 当前 SDK 的三镜像 S3 包可直接 Run；旧版 S3 包的 `res` 仍可解析，但 Run 忽略。
- 只有显式写 `res` 才要求维护能力；`flash flash-res` 仍不支持。
- S3 的 FEL 修 Bootloader 路径、S4 禁止 FEL 的边界不变。

后文凡与本节冲突的「S3 保持旧行为」表述，以本节为准；实施计划已在顶部加同样的修订说明。

## 方案选择

采用现有 F101 工作流的型号感知扩展。RTS 脉冲在已打开的目标串口上产生，避免额外开关串口造成早期 HELLO 或启动日志丢失。

不采用仅在包解析层增加别名、由外部脚本复位的方式，因为完整刷机需要多次分区重连，外部复位会割裂状态机并增加漏帧风险。本次也不实现 S4 FEL 和 32 MiB PSRAM 初始化，因为设备已有 Bootloader，且这部分需要独立的硬件验证和更大的实现范围。

## 元数据与型号边界

在 `crates/luatos-soc/src/chip.rs` 将 `f101s4` 归一化为 `ChipFamily::F101`。在 `crates/luatos-soc/src/f101.rs` 同时接受 S3 和 S4 的 format，并提供明确的型号判断，供刷机计划与 FEL 边界使用。

按 2026-12-01 修订，S3/S4 的完整刷机统一要求 bootloader/app/script，写入顺序都是 app → script，只要求分区读写能力；不再要求维护写能力。旧版 S3 包里的 res 可解析但不参与 Run；显式写 res 时另行要求维护能力。bootloader 镜像仍参与包完整性校验，S3 可在需要时经 FEL 更新，S4 不会写入设备。分区偏移、容量和镜像 SHA-256 继续完全取自包内元数据。

`soc info` 应按实际型号展示 S3 或 S4，不再把 S4 当作 legacy 包解析。

## RTS 复位与工作流

`ResetArgs` 将 `rts_reset` 和 `rts_reset_ms` 传入 `F101Options`。F101 不再统一拒绝 `--rts-reset`。

每次建立或重新建立 UART 加载器会话时，顺序固定为：

1. 打开目标串口，设置 115200、8N1、无流控，DTR 保持未连接且不用于控制。
2. 若启用 RTS 复位，在同一个串口句柄上设置 RTS 高电平，等待指定的毫秒数，再设置 RTS 低电平释放 RESET。
3. 立即开始 HELLO 握手；握手窗口覆盖设备启动时间，不额外依赖 `boot_wait_ms`。
4. 握手成功后按现有逻辑复核能力并切速。

该顺序同时用于首次连接和每个分区 COMMIT 后的重连。RTS 与外部控制器是互斥的复位方式，同时指定时在访问硬件前报错。未启用 RTS 且没有控制器时，保留原有人工复位提示。

启动验证仍优先使用加载器的设备 RESET 能力。若缺少该能力且启用了 RTS，则在同一串口句柄上发出 RTS 脉冲，并将报告的复位来源记录为 RTS；COMMIT 后 RESET 未成功而设备自动启动时，仍记录为 automatic，不伪称 RTS 或设备复位成功。

## S4 的 FEL 禁止路径

S4 的 `flash bootloader` 在任何 USB 或串口硬件访问前明确报不支持。

S4 的 UART 握手失败、协议不兼容或能力不足时直接返回原始原因，不进入 FEL 修 Bootloader。这样可避免把尚未实现 PSRAM 初始化的 S4 FEL 路径当作恢复手段，也不会在恢复流程中改写 Bootloader。

S3 的 UART 优先、必要时 FEL 修 Bootloader 行为保持不变。

## 错误处理与报告

包 format、芯片名、分区几何、镜像大小或 SHA-256 不合法时，在硬件访问前失败。

RTS 设置或释放失败时中止当前操作，不继续写入后续分区。报告新增 RTS 复位来源，文本与 JSON/JSONL 使用同一份记录。S3/S4 的成功报告都只包含实际写入的 app 和 script，不虚构 res 写入或 Bootloader 更新。

启动证据仍只接受匹配包内 `source_id` 的 `F101_BOOT source=<source_id>` 与 `F101_UART_READY`。HELLO、COMMIT、RTS 电平设置成功均不能替代启动证据。

## 测试与验收

先以测试驱动方式补充以下无硬件测试：

- F101S4 芯片别名、format 和真实 S4 包解析，保持 S3 回归通过。
- S3/S4 完整刷机计划都只写 app/script，且只要求分区能力；旧版 S3 包的 res 不参与。
- S4 的 Bootloader 入口和 FEL 回退在硬件访问前拒绝。
- RTS 参数传递、RTS 与控制器互斥、首次连接及分区重连的 RTS/HELLO 顺序。
- 缺少设备 RESET 能力时使用 RTS，并输出正确复位来源。

随后运行 `cargo test --workspace`、`cargo clippy --workspace -- -D warnings`、`cargo fmt --all -- --check` 和 `cargo build --release -p luatos-cli`。

真机使用指定 S4 `.soc`、COM38 和 `--rts-reset` 执行完整 `flash run`。验收必须同时取得：app/script 的 COMMIT 与设备读回通过、匹配 `source_id`（本次为 `a2fa9b8030b173871fe3b8523a295cc87b31275c9a9dba2e525e61e65e5920dc`）的启动行、以及独立就绪标记——当前 SDK 应用为 `F101_CSDK_BOOT ... source=` + `F101_CSDK_READY`，旧 S3 固件为 `F101_BOOT ... source=` + `F101_UART_READY`。最后短开日志确认启动后仍有输出。任何一项缺失都不得报告真机测试通过。

同步更新 README、CHANGELOG、F101 协议与型号文档，明确 S4 仅支持 UART 分区下载，RTS 只连接 RESET，不代表支持自动进入 FEL。

## 2026-12-01 最终验收结果（F101S4，COM38）

真机验收已通过（详细证据见 `docs/f101-flash-protocol.md` 9.5 与 `docs/models/f101s3.md`）：

- 初始包应用控制台在 UART4（PE2/PE3），COM38 只能看到 Bootloader 跳转；用户选择重建同口固件，重建后的 F101S4 101 包经反汇编确认应用改用 UART1（PB0/PB1）。
- 最终包 `LuatOS-SoC_V1001_F101S4_101.soc`（`source_id=a2fa9b8030b173871fe3b8523a295cc87b31275c9a9dba2e525e61e65e5920dc`），`flash run --port COM38 --rts-reset --rts-reset-ms 100 --baud 115200 --tail-log-secs 10` 只写 app/script（app 2496960 字节 crc32=0x1B721F19、script 38480 字节 crc32=0xFC9368DC，均 deflate、`COMMIT` 与设备读回通过），Bootloader 未改动、无 FEL。
- 两次加载器入口 RTS 100 ms 成功；最终复位来源为设备 `RESET`（不是 RTS），`rts_reset_ms=100`；捕获匹配 `source_id` 的 `F101_CSDK_BOOT`/`F101_CSDK_READY`，独立同句柄 RTS 复位后 15 秒抓取还看到 32 MiB PSRAM 初始化与 `F101_CSDK_LUA_LOG hello from Lua`。
- 现场 `LittleFS mount failed (-84), preserved` 警告、`/main.lua` 无挂载匹配；文件系统未验证，本次不修。
- 仅 S4 真机，S3 未做本轮回归；`cargo test --workspace` 807 passed / 0 failed，fmt 与 release 构建通过，标准 clippy 仅被既有 `crates/luatos-flash/src/esp32/layout.rs:250` 阻塞（放行该单条 lint 后其余通过）。
