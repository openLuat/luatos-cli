# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

## [1.13.0] - 2026-12-15

### 新增

#### F101S3 / F101S4 FOTA

- `fota build` 新增 F101 OTA2 升级包（与设备端 OTA2 格式一致）：默认打包 `app`，归档内带 `script.bin` 时一起打包；`--script-only` 只打脚本，要求固件包内含脚本镜像，否则明确报错。
- 打包前按设备端规则校验 `app.img` 的 FARD v2 头、UFW1/UOK1 提交记录、负载/头 CRC、PSRAM 型号字段与 app 分区容量；整包长度按 `partitions.json` 的 `upgrade.size - erase_size` 限制。条目名只允许 `app`/`script`/`kv`/`littlefs`。
- F101 不支持差分 FOTA：`--old` 只打印警告并忽略。实现位于 `luatos-soc/src/f101_ota.rs`，产物默认 `f101_fota.bin` / `f101_script_fota.bin`。

#### Air8101 备份

- Air8101 的 `flash dump --baud` 可指定读回波特率；Windows CH340 默认保持 115200，显式提速仍使用最多 255 字节的小包。备份在确认切速后才开始读取，并保留 Flash 写保护。

#### ESP32-C3 / ESP32-S3 烧录

- ESP32-C3 和 ESP32-S3 支持 `flash run`、`flash script` 和 `flash test`。直接读取 `luatos-soc-esp32` 生成的 `.soc`，可烧录包内镜像、用 Lua 目录覆盖脚本，或单独写入现成的 LuaDB 镜像。
- 两款芯片使用原生 Rust ROM 下载协议，支持 UART 桥接和内置 USB Serial/JTAG。烧录前校验包内布局与目标芯片，写入后比对设备端 MD5，单独更新脚本时先校验板上分区表。 [ESP32 烧录使用方法](docs/esp32-flash-protocol.md)

#### 日志口 IP 抓包

- Air1601/Air1602/Air1603/Air1604 与 Air8101 的 `cmd=21` IP 记录统一分流；BK 文本/A5 混流不会把二进制帧打印成乱码。
- `log view`、`log view-binary`、`log record` 收到首条合法 IP 记录后自动生成 PCAPNG，按网卡保存接口、RX/TX、原长/截取长和设备时间映射，单文件 200 MiB 轮转。
- 新增 `--no-pcap` 与 `--pcap-dir <目录>`；`trun` 和刷机后续接只分流，不自动建文件。详见 `docs/netdrv-ip-capture.md`。

#### F101S3（101 分区固件包）

- `luatos-flash` 新增 `f101` 模块：USB 原生 FEL（`1F3A:EFE8`，AWUC/AWUS 与 FEL 命令按 xfel v1.4.0 实现，MIT）+ 串口加载器（`00 | COBS(帧头+载荷+CRC32) | 00`），支持 deflate、115200/1M/2M/6M 波特率与设备整区读回。
- `flash run` 按「先 UART、需要时更新 Bootloader、随后全部走 UART」编排：握手失败、缺少本次操作必需的能力位、或设备 `PARTINFO` 与包内 `partitions.json` 不一致都会触发 Bootloader 更新（需要 `--update-bootloader` 授权，或改用显式 `flash bootloader`）；协议版本为 0 或高于 2 直接报错，不降级、不按 hash 猜版本。
- 分区职责固定：FEL 只写 `bootloader`；UART 写 `app`/`script`/`kv`/`littlefs`（`kv`/`littlefs` 支持独立擦除）；`bootloader` 只能走维护写（`MAINTAIN(4)`），`upgrade` 明确拒绝普通写，协议层的 `PARTITION_RES` 只在库 API 显式传镜像时可用。
- `BEGIN` 兼容三种长度：app 明文 8 字节、app deflate 16 字节、其它分区 20 字节（含分区 ID）；`COMMIT` 不重发，只有设备返回 `OK`（整区擦写并读回）才记为成功。
- `flash bootloader` 给 `--port` 时先走 UART 维护写、省略时只走 USB FEL；自带授权、接受 `--rts-reset`；`flash script`/`flash-fs`/`clear-fs`/`clear-kv` 接入同一套 workflow。
- 新增扁平参数 `--control-port`/`--en-channel`/`--fel-channel`/`--fel-device`：有控制器时 CH3 EN / CH4 FEL 全自动复位与进入 FEL，没有控制器时在同一条命令里给出人工操作提示并继续等待；用过的通道在成功与失败路径都会释放，释放未确认会显式报错。
- 启动证据只认启动行 `F101_BOOT`/`F101_CSDK_BOOT source=<source_id>` 与就绪证据：显式 `F101_UART_READY`/`F101_CSDK_READY`，或标准 `luat_main()` 打印的 `LuatOS@<型号>` 版本行（用户烧不含 CSDK 标记的自定义脚本时仍能核对）。`source_id` 从 `app.img` 的启动行提取，不写在包元数据里。`RESET` 应答、控制器 ACK、FEL 枚举与 `F101CTL HASHFW`（已停用）都不作为启动判据。`RESET` 失败时继续等待 `COMMIT` 后的自动启动标记，复位来源记为 `automatic`。
- **每个分区 `COMMIT` 成功后设备进入 `COMMITTED`**（除 `RESET` 外命令都 `BAD_SEQUENCE`，约 2 秒后自动启动），因此每次写下一个分区都会重新打开串口、复位、重新握手与切速；Bootloader 镜像还要通过宿主端 eGON 结构校验（长度/对齐/magic/长度字段/`JAL` 目标/BROM 校验和）才会进 USB。
- `.soc` 按 SDK 的标准打包格式解析：`info.json` 用各型号共用的字段（`chip`/`rom`/`script`/`download`/`fs`/`fota`/`user`），F101 的 NOR 布局在包内 `partitions.json`（`firmware_type=101`、`flash_size`/`erase_size`/`psram`/`partitions`）。镜像包含 `bootloader.bin`、`rom.file` 与旧包可选的 `script.file`，字节数与 SHA-256 在加载时按归档内容现算并在写前复核；`soc info` 打印分区与镜像表，`soc unpack` 可直接解包。旧版把分区/镜像清单内嵌在 `info.json` 的 F101 包会在解析时给出明确的重新打包提示。
- 新增 `f101`/`f101s3` 型号帮助（`guide model --model f101`）与用户文档 `docs/models/f101s3.md`，协议细节见 `docs/f101-flash-protocol.md`；`--script <目录>` 是完整替换：按包内 `info.json` 的 VM 位数与 luac 配置从目录构建脚本镜像，`--luac-debug` 生效，不读取、不合并包内 `script.bin`，也不对文件名做白名单。
- 本次不支持 `flash raw`/`dump`/`flash-res`/`test` 与差分 FOTA；全量和脚本 OTA2 升级包见上方 FOTA 条目。PD5/DOWN（GPIO 101）禁止操作。
- 验证状态：2026-11-30 人工真机已完成 FEL Bootloader 读回、旧版含 res 包的 2 Mbps UART 三个分区读回、匹配 `source_id` 的软件复位启动及断电冷启动与连续心跳；全自动需外接光耦控制器，当前控制器不在线，尚未做无人值守实机验收。

#### F101S4（101 分区固件包）与 F101 RTS 复位

- 新增 F101S4：按 `chip.type=f101s4` 识别（布局同样来自 `partitions.json`，PSRAM 32 MiB）；`.soc` 解析与 `soc info` 支持 S4，`flash run` / `flash script` / `flash-fs` / `clear-fs` / `clear-kv` 走串口加载器。
- S3/S4 共用同一份 Bootloader，完整 `flash run` 统一只写 `app → script`、只要求分区能力（`PARTITION`）：双镜像包可直接 Run。CLI 没有写 `res` 的命令入口，`flash flash-res` 仍不支持；`kv` / `littlefs` 等分区元数据原样保留，工具不会虚构 `res` 分区或镜像。
- S3/S4 走同一份 Bootloader 更新路径（见下方「变更」）：没有型号分支，也不再要求设备预先安装兼容 Bootloader；PSRAM 初始化仍不做（那是 SDK `fel_psram.py` 的职责，与本工具的 NOR 写入无关）。
- F101 新增 `--rts-reset`：串口 RTS 接 RESET、DTR 不接时，在**同一条已打开串口句柄**上执行「RTS 高 → 保持脉宽（默认 100 ms，`--rts-reset-ms` 覆盖）→ RTS 低 → `HELLO`」，首次进入 Bootloader 与每个分区 `COMMIT` 后的重连都执行；DTR 全程保持低、不参与复位。`--rts-reset` 与 `--control-port` 互斥；`flash bootloader` 接受 `--rts-reset`（只用于 UART 通道复位，RTS 进不了 FEL，降级 FEL 仍靠控制器或人工按住 FEL）。F101 不使用 `--boot-wait-ms`，等待由握手窗口（120 秒）与启动标记窗口（35 秒）负责。
- 启动验证的复位顺序是设备 `RESET` → 目标串口 RTS → 控制器 EN → 人工；报告新增复位来源 `rts`（文本显示「目标串口 RTS」），`RESET` 失败仍记为 `automatic`。
- 型号帮助 `guide model --model f101` 与 `f101s3` / `F101S3` / `f101s4` / `F101S4` 都指向同一份 F101 指南，说明与示例同时体现 S3/S4 与 RTS 接线。
- 验证状态：S3 的 2026-11-30 真机记录（旧版含 `res` 包）保持不变；**F101S4 与 `--rts-reset` 已于 2026-12-01 在 COM38 完成真机验收**（见下方「真机验收」条目），S3 未做本轮回归。
- 验证状态（2026-12-02，COM37/CH343，目标板 F101S4）：按标准包 `LuatOS-SoC_V1001_F101S4_101.soc` 执行 `flash run --port COM37 --rts-reset --baud 2000000`，RTS 复位进入 Bootloader 握手、app（deflate + 整区读回）与 script（整区读回）写入、每次 `COMMIT` 后重连复位、启动证据（`source=d456667e…` + `LuatOS@F101S4` 版本行）全部通过；随后用不含 `F101_CSDK_READY` 的自定义脚本再跑一次 `flash run --script`，启动核对由 `LuatOS@` 版本行成立，串口抓包确认自定义脚本已执行；最后用 `flash script` 恢复包内默认脚本。

#### F101 固件包 6 Mbaud、SOC 日志与 ramdump（2026-12-05）

- `.soc` 解析新增 `download.bootloader_br` 与 `download.force_br`：前者是包内 Bootloader 的握手/日志速率（新 SDK 6000000，旧包缺省 115200），后者是握手后的传输速率。Bootloader 更新成功后，回连按包声明的 `bootloader_br` 握手，不再固定 115200。
- 加载器握手速率默认**自动探测**：先按包内 `download.bootloader_br`（新 SDK 6000000），无应答再回退 115200/6000000；RTS/控制器自动复位时每个候选约 3 秒，人工复位约 20 秒，最后一个候选使用完整 `uart_timeout`。`--loader-baud` 可固定速率、跳过探测。传输速率未指定时取包内 `force_br`（新 SDK 6000000），`--baud` 仍可覆盖。握手速率 6 Mbaud 时禁止把传输设回 115200（设备不接受该 BAUD 命令）。
- 应用日志改为按固件包 `user.log_br` 监听：新 SDK 是 6 Mbaud，日志是 `0xA5` 定界 + `0xA6` 转义 + CRC16/MODBUS 的二进制帧；刷机后 `--tail-log-secs` 此前固定按 115200 文本监听，现走混合解码（纯文本启动行 + SOC 日志帧）。启动核对仍接受纯文本 `F101_CSDK_BOOT source=` 与二进制帧里的 `LuatOS@` 版本行。
- 新增 `log ramdump --port COM37 --baud 6000000 --out dump [--trigger]`：通过 SOC 日志命令通道读取 `GET_RAMDUMP_INFO(4)` 的两段内存，用 `GET_RAM_DATA(5)` 分块拉取、丢包重试，最后 `SET_RAMDUMP_FINISH(16)` 让设备重启；`--trigger` 会先发 `ASSERT(3)` 制造一次死机，便于验证 crash ramdump。
- 验证状态：见本轮 COM37 真机记录（旧 Bootloader 115200 握手、传输切 6 Mbaud、应用日志 6 Mbaud 二进制帧、ramdump 全量拉取）。

### 变更

#### F101：Bootloader 双通道更新与六段分区表

- F101：S3/S4 刷机逻辑完全统一，删除 S4 的 FEL 禁令；握手后全量比对 `PARTINFO`，需要更新 Bootloader 时先走 UART 维护写（`MAINTAIN(4)`），设备侧失败再探测/进入 FEL 刷写，主机侧校验失败直接报错；新增 `--update-bootloader` 授权开关（默认关闭，只做授权、不改变判定阈值与降级策略）；`flash bootloader` 走同一流程——给 `--port` 时先 UART 维护写、省略则只走 USB FEL，自带授权不需要 `--update-bootloader`，并接受 `--rts-reset`（旧的拒绝已删除）。
- F101：适配 SDK 2026-12-04 的六段分区表（`littlefs` 0xC20000/3904 KiB、`kv` 末尾 0xFF0000/64 KiB，移除 `reserved`）。旧布局包（含 `res`/`reserved`）会被判为「分区布局与固件包不一致」，即使授权更新 Bootloader 也会停在「仍不满足要求」，请用新 SDK 重新打包。
- F101：报告新增 JSON 字段 `bootloader_update`（`reason` / `channel`（`uart`/`fel`）/ `readback_verified`）；文本报告的 Bootloader 行改为「经 UART 维护写更新（原因，读回校验…）/ 经 USB FEL 更新（…）/ 未改动（加载器能力与分区布局均与固件包一致，无需更新）」。旧字段 `bootloader_updated` / `bootloader_readback_verified` 退化为只反映 FEL 通道（UART 维护写的结论看 `bootloader_update`）。

### 修复

#### F101：适配 SDK「固件不再内嵌脚本」的新包格式

- SDK 自 2026-12-03 起从 101 固件包移除 `script.bin`：`.soc` 只装 Bootloader 与 App，`info.json` 的 `script` 段只声明现场合成的镜像名与 VM 参数（`file=script.bin`、`bitw=64`、`use-luac`、`use-debug`），脚本分区位置仍由 `rom.fs.script` 与 `download.script_addr` 描述。工具此前要求 `script` 分区必须有包内镜像，新包因此加载失败。
- `F101Package::load` 允许「`script` 分区存在、`info.json` 声明了 `script.file`、但归档里没有这个文件」：镜像表只剩 `bootloader`/`app` 两个，`require_run_images()` 只要求它们；旧包带 `script.bin` 时仍作为 `script` 镜像暴露，行为不变。`bootloader`/`app` 缺文件仍按残包报错。脚本分区的两份元数据（`rom.fs.script.offset`、`download.script_addr`）与 `partitions.json` 不一致时在加载阶段直接拒绝，避免把用户脚本写到错误位置。
- 新增 `F101ScriptVm`（`F101Package::script_vm()`）：`--script` 目录现在按 `info.json` 的 `script` 段编译（VM 位数、是否 luac），不再硬编码 64 位；`soc info` 增加 `Script VM` 一行（文本）与 `script` 字段（JSON）。
- `flash run` 不再要求包内脚本：有 `--script`（或旧包的 `script.bin`）就写脚本分区，两者都没有时只写 app 并打印「脚本分区保持设备现状」的提示；`flash script` 在既无包内脚本、又没给 `--script`/`--bin` 时于打开串口前报错，提示用 `--script <Lua 目录>` 现场合成 LuaDB。`soc info` 对脚本分区显示 `<无镜像>`。
- 启动就绪证据不变：`F101_CSDK_BOOT ... source=` 仍是启动身份，新固件不再打印 `F101_CSDK_READY`，就绪证据由 `luat_main()` 的 `LuatOS@<型号>` 版本行提供（既有逻辑已兼容）。
- 验证状态（2026-12-03，COM37/CH343，F101S4，RTS→RESET；包为恢复 `script` 段后的 `LuatOS-SoC_V1001_F101S4_101.soc`，`source_id=42cdd9e4…`）：`flash run --script` 写 app 2892304 字节（deflate、整区读回）+ script 593 字节自定义 LuaDB（读回），启动证据 `source=` 与 `LuatOS@F101S4 base 26.04 bsp V1001 64bit` 均通过，串口确认脚本从 `/luadb` 运行；`flash script --script`（另有 `--bin` 路径此前用 `build filesystem --bitw 64` 生成的镜像验证）只写脚本分区，RTS 复位后运行对应脚本；`flash script` 不带脚本来源时在开串口前报错并提示 `--script`；不带 `--script` 的 `flash run` 只写 app，设备上已有脚本继续运行；脚本分区没有 `main.lua` 时固件打印 `module 'main' not found`，启动核对仍由 `LuatOS@` 版本行成立。Bootloader 未改动、未走 FEL。未做断电冷启动（该台架没有电源控制）。

#### F101：兼容当前 SDK 的 `F101_CSDK_BOOT` / `F101_CSDK_READY` 启动标记

- 当前 SDK 的 `projects/luatos/main.c` 在 `main` 开头输出 `F101_CSDK_BOOT board=<board> model=<model> source=<source_id>`，Lua 启动成功后输出 `F101_CSDK_READY`；工具此前只认 `F101_BOOT` 与 `F101_UART_READY`，导致应用正常启动也会被判为「等待启动标记超时」。
- 启动扫描现在同时接受两代标记：当前应用的 `F101_CSDK_BOOT ... source=<source_id>` + `F101_CSDK_READY`，以及旧 S3 固件的 `F101_BOOT ... source=<source_id>` + `F101_UART_READY`。跨越多次串口读取被拆开的标记仍能拼出，超时与分帧/噪声处理不变。
- 判定强度不变：`source=` 必须与包内 `source_id` 完全一致，`starting at`、HELLO、COMMIT 等日志里的 `source=` 不能顶替启动行；就绪标记必须是独立精确标记，`F101_CSDK_BOOT` 不会被当成 ready，只有启动行而没有就绪标记仍算超时。
- `BootMarkers`/报告结构不新增型号字段，仍返回设备实际的 `boot_source` 与 `ready`；CLI 文本摘要与人工复位提示改为同时列出两代标记名。该标记兼容已在 2026-12-01 的 F101S4 真机验收中实测（工作流捕获到匹配 `source_id` 的 `F101_CSDK_BOOT` 与 `F101_CSDK_READY`）；S3 未做本轮回归。

#### F101S3：逐分区重连、更严格的硬件前校验

- **每个分区 `COMMIT` 成功后都必须真正复位再重新握手**：设备进入 `COMMITTED` 后除 `RESET` 外所有命令都回 `BAD_SEQUENCE`（同一会话的 `HELLO` 仍应答，但 `PARTINFO` 不行；换新会话号再 `HELLO` 不清 `phase`，不同会话号的帧会被忽略），约 2 秒后还会自动启动。`flash run` 因此改成「写一个分区 → 丢弃旧会话 → 重新打开串口 → EN 复位/人工提示 → `HELLO` 与能力复核 → 重新切速 → 写下一个」，**S3/S4 统一后的顺序为 `app → script`；`res` 仅库 API `luatos_flash::f101::write_partition(..., "res", ...)` 显式写入，CLI 无入口**；最后一个分区写完后不再重连，启动验证（`RESET` + 等待标记）留在最后一次会话上。假加载器同步按真机 `main.c` 建模：`open_loader` 只让旧会话失效，`COMMITTED` 只由 `RESET` 或 `ctl:3:on`（EN 复位/断电）解除，并有「重开会话不解 `COMMITTED`」的护栏测试。
- 重连与 FEL 之后的回连统一改成**先打开串口、再 EN 复位**，避免复位后到主机开始读之间的 `HELLO` 丢掉。
- `BAUD` 之前先做主机侧速率预检（切到目标速率再立刻切回 115200）；预检失败不发送 `BAUD`，不会出现设备已切速、主机还停在 115200 的失联。
- FEL 探测改为 `Result<bool>` + `FelProbeError` 分类：只有「一个 `1F3A:EFE8` 都没有」返回 `false`；多设备歧义、`--fel-device` 未命中、chip id 不符是 fatal 立即报错；枚举、打开（权限/占用）、版本握手/传输失败标成可重试，在配置窗口内继续轮询、超时带上最后一次错误。控制器的 `enter_fel` 与人工等待共用同一分类，udev/Windows 枚举竞态不再被误判成致命错误。
- Bootloader 烧录新增**宿主端 eGON 校验**（与 SDK `main.c::boot_image_valid` 对齐）：长度 ≥ 8192 且按 8192 对齐、不超分区容量、`image+4` 是 `eGON.BT0`、长度字段等于实际字节数、首指令是 `JAL` 且跳转目标在 `[0x40, size)`、BROM 校验和（第 3 个字按 `0x5f0a6c39` 计入）。任何一条不符都在打开 USB 之前拒绝，不再只靠 SHA-256。
- `RESET` 失败不再直接判失败：继续等待 `COMMIT` 后的自动启动标记，报告新增复位来源 `automatic`（“COMMIT 后自动启动（RESET 未成功）”），不虚称 RESET 成功。
- F101 `flash script --bin` 安装 Ctrl-C 取消处理器（`cmd_flash_script_bin` 增加 `OutputFormat` 参数），取消后控制器通道清理照常执行；F101 Bootloader 烧录完成只报普通 100% 进度，终态统一由 workflow/CLI 拥有。
- `trun` 对 F101 明确报「本次不支持」，不再落到 legacy `rom.fs` 容量错误，也不会用 legacy 路径绕过包内 `script.bin` 或按固件包 script 分区构建脚本镜像。
- 无控制器时的人工等待窗口从 30 秒提高到 **120 秒**（握手与 FEL 两个默认），避免动作慢一点就被误判成「没有 Bootloader」而去擦写 FEL。

#### EC7xx：防止多板连接时烧错设备

- 自动选择遇到多个物理设备时停止并列出端口；显式选择运行态端口后按 USB 插口跟踪 Boot 口。
- 全量和仅脚本烧录均在首次写入前核对 Boot ROM 芯片族，再由 AgentBoot 验证 Flash 容量；包内脚本和替换脚本均按实际镜像大小检查分区边界，超限时提示字节差额。

#### EC718：macOS 编译

- 修复 macOS 下 `IOObjectConformsTo` 指针可变性不匹配导致的编译失败。

#### Windows 发布包

- 适配 Rust 1.100 新增的构建脚本输出目录层级，确保随包 FFmpeg 复制到发布目录的 `tools/ffmpeg`，并兼容旧版 Cargo 布局；Release 工作流统一使用 UTF-8，修复 Windows runner 的中文输出编码错误。
- Linux x64 改用固定源码构建的 FFmpeg 8.1.3，修复旧静态构建处理 MPEG-2 时段错误；Windows ARM64 的 CLI 保持原生，随包 FFmpeg 改用经完整 HZV 验证的 x64 精简版并通过系统仿真运行，规避第三方 ARM64 构建的访问冲突。

### 移除

- 移除 `luatos-log-ffi` crate、C ABI 示例/文档及 Release 动态库产物；`luatos-log` 的 Rust 日志解析能力保持不变。

### 真机验收

#### F101S4 UART 刷机与 RTS 复位（COM38，2026-12-01）

- 初始包的应用控制台在 UART4（PE2/PE3），COM38 只能看到 Bootloader 跳转；用户选择重建同口固件。当前 SDK 重建的 F101S4 101 包经新 ELF 反汇编确认应用改用 UART1（PB0/PB1）。
- 最终包 `LuatOS-SoC_V1001_F101S4_101.soc`（`source_id=a2fa9b8030b173871fe3b8523a295cc87b31275c9a9dba2e525e61e65e5920dc`），release CLI 执行 `flash run --port COM38 --rts-reset --rts-reset-ms 100 --baud 115200 --tail-log-secs 10` 完整通过：只写 app/script，Bootloader 未改动，无 FEL。
- app 2496960 字节 crc32=0x1B721F19、script 38480 字节 crc32=0xFC9368DC，均 deflate 传输、`COMMIT` 成功并由设备整区读回；两次加载器入口 RTS 100 ms 均成功，最终复位来源为设备 `RESET`（不是 RTS），报告 `rts_reset_ms=100`。
- 工作流捕获匹配 `source_id` 的 `F101_CSDK_BOOT` 与 `F101_CSDK_READY`；随后在同一条串口句柄上独立 RTS 复位并抓取 15 秒，看到 32 MiB PSRAM 初始化、`starting at`、同一 `source_id` 的 `F101_CSDK_BOOT`、`F101_CSDK_LUA_LOG hello from Lua` 与 `F101_CSDK_READY`。
- 现场警告：`I/storage 101 LittleFS mount failed (-84), preserved`，随后 vfs 提示 `/main.lua` 无挂载匹配，但 Lua 日志与 READY 仍正常出现。**文件系统未验证通过，本次也不修复**。
- 仅 F101S4 真机，S3 未做本轮回归。

## [1.12.0] - 2026-11-16

### 迁移

#### Air8609W（D126）脚本分区

- 固件不再内嵌 Lua；从旧固件升级必须整包烧录一次（`flash run`），只写 `scripts` 分区在旧固件上不会生效。
- 旧 `.soc` 的 `scripts.luadb` 仍兼容（CLI 读取 `info.script.file`）；新 SDK 统一为 `script.bin`。
- `flash script --script <目录>` 会保留 `.soc` 内的 corelib 再合入应用脚本；`--bin` 必须提供包含 corelib 的完整 luadb 镜像。
- `.soc` 包名改为 `LuatOS-SoC_V1001_Air8609W_1.soc`。

### 新增

#### Air8609W（D126）USB 烧录

- D126 模组正式命名为 Air8609W；D126 仍用于芯片和板级配置名，`.soc` 包名改为 `LuatOS-SoC_V1001_Air8609W_1.soc`。
- 新增 `air8609w` 型号别名，`guide model --model air8609w` 与 `d126` 指向同一文档。

- `luatos-flash` 新增 `d126` 模块：用 `nusb` 实现 ArtInChip AIC USB 升级协议（VID `0x33C3` / PID `0x6677`，Bulk-Only Transport CBW/CSW + `UPGC`/`UPGR` 命令头），支持全量镜像与脚本分区。
- `flash run --soc` 自动解析 `.soc` 内的 AIC 镜像，处理 Boot ROM 下载 updater 后的设备重新枚举，再写 `spl` / `env` / `env_r` / `scripts` / `os`；完成后通过 U-Boot `reset` 重启设备。
- `flash script --soc` 从 `.soc` 取 `script.bin` 走分区升级；也可用 `--bin` 指定完整 luadb 镜像。设备仍在 Boot ROM 时会自动下载 `.soc` 内 updater 进入 U-Boot，支持按住 BOOT 上电后直接烧脚本。`--port` 对 D126 表示 USB 选择器（`bus:port`，省略或 `auto` 表示自动选择）。
- 设备需要按住 BOOT 上电进入升级模式；Linux 需要 `33c3:6677` 的 udev 规则，Windows 需要先绑定 WinUSB 驱动。
- `ChipFamily` 增加 `D126`，识别 `d126` / `d126fcr` / `artinchip`；`soc info/files/unpack/pack` 支持 D126 的 ZIP `.soc`。
- `info.json` 支持 D126 A/B 字段：`rom.fs.script_r`、`download.app1_addr`、`download.script1_addr`；`soc info` 打印 App/App1/Script/Script1/Script B。
- D126 的 `data`/`fskv` 是运行期分区；`script.bitw=64`，与 SDK 的 luadb 脚本包一致。
- 按最新 SDK（V1001）适配 Air8609W `info.json`：`chip.type` 统一为 `d126`，`ram.lua` 改为 2048，`os`/`os_r` 扩到 4 MiB、`app1_addr` 移到 `0x500000`，分区表补齐 `env`/`env_r`/`userid`/`rodata`；`use-luac` 改为 `true`（固件改用上游 `luat_main()` + `loadlib.c`，已支持加载预编译 `.luac`，CLI 合入用户脚本时按 `use-luac` 预编译）；新增顶层 `fs`（`total_len`/`format_len`）与 `rom.build` 字段，`nvm_addr` 移除；`.soc` 内容物改名 `d126.*`，并新增 `partition.json` 与 `fota.bin` / `fota-script.bin`。
- `flash run --script <目录>` 与 `flash script --script <目录>` 支持 D126：以 `.soc` 内 `script.bin` 的 corelib（`sys.lua` / `sysplus.lua` / `libnet.lua`）为基准，替换应用脚本后重新打包；`luatos-luadb` 新增 LuaDB 解析器。
- 新增 `soc inject-scripts --soc <in> --script <dir> -o <out>`：同时更新 `.soc` 的 `script.bin` 和 AIC 镜像内的 `image.target.scripts` 组件及其 META CRC。
- `fota build --new <d126.soc> [--script-only]` 生成 LFTA 包（part 0 脚本、part 1 `*_os.itb`），输出与 SDK `build.py` 的 `fota.bin` / `fota-script.bin` 逐字节一致。
- `flash flash-fs` / `clear-fs` / `clear-kv` 支持 D126：LittleFS 镜像（4 KiB 块）写入 `data` 分区，清空操作向 `data`/`fskv` 写全 0xFF，与运行期的“仅全 0xFF 才自动格式化”策略配合。
- `flash dump --partition <name>` 支持 D126：先读 MTD 分区表，再用 `READ_FWC_DATA` 按 64 KiB 分块读回；`--addr/--len` 形式仍只用于 BK7258。
- D126 `.soc` 内的脚本镜像文件名从 `scripts.luadb` 统一为 `script.bin`，与其他平台一致；内容仍是 LuaDB/Luadb 格式，CLI 通过 `info.script.file` 读取，不硬编码。
- 暂不支持 `flash raw`、`flash test`、`flash-res` 和 D126 差分 FOTA。说明见 [D126](docs/models/d126.md)。

#### 160X 文件系统与 FSKV 组合烧录

- `flash script` / `flash run` 增加 `--fs-mode preserve|replace|clear`、`--fs-dir <DIR>` 和 `--clear-kv`，首批限定 Air1601 / Air1602 / Air1603：目录以原始字节与相对路径制作 LittleFS 镜像，支持整区替换 FS、仅清空 FS、独立清空 FSKV。
- 显式 `preserve` 跳过 SOC 内置 `fs.bin`；`replace` 使用指定目录的新镜像，`clear` 清除后不写回内置镜像。未传新参数的 CLI 调用保持旧行为，FS 替换/清空不隐式清除 FSKV。
- 文件系统、FSKV 和脚本操作在同一次下载会话中完成，最后统一复位；保留 SOC 资源内存读取、LZMA 下载、`--luac-debug`、设备 MD5 校验及全量下载后的 `--tail-log-secs`。
- 增加 `--dry-run`：只执行本地镜像构建与参数/容量/分区预检，不连接串口，也不执行尾随日志采集。Ccm4211 的独立 `flash flash-fs --script <DIR>` 同时补齐，接受一个源目录。
- 擦写前校验 SOC 分区地址/长度与下载配置的一致性、分区重叠、源文件变化、符号链接/reparse point 及容量；镜像格式暂限 `lfs` / `littlefs`。源目录及 SOC 不生成临时镜像文件。
- FS / FSKV 使用配套 ramrun 的镜像下载通道完成擦写，替换直接写完整镜像，清空写分区等长的全 FF 镜像，并做完整 MD5 校验；支持 SOC 中声明的 64KiB FSKV。下载缓存只用于数据分片，不作为物理擦除依据。
- 自动化覆盖策略组合、布局/设备块大小不符、逐块清除与校验、取消、中文路径与容量超限；release 二进制通过两种烧录入口的 12 种离线策略组合，使用说明见 [160X 文件系统烧录](docs/160x-filesystem-flash.md)。

### 修复

#### 160X LittleFS name_max 不兼容导致启动后资源丢失

- 固件 `luat_fs_ccm42xx.c` 挂载数据 FS 时使用 `name_max=63`，此前通用 mklfs 默认生成 `name_max=255` 的超级块；即使下载 MD5 正确，固件仍会返回 `mount fail=-22`，随后自动格式化，最终出现 `main.xml not found`。
- 新增带目标 name_max 的 LittleFS 构建入口，所有 mklfs 默认构建统一使用 63 并在输出镜像前按目标上限重新挂载验证，也可显式指定其他上限；超过 63 个 UTF-8 字节的单级名称在所有默认构建中拒绝。EC7xx 固件默认上限为 255，但可挂载声明 63 的镜像。
- 回归测试准确复现默认 255 镜像在目标 63 配置下的 -22，修复镜像可挂载，超长名称明确失败。
- Air1603_A10 / V1031 104 / COM11 当前 FS 例程真机通过：`FS_LOAD /Heat_exchange_station/main.xml`、`heat_fs UI_READY` 以及后续 `HEARTBEAT main`。验证不再止于下载 MD5 或 SD 例程启动。

#### 160X 文件系统清空/替换改用完整镜像下载通道

- 按 `build_luatos_types.py → csdk.lua → flash_map.h` 核对配置与打包来源：SOC 复制的是 `csdk/tools/ramrun/ramrun.bin` 预编译文件，不能仅按 `project/ramrun` 源码推断实际命令行为。
- 实机发现，独立 CMD8 擦除 ACK 不能证明整段 FS 已清空；64KiB 分段 MD5 仅有 27/72、35/72 通过，4KiB 校验也可读到残留。删除组合烧录中自制的 CMD8 预擦除路径。
- FS 替换直接使用声明容量的完整 LittleFS 镜像，清空使用同容量全 FF 镜像，统一走 SDK/LuaTools 已有的数据镜像下载协议及完整 MD5 校验。仍验证分区地址、容量、对齐与重叠，不扩大范围、不跳过校验。
- 修正此前只要使用过 LZMA 就无条件明文重传、并误报“MD5 校验未通过”的逻辑：先真实校验压缩传输，只有校验失败才回退一次明文；压缩/明文最终都必须校验通过。
- Air1603_A10 / V1031 104 / COM11 实机：当前 Air8607 项目的 4.5MiB FS 镜像写入与 4.5MiB 全 FF 清空均已通过完整 MD5，脚本下载和复位成功；FSKV 本轮保持不清除。随后再次恢复 4.5MiB 资源镜像和脚本，完整 MD5 通过；日志确认 `LuatOS@Air1603` / V1031、`SD_MOUNTED`、`UI_READY`。

#### LittleFS 镜像构建的 Windows Unicode 路径与内容校验

- 静态链接的 mklfs 在 Windows 目录枚举和文件打开时使用 `FindFirstFileW` / `FindNextFileW` / `_wfopen`，通过 UTF-8 与 UTF-16 转换保留中文源目录、空格及文件名，不引入 `wmain` 或辅助可执行文件。
- Windows 与 Linux/macOS 的目录实现按 `_WIN32` 条件编译隔离，LittleFS 内部路径统一保持 UTF-8，不改变目录合并语义；路径超长时明确报错，不静默截断。
- 打包检测短写、读取失败与关闭失败，并逐字节回读镜像内文件进行比对，全程不释放 helper 或创建临时文件。

### 移除

#### 移除已停用的 GUI crate

- `crates/luatos-gui/`（Tauri 前端 + `src-tauri` 共 46 个文件）此前已被注释出 workspace、零 CI 覆盖、且引用了旧版刷机 API；整目录移除，需要时可从 Git 历史恢复

#### 移除 `pipeline flash-log` 子命令

- 该命令仅支持 XT804、`try_stdin()` 为空实现、README 从未记载，且与 `flash test` / `trun` 的闭环能力重复；刷机后抓日志改用 `flash run --tail-log-secs <N>`，闭环判定改用 `flash test`

#### 删除 SF32LB58 支持与外部刷机进程

- 移除 SF32LB58 全部支持：`ChipFamily::Sf32lb58`、`luatos-flash::sf32lb5x` 模块、本地 `sftool-lib` crate 与 `[patch]` 覆盖、`sf32lb52`~`sf32lb58` feature、`flash run` 的 `--auto-reset`/`--dtr-boot`/`--sf32-rts-reset`/`--sf32-boot-wait-ms` 参数、`guide model` 的 sf32 条目及相关文档
- 移除 `flash_ec718_exe` 回退路径与 XT804/BK7258 的 `flash_via_subprocess`，刷机只保留纯 Rust 实现
- `flash script` / `flash clear-kv` 的 `--baud` 参数随 SF32 一并移除（其余芯片未使用）

#### 移除 `luatos-mcp` crate

- 移除 `crates/luatos-mcp/`（MCP Server 二进制，735 行 `src/main.rs`）及其 workspace 依赖，`Cargo.lock` 随之精简；现有 CLI 子命令不受影响

### 变更

#### luac 编译器进程内静态链接

- `compile_lua_bytes` 改为直接调用静态链接的 32/64 位 Lua 5.3.6 C 核心，不再释放 luac helper 或启动编译子进程；公开 Rust API、CLI 参数和字节码格式不变
- 构建期自动生成符号前缀以隔离双 Lua 核心；32/64 位四档 debug mode 固定向量与旧 helper 完全一致

#### mklfs 进程内静态链接

- `build_littlefs_image` / `build_littlefs_image_from_dirs` 改为直接调用静态链接的 mklfs/LittleFS C 实现，不再释放 helper、写持久缓存或启动子进程；公开 Rust API、CLI 和目录合并顺序不变，默认 `name_max` 按全平台兼容决策统一为 63，因此通用镜像哈希相应变化
- 每次构建使用独立 LittleFS context，Rust 直接持有输出镜像；单目录及多目录固定向量与 Gitee `--name-max 63` 参考工具完全一致，并覆盖缓存/TEMP 不可用、Unicode、内容回读和并发构建回归
- XT804 `flash flash-fs` 的镜像超级块也随统一默认值变为 63；依据 LittleFS 单向挂载检查可兼容原 255 目标，但本次未做 XT804 对应实机回归

#### 刷机链路零临时文件

- `luatos-luadb::build_script_image` 在 `use_luac=true` 时改为逐文件内存编译，不再创建 `.luac` 临时目录；新增 `collect_script_entries_compiled` 与 `build_script_image_with_entries`（ctx.json 等内存条目最后合入，同名覆盖）
- 新增 `luatos_flash::script` 统一构建入口：`build_script_image` / `validate_script_image_for_family` / `script_write_alignment`；BK7258 保持 basename + BK CRC 语义，XT804 保持 basename 扁平 LuaDB，CCM4211/EC718/RDA8910 使用相对路径 LuaDB
- 新增字节入口 `bk7258::flash_bk7258_with_overlay` / `bk7258::flash_script_data`、`xt804::build_script_image_from_dirs` / `xt804::flash_script_data`；`luatos_flash::script` 成为 CLI 与 `trun` 的唯一脚本构建入口
- `trun` 删除 `ctx.json` 临时目录、默认 `script.bin` 临时文件与 `combined.soc`/unpack-pack 临时路径；ctx.json 以内存条目烧入，刷机阶段直接传 `&[u8]`。`--keep-soc` 现在只在用户指定目录保留 `script.bin`（`artifacts.combined_soc` 恒为 null）
- `trun` 的脚本目录优先级统一为 common → testcase scripts → `--libs` → ctx.json（BK 也走同一顺序）；XT804/RDA8910 的仅脚本路径从“不支持”变为可用
- XT804 `flash run --script` / `flash test --script` 由“报错拒绝”改为“固件 + 脚本分区两阶段刷写”；`flash flash-fs` 直接把多个目录交给进程内 mklfs 合并，删除合并临时目录
- `flash script --bin` 统一走 `cmd_flash_script_data`，支持 BK7258/XT804/CCM4211/EC718/RDA8910；XT804 输入为原始 LuaDB（自动加 XT804 头），BK 输入须已 BK CRC 帧化
- `trun` 的 RDA8910 日志抓取增加运行口等待与 `Rda8910LogDecoder` 路径，与 `flash run --tail-log-secs` 对齐（RDA/XT804 的 trun 真机验证待补）
- `luatos-luadb` 的 Lua/mklfs C 源码均直接构建为静态库，并把编译器临时文件固定到 OUT_DIR，规避部分 Windows/MSVC 环境的 D8050/D8018；mklfs 不再生成辅助可执行文件
- `luatos-luadb` / `luatos-flash` / `luatos-testcase` 的 `tempfile` 降为 dev-dependency；生产刷机路径不再引用
- 新增设计说明 `docs/in-memory-flash-pipeline.md`；`CLAUDE.md` 增加“刷机链路禁止临时文件”约定

#### 架构收敛（P0 / P1 / P2 / P3）

- 新增零依赖 crate `luatos-codec`，统一 Beken CRC16 帧化/解帧与 CRC16-Modbus；`luatos-luadb`、`luatos-soc`、`luatos-log`、`luatos-flash` 不再各写一份（设备侧 CRC16 为 init=0 变体，勿改成标准 MODBUS 初值）
- 新增 `luatos-cli/src/keyword.rs`，`flash test` 与 `trun` 共用关键字判定；Ctrl+C 处理器统一到 `event`；`project wizard` 改用 `emit_result`，修复 `--format jsonl` 输出多行 JSON
- `luatos_flash::ensure_image_fits` 统一刷机路径与 `build filesystem` 的脚本容量判定；端口 `auto` / 空串 / 大小写统一到 `device::normalize_serial_port`；`script_bitw` 默认值改走 `ChipFamily`
- `CLAUDE.md` 明确记录「有意不走 ChipFamily」的白名单边界，避免把 binpkg 格式能力、EC618/716S/718 协议变体、型号文档映射误收敛
- 删除 workspace 未使用的 `tracing` / `tracing-subscriber` / `tokio` 依赖
- P3：`luatos_flash::raw::RawChip::from_family` 成为 `ChipFamily → raw 协议` 的唯一映射入口，`flash raw` 与 `flash dump` 不再各写一份 `match family`；`RawChip` 与 `ChipFamily` 语义不同，保持两个枚举不合并
- P3：`CLAUDE.md` 补齐 `luatos-hzv` crate 与独立 `hzv` 子命令的说明（按约定保留，不并入其他链路）

#### MD5 实现归一到 `md-5` 0.10

- 原先 `luatos-cli` / `luatos-flash` 用 `md5 0.7`（`md5::compute` + `{:x}`），`luatos-soc` 用 `md-5 0.10`（RustCrypto，`Md5::digest`）；两个包在 Rust 源码里的库名都叫 `md5`，但 API 不兼容，且同一 crate 不能同时依赖两者
- 全 workspace 统一到 `md-5 0.10`（与 `sha2 0.10` 共用 `digest 0.10`，不新增传递依赖），`Cargo.lock` 移除 `md5 0.7.0`；`luatos-cli` 不再直接声明 MD5 依赖
- 新增 `luatos_flash::md5_hex` 作为刷机侧唯一的「MD5 → 32 位小写十六进制」入口，替换 7 处 `md5::compute`；输出格式与旧实现逐字节一致（每字节两位小写十六进制）
- 新增固定向量单测（空串 / `abc` / `123456789` / 4K 全 0xFF），锁住写后校验、CCM4211 设备端 MD5 比对与 FOTA 包头的摘要结果不变；刷机协议逻辑未改动
- 真机回归通过（2026-11-06，Air8101 @ COM24 / Air1601 @ COM26）：`flash dump` 的摘要与 Python `hashlib` 对同一 4K 文件的结果一致（`65699b46…`），BK7258 原样写回后读回比对通过且前后 4096 字节逐字节相同，CCM4211 设备端 CHECK_CODE 返回 `md5(4K 0xFF)=6ae59e64…` 与 `md5_hex` 比对通过（压缩回退与明文单次路径各验一次）；验证全程未改动设备 Flash 内容
- 同时确认 `--format json` 的 `flash.raw-dump.md5` 字段与 `flash dump` 对 CCM4211 在开串口前的拒绝行为均未受影响

#### 三平台真机回归（Air8101 / Air1601 / XT804，2026-11-06）

- 三台设备同时在线：Air8101（BK7258）@ COM24、Air1601（CCM4211）@ COM26、Air6208（XT804）@ COM12；软件基线 `cargo test --workspace` 482 通过 / 11 个 ignored 硬件测试
- **BK7258**：`hw_probe_bk7258_read` 确认 `FLASH_CMD_READ` / `SECTOR_READ` 应答正常，脚本区 MD5 `65699b46…` 与上次一致；`bk_live_handshake` 的 LinkCheck / 2Mbps 切换 / Flash MID / 解保护全部通过；`flash dump` 的 text 与 `--format json` 信封、原样写回 `--verify` 均通过。该测试原先把串口硬编码为 `COM6`，现改为读取 `HW_PORT`
- **CCM4211**：`hw_probe_raw_capabilities` 复测 `block_len=262144`、`GET_FLASH_DATA` 无应答、CHECK_CODE 可用；全 0xFF no-op 写入同时覆盖 LZMA 回退与 `LUATOS_CCM_LZMA=0` 明文两条设备端 MD5 比对路径；`flash dump` 在开串口前被能力表拒绝，text 与 JSON 错误信封都正确
- **XT804**（首次接入）：`hw_probe_rom` 确认带 CRC16-CCITT-FALSE 的 ROM 命令帧被设备接受（QFlash ID / ROM 版本 / 上一错误均有应答）；`hw_probe_baud_crc` 的 460800 / 921600 / 1000000 / 2000000 四档全部切换并重新同步成功，其中 921600 与 1000000 正是此前 CRC 算错的两档；`flash dump`、`--verify`、非 4096 整数倍的 `--erase` 都在连接硬件前被能力表拒绝；`--format jsonl soc info` 单行契约正常
- **离线**：`refs/origin_tools/tools/soc_tools.exe` 可用，两个 ignored 对比测试（LZMA 输出、FOTA 全流程）与官方工具产物逐字节一致，为归一后的 FOTA 包头 MD5 补上权威比对
- 常规回归全程未向 Flash 数据区写入新内容（BK7258 原样写回、CCM4211 全 0xFF no-op、XT804 纯只读）；用户另行授权后补跑了会改写脚本分区的 `hw_measure_erase_granularity`，结论见下一节，并已重刷脚本恢复设备。`ec718_live_flash` 与两个 `rda_live_*` 因 Air8000 / Air724 未接入而不适用
- 附带诊断：`doctor` 在沙箱里的「Lua 编译器」失败只因默认 helper 缓存目录不可写，设置 `LUATOS_CLI_HELPER_CACHE` 指向工作区内目录后即通过；其余未通过项是当前目录并非 LuatOS 项目目录所致，与代码无关

#### CCM4211 擦除粒度实测（授权后补跑）

- `hw_measure_erase_granularity` 用 256KB 非 0xFF 图案填满脚本分区起始块 `0x14700000..0x14740000`，再只对块内非对齐地址 `0x14701000` 发一次 `FLASH_ERASE_BLOCK`
- 实测 `base+0x00000 / +0x1000 / +0x2000 / +0x8000 / +0x10000 / +0x30000 / +0x3F000` 全部变成 `md5(4K 0xFF)=6ae59e64…`，而下一块 `base+0x40000` 未被波及：确认**擦除地址向下对齐到 256KB 块边界并整块擦除**，与 2026-10 在 V1027 固件上的结论一致（本次设备固件为 V1029）
- 这解释了 `flash raw --erase` 最危险的行为：只想擦 4KB 会连带清掉同一块内相邻的 252KB；`erase_aligns_down()` 与连硬件前的对齐预检因此不可移除
- 写入/擦除范围完全落在 1024KB 脚本分区内：bootloader/core 保护区止于 `0x14700000`、FS 分区在 `0x14D00000`，设备不会变砖。测试后已用 `flash script --script tests/air1601_test_script` 重刷 594 字节 LuaDB 镜像恢复，脚本区 CHECK_CODE MD5 由 `6ae59e64…`（全 0xFF）变为 `4d40b963…`；设备重启后日志显示 `soc poweron` / `BASEINFO` / `+HW: Air1601_A11` 正常启动（`log view-binary --probe` 仅回放到上电三行，未单独验证 Lua 应用输出）

#### SOC 包资源纯内存读取

- 新增 `luatos_soc::SocArchive`：ZIP/7z 统一内存读取接口（`open`/`info`/`read`/`exists`/`names`）
- 全部芯片刷机路径（EC718、XT804、BK7258、CCM4211、RDA8910）改为直接从 SOC 包内存读取 rom.bin/fdl/ramrun/info.json，不再解压到临时目录；`UnpackedSoc.flash_exe` 字段随之删除
- `luatos-luadb` 构建脚本生成的中间 `.obj` 改写到 `OUT_DIR`，不再污染源码目录

### 新增

#### 资源分区下载（`flash flash-res`）

- 新增 `flash flash-res --soc --port --resource <DIR>`：把一个或多个目录打包写入 SOC 声明的资源分区，靠后的目录覆盖前面同名相对路径；支持 CCM4211 外置字库/TTS 资源与 BK72xx（Air8101）资源分区
- `luatos-soc` 解析并校验 `rom.fs.res` 元数据（地址 / 容量 / 类型 / 是否帧化），`soc info` 打印实际资源分区信息
- 打包与容量校验在连接串口前完成，超限直接拒绝；真机验收脚本见 `tests/air8101_resource_download/`
- 后续镜像格式改为帧化 romfs，见「资源分区格式改为帧化 romfs（需配套新固件）」

#### EC716S / Air780EL / Air780ET AT binpkg 烧录

- `flash run` 的固件参数新增 `--binpkg` 别名，支持直接读取 `EC716S_PRD` pkgmode 包，无需合成 SOC；保留文本、JSON 和 JSONL 输出
- 使用 EC716 专用 AgentBoot，CP 走 AP Flash，BL 地址为 0，AP/CP 地址去除 `0x800000` XIP 基址
- 连接设备前校验 BL/AP/CP 三分区、非空镜像、长度、SHA256、2MiB Flash 边界和分区重叠；拒绝不支持的产品、截断包和未解析尾部数据，修复短 pkgmode 头可能导致切片越界的问题
- AT binpkg 不提供 Lua 脚本元数据，拒绝 `--script` 与 `--tail-log-secs`；AT 版本验证应使用运行时 AT 口，不套用 LuatOS 日志闭环
- Air780ET 真机使用 `AirM2M_780EL_V1001_LTE_AT_TU.binpkg`：关闭占用串口的软件后免 BOOT 切换 COM3 → COM6，三分区烧录及设备端校验成功，复位后 COM3 的 `AT` 返回 OK，`ATI` / `AT+CGMR` 返回 `AirM2M_780ET_V1001_LTE_AT_TU`（EL/ET 固件通用）

#### trun run 支持 `--libs` 追加脚本库目录

- `trun run` 新增 `--libs <DIR>`（可重复传入）：把 testcase `require` testrunner/common 之外的
  脚本库（如 `func/network/TCP` 的 `require "libnet"`、`httpdns`/`httpplus`）合并进
  script.bin，打在 testcase scripts 之后（高优先级）、ctx.json 之前
- 目录需调用方自行精简（如只拷贝 `libnet.lua` 的 `libs_min/`），脚本分区容量有限，
  不建议整目录传入 `script/libs`

#### HZV 视频转换

- Windows x64 FFmpeg 改为面向 HZV 的源码精简构建，保留常见视频解码、MJPEG/MP3/PCM 输出及必要滤镜，去掉网络、字幕、设备、硬件加速和无关编码器；源码版本与 SHA256、重建脚本均入库。
- 随包验证改用 12 个固定的合成媒体样本，覆盖 H.264/HEVC/MPEG-4/VP8/VP9/ProRes/WMV 等输入，精简程序无需携带测试图生成器。
- 新增 `hzv probe` / `hzv convert` / `hzv verify`，提供 AirMaster HZV v1 兼容的 Rust 原生封装与校验，无需 Python。
- 支持分辨率、整数/分数帧率、JPEG 质量、三种画面适配、MP3/PCM/无音频、片段截取、结尾策略、循环提示、包 CRC32 与 SHA256。
- 发布包自带静态 FFmpeg、许可证与来源说明，构建自动复制资源，使用时不依赖源码仓库、PATH、Python 或网络；`--ffmpeg` / `LUATOS_FFMPEG` 仍可覆盖。
- 各平台发布流程按固定地址与 SHA256 准备资源，资源缺失时停止发布；新增脱离源码目录、空 PATH 环境的实际转码验证，macOS universal 包按运行架构选择原生 FFmpeg。
- 校验无需外部工具；转换成功并通过深度校验后才原子保存输出。
- 支持全局 text/json/jsonl 输出，新增 `luatos-hzv` 库、容器与媒体解析测试及 `docs/hzv.md` 使用说明。

### 修复

#### XT804 1MB 模组全擦回退与刷机链路真机验证（2026-11-07）

- `flash run` 的全擦先按厂商 2M 命令（`index=2, count=0x01FE`）执行；1MB XT804 模组（本次 COM12 实测 Air103，QFlash `FID:85,14`）返回 `S`（参数错），现自动回退到 1M 全擦（`count=0x00FE`）后继续 XMODEM 写入
- Air103 @ COM12（SOC V0008）：全量刷机、全量 + 脚本（两阶段）、脚本-only、`trun` 默认/`--full`、`flash test --script`、`flash script --bin`、`--keep-soc` 全部通过；设备可读 `/luadb/ctx.json` 并输出 `test_id`，`--keep-soc` 只生成 `script.bin`
- Air8101B @ COM14（SOC V2015）：全量刷机、脚本-only、`trun` 默认/`--full`、`flash flash-fs` 多目录合并、`--keep-soc` 全部通过；设备启动信息为 `+HW: Air8101B A12`，`/luadb/ctx.json` 可读
- Air1601 @ COM26（SOC V1021）：全量刷机、脚本-only、`trun` 默认/`--full`、`flash test --script`、`--keep-soc` 全部通过；`/luadb/ctx.json` 可读
- 零临时文件：以上刷机全程把 `TEMP`/`TMP` 指向空 watch 目录，命令结束后目录为空
- 备注：Air103 的 SOC 没有 filesystem 分区，因此 XT804 `flash flash-fs` 本次只由 `luatos-luadb` 多目录 mklfs 单测覆盖，未做该设备硬件验证

#### 下载前校验脚本分区容量

- 各芯片刷机路径在连接硬件之前，按 SOC `info.json` 的 `rom.fs.script.size` 校验合成后的脚本镜像（含写入对齐后的实际长度）；超容量直接报错，不再把装不下的镜像写到设备上
- 新增 `crates/luatos-flash/tests/script_capacity.rs` 回归测试；统一判定函数见「架构收敛（P0 / P1 / P2 / P3）」中的 `luatos_flash::ensure_image_fits`，离线 `build filesystem` 也复用该口径

#### BK72XX FOTA 升级后 `/luadb/` 挂载失败（脚本二次帧化）

- `.soc` 内的 `script.bin` 本身已是 BK CRC 帧化形态，旧打包代码又帧化一次（每 32 字节数据多 2 字节），设备端 CPU 窗口按 34 字节解帧后数据整体漂移：全量 FOTA 与脚本-only FOTA 升级后都出现 `mount error`、`main.lua` 找不到
- 新增 `bk72xx_deframe_framed`（现委托 `luatos_codec::bk_crc_deframe`）作为帧化的逆操作：全量包打包前先解帧（bootloader 会帧化一次），脚本-only 包先解帧再帧化一次，保证净单帧化
- Air8101(COM12) 实机验证：两种 FOTA 升级后 `luadb mounted`、脚本正常运行，脚本区 dump 与正确帧化镜像逐字节一致

#### `flash dump` 在开串口前拦截不支持读回的协议

- 旧实现的芯片族白名单把 CCM4211 列为支持，但该协议实测 `GET_FLASH_DATA` 无应答、能力表 `supports_read()` 为 false，用户要等到打开串口、加载 ramrun 之后才看到失败；XT804 虽在旧白名单之外，但本次改用 `RawChip::from_family` 后会被映射成 Xt804，必须靠能力校验拦住，否则会回归为放行
- 现在统一由能力表判定：仅 BK7258 可读回，CCM4211 / XT804 均在连接硬件前给出明确错误；错误文案同步修正为「仅支持 Air8101(BK7258)」，并把子命令名统一为 `flash dump`
- 新增 `resolve_dump_chip` 纯函数与 CLI 层回归测试，覆盖全部 7 个 `ChipFamily` 变体的放行/拒绝

#### Air160x / CCM4211：OTA 未压缩块兼容旧 Bootloader

- 修正 OTA 分块打包：未压缩块始终携带长度为 5 的全零 properties，避免旧 Bootloader 沿用上一压缩块的标志，导致升级后 `soc ota final check md5 fail` 循环重启。
- 对齐原版 `soc_tools.exe`：压缩结果不超过分块容量时保留 LZMA，即使比原始数据更大；超过容量时使用带显式零 properties 的原始块。压缩器错误直接报告失败。
- 已验证“压缩块 → 未压缩块 → 短压缩尾块”，MD5/CRC 两种格式均与原版打包器逐字节一致。
- Air1602_A10 + Air780EPM AirLink 4G，使用未修复的旧 Bootloader 实测 1 次脚本 OTA、2 次全量 OTA，均完成升级与目标脚本资源 SHA256 校验。

#### Air780EPM：修复 USB 烧录失败

- 更新内置 EC718M USB AgentBoot，与 LuaTools 当前使用版本一致，修复 Air780EPM ROM rev3 在下载旧 AgentBoot 后 USB 掉线、报 `Serial write failed` / Windows 错误 121 的问题；USB 下载波特率固定为 921600，不再套用 SOC 中的 UART `force_br`
- 补齐每个 64KB 数据块之前的镜像选择与校验握手，同步前后清理串口残留数据
- 修正分区目标：Bootloader 的协议地址为 0，AP/CP 去掉 `0x800000` XIP 基址，完整烧录中的脚本使用 FlexFile 类型与带基址地址，与单独刷脚本路径一致
- SOC 同时包含 `core.binpkg` 与 `luatos.binpkg` 时，严格使用 `info.json` 的 `rom.file`；脚本同样按 `script.file` 读取，避免受目录枚举顺序影响
- 新增固件文件选择和 Air780EPM 分区目标回归测试；使用 V2054 Air780EPM 量产 SOC 真机完成四分区全量烧录、设备端校验和复位，启动日志确认 `LuatOS@Air780EPM`、`luatos_helloworld_app 001.999.000` 与持续 `hello world`

### 新增

#### EC618 / Air780E / Air780EG USB 刷机

- 复用移芯 DLBOOT/AGBOOT/LPC 协议，根据 SOC 元数据区分 EC618 与 EC718；EC618 legacy binpkg 没有产品名时也能正确识别
- EC618 USB 优先使用 SOC 自带 `agentboot_usb.bin`，缺失时回退内置 EC618 AgentBoot，不再误用 EC718M 版本；脚本单独烧录与全量烧录共用选择逻辑
- EC618 CP 分区改为独立 `CP_FLASH`，`LPC_BURN_ONE` 携带 `0xE101` 标记；EC718 CP 继续使用 AP Flash，保留原有行为
- 支持全量刷机、脚本覆盖与单独刷脚本，新增 EC618 型号帮助及协议文档；自动进下载模式前显式拉高 USB CDC DTR/RTS
- Air780EG_A12 + V1124 EC618 FULL 真机：免 BOOT 指令未能进入下载模式；手动 BOOT 后完成四分区烧录与设备端校验，复位后确认固件版本及持续 `hi, LuatOS` 输出
- release 版单独刷脚本验证通过（`--luac-debug 0`，393 字节测试镜像，持续 `EC618_SCRIPT_OK`）；全量 `flash test` JSONL 闭环 PASS，已恢复原固件。闭环验证曾出现一次 AP 写入阶段 USB 断连重启，重新手动 BOOT 后同一二进制复测通过，原因未确定
- 新增 EC618 legacy 包识别、SOC 内 AgentBoot 优先级、独立 CP Flash 命令载荷及 EC718 兼容性回归测试

#### Air1603 / Air1604 刷机支持（CCM4211 族）

- **型号归一化**：`air1603` / `air1604` 并入 `ChipFamily::Ccm4211`，因此
  `log view-binary --chip`、`device boot/reset --chip`、`guide model`、`project wizard/import`
  的型号推断全部自动生效（这些入口本来就由 `ChipFamily` 单一分发）
- **不需要新的刷机分支**：SDK `csdk.lua` 把 `.soc` 内 `info.json` 的 `chip.type` 硬编码为
  `"air1601"`（Air1601/1602/1603 共用同一次编译产物），所以 `flash run/script/clear-fs/clear-kv/fota`
  拿 Air1603 的 `.soc` 直接就能刷，本次只是补齐命令行型号字符串与文档
- **型号文档**：`docs/models/air1601-air1602.md` 重命名为 `air1601-air1604.md`，
  补充「同 die 不同 PCBA」的说明（SDK `platform_define.h`：
  `MODEL_AIR1603 = CHIP_68P_16M + PCBA_TYPE2`）
- **待补**：Air1603 固件尚未上架 CDN（实测 `files.json` 中 `Air1603` 0 命中），
  Air1604 固件 SDK 侧尚未产出（`efe80c3`「Air1604暂时不生成」），
  两者目前只能先用本地产物做真机验证

#### CCM4211 下载提速与稳定性（对齐 LuaTools）

- **分块 LZMA 压缩下发**：SOC 协议下载按设备上报的块长（通常 256KB）逐块压缩，
  `CMD 0x0C` 的 `is_lzma` 按块置位；压缩格式与设备端 ramrun 的 `fota_decode` 输入一致
  （前 5 字节 props + LZMA 流），复用仓库内置 LZMA SDK，不引入新依赖
  （`luatos_soc::ota::lzma_compress_block_for_download`，lc=3/lp=0/pb=2/level 9）
  - 出处：LuaTools `soc.py` 的 `pyZipData` 路径（自 `2816272` 起一直开压缩，本仓库此前从未移植）
  - 压不划算（`压缩后 + 5 >= 原始长度`）或压缩失败 → 该块自动回落明文，不报错
  - `CMD 0x0A` 的长度字段**始终是原始长度**（设备端按它决定解压后烧写多少字节）
- **MD5 失败自动回落**：设备端解压失败时不报错（memset `0xFF` 后照常 ACK），主机只能靠
  `CMD 0x0D` 的 MD5 发现；因此用压缩下发后校验不过，会自动改明文把该文件整个重传一次再判定
- **环境变量 `LUATOS_CCM_LZMA=0`** 可强制全程明文，用于排查压缩相关问题
- **ISP 阶段关闭其他串口**：装载 ramrun 之前先 `CMD 0x20`(Param1=`0x40`) 切到 CPM 窗口，
  再 `CMD 0x31`(`0x40`,`0x4C`,`FF B3 F3 FF`) 写 `IPSCGTCR`，关掉 UART1/2/3/5 的时钟门控，
  避免 PCBA_TYPE2 板子上多出的串口干扰下载口
  - 出处：LuaTools `ccm4211_isp.py` 提交 `eea0ca2`（2026-10-14）
  - **best-effort**：无 ACK 只记日志并继续，退化为改动前的流程，保证对已验证的
    Air1601/1602 不引入回归；如需回退，删掉 `close_other_uarts_before_ramrun` 的调用即可
- **不移植 LuaTools 的「关串口后 close/reopen 到 1M」**：与 CH343 原地切波特率的既定修复冲突
- 文档：`docs/ccm4211-flash-protocol.md` 补 CPM/IPSCGTCR 命令表与位含义、
  分块压缩的载荷布局与 256KB 缓冲约束

#### XT804：QFlash 按扇区擦除，并修正命令帧 CRC

- **修正错误结论**：XT804 **支持按 4KB 扇区擦除**。此前依据开源
  `wm_tool.c` 判定「只有整片擦除」是错的 —— `wm_tool` 只调用了「全擦」一种用法，
  不代表命令本身不支持。厂商文档《2.6.1 命令列表》明确 QFlash 擦除命令 `0x32` 的数据段为
  `struct { uint16_t index; uint16_t count; }`，`index` 的 bit15 = 0 即 **Sector（4KB）擦除**，
  bit15 = 1 为 Block（64KB）擦除。交叉印证：secboot 反编译源码
  （`luatos-soc-air101/decompile/secboot_flash.c`）的 `flash_erase_sector()` 发 SPI NOR `SE`(0x20)、
  `flash_erase_range()` 按 `>> 12` 逐 4KB 扇区循环；SDK `INSIDE_FLS_SECTOR_SIZE = 0x1000`
- `flash raw` 在 XT804 上启用 `--erase`，走 ROM 原生命令，4KB 精确、不波及其他扇区。
  `--addr` 与 `--len` 都需 4K 对齐；擦除范围就是请求的扇区数
- **新增 `build_rom_cmd()`：用推导出的帧规则现算 ROM 命令帧，取代硬编码字节常量。**
  规则：`[0x21][len][0x00][crc16_lo][crc16_hi][cmd][data...]`，
  `len = 2(CRC) + 1(cmd) + len(data)`，`crc16` 为 **CRC16-CCITT-FALSE**
  （poly `0x1021`、init `0xFFFF`、不反转），覆盖 `[cmd] + data`、**小端存放**
- **修复波特率命令 CRC 错误**：原先 `CMD_BAUD_921600` / `CMD_BAUD_1000000` 的 CRC 字节
  被抄错（`5d 63` / `7e 1a`，正确为 `5d 50` / `5e 3d`），这两档波特率会被 ROM 回
  `R`（命令校验错）。同时区分了 ROM 命令用的 `crc16_ccitt_false()`（init 0xFFFF）与
  XMODEM 数据块用的 `crc16_ccitt()`（init 0），两者混用会静默失败
- 新增回归测试 `rom_命令帧与厂商文档一致`：把厂商文档给出的全部 13 条命令逐字节比对
- 波特率非法值（文档支持的 115200/460800/921600/1000000/2000000 之外）提前拒绝
- 擦除应答改为识别 ROM 错误码并翻译成可操作提示（`R` 命令校验错 / `S` 命令参数错 /
  `T` 获取 FT 参数失败 / `N` FLASH ID 自检失败）
- `raw` 与 CLI 的擦除提示文案按 `RawChip::erase_aligns_down()` 区分：
  BK7258/CCM4211 是「向下对齐整块擦」，XT804 是「按扇区精确擦」，不再张冠李戴
- 文档：重写 `docs/air6208-flash-protocol.md` 的 ROM 命令集章节（帧格式、完整命令表、
  QFlash 擦除结构体、ROM 错误码表），并标注旧结论的来源问题；
  `docs/flash-raw-design.md` / `README.md` 能力对照表同步更新

##### 真机实测（Air6208 V2001，CH340 COM12）

- **只读探针**确认帧格式与 CRC 规则在真机上成立：
  - `0x3C` → `FID:0B,17`，按厂商容量编码 `2^0x17` = **8MB**，与分区布局吻合
  - `0x3E` → `R:8`（ROM 版本 8）；`0x3B` → `ERR:C`（C = 正常，说明此前命令均通过校验）
  - `0x38` 读 MAC 回 `T`（获取 FT 参数失败）——与官方 `wm_tool` 把自己
    的 `wm_tool_query_mac()` 注释掉一致，非本实现的帧问题
- **波特率 CRC 修复验证**：460800 / 921600 / 1000000 / 2000000 四档全部切换并重新
  XMODEM 同步成功（修复前 921600 与 1000000 两档 CRC 错误）
- **`flash raw --erase`**：在 fs 分区尾部 `0x087E0000` 擦除 2 个扇区，
  ROM 返回 `CCC` 成功，随后 XMODEM 回写 8KB 全流程完成
- **整体刷机**：`flash run` 擦除扇区 `2..512`（510 × 4KB）+ 传输 1979 个 XMODEM 块
  + 复位，日志显示 `Flash completed successfully`，设备正常启动并运行测试脚本
- ⚠️ **无法验证擦除范围精度**：XT804 既没有 ROM 读回命令（厂商命令表 11 条里没有读类命令，
  只有 MAC/ID/版本/错误码），固件也未向 Lua 暴露 `flash` 模块（`app/port/luat_flash_air101.c`
  的 `luat_flash_read` 未注册进任何 `luaL_Reg`）。因此「擦除是否精确不越界」只能靠
  帧构造的正确性与厂商文档保证，无法像 BK7258 那样做 guard-band 实测。

#### `flash raw`：任意 Flash 地址刷机（Air8101 / Air1601）

- 新增 `luatos_flash::raw` 抽象层：`RawFlashDevice` trait 只描述「任意地址擦/写/校验/复位」，不含任何协议实现，护栏校验与「擦→写→校验→复位」公共流程集中在该模块，芯片协议实现留在各自模块
- 新增 `luatos-cli flash raw --soc --port --addr --file [--erase] [--verify] [--force] [--flash-size] [--no-reboot]`，绕过 `info.json` 分区定义按地址直接擦写。适用于单独补刷分区表覆盖不到的外置资源（如 `include.txt` 声明了 `LUAT_FONT_ADDRESS` 但 `.soc` 内缺字库文件）
- BK7258 复用 `erase_range` / `write_sector_4k` / `check_crc`；CCM4211 复用 `soc_download_file` / `FLASH_ERASE_BLOCK` / `CHECK_CODE`。均未新增协议帧解析
- **护栏**（全部在连硬件之前生效，不占用串口）：bootloader+core 区间默认拒绝写入需 `--force`、BK7258 写入地址强制 4K 对齐、`--flash-size` 容量越界检查、空文件拒绝
- **校验能力如实区分**：CCM4211 用 `CHECK_CODE` 回读设备端 MD5 可真校验；BK7258 早期只记录设备端 CRC32，现已补齐 SDK 的 `FLASH_CMD_READ`(0x08) / `FLASH_CMD_SECTOR_READ`(0x09) 真读回通道，`--verify` 改为主机端逐字节比对，不一致时给出双方 MD5 与首个差异字节位置；XT804 无读回命令，不支持 `--verify`。三颗芯片中仅 BK7258 提供 `flash dump` 读回
- 新增 `docs/flash-raw-design.md`，并在 `docs/air8101-flash-protocol.md` / `docs/ccm4211-flash-protocol.md` 补充 raw 路径与能力边界

### 变更

#### `flash` 刷脚本支持 `--luac-debug`

- `flash run` / `flash script` / `flash test` 新增 `--luac-debug 0|1|2|99`（默认 `99`=全部），控制 `--script` 目录编译成 LuaDB 时的调试信息保留级别。此前该级别被硬编码为 `99`，导致带完整调试信息的较大脚本集超出脚本分区（如 Air780EHM 512KB 分区装不下 572KB 镜像），只能报「脚本镜像大小超过分区容量」；降到 `0`/`1` 可显著缩小镜像
- 补齐 BK7258 / XT804 / SF32LB58 后端的调试级别透传，修复参数被接受却仍按 SOC 配置编译的问题；原有 Rust 刷机入口保留并继续遵循 SOC 配置，新增可选调试级别覆盖入口供 CLI 使用
- 三个命令在参数解析时严格校验 `0/1/2/99`，非法值直接报错，不再静默回退为 99
- XT804 的 `flash run/test --script` 在连接硬件前明确拒绝，提示使用独立 `flash script`；避免未实现的覆盖路径静默丢弃用户脚本
- 新增 CLI 合法/非法级别解析、BK7258 编译参数透传、XT804 镜像大小与不支持组合的回归测试
- 合并后的 release 版在 Windows + Air780EPM V2054 上完成脚本 99 档烧录与 0 档 `flash test` JSONL 闭环（PASS），并恢复 SOC 自带脚本；全工作区测试与 clippy 同时覆盖 SF32LB58 feature。macOS 专项实机测试仍待相应主机验证
- `trun` 保持现有编译策略，暂不暴露该开关

#### 资源分区格式改为帧化 romfs（需配套新固件）

- `flash flash-res` 写入资源分区的镜像从**原始 Luadb** 改为**标准 romfs（`-rom1fs-`，与核心 `tools/romfs/mkromfs.py` 逐字节一致）**，并按 BK CRC 每 32 字节数据 + 2 字节 CRC 帧化；设备端经 CPU flash 窗口指针直读镜像（`luat_fs_mmap` 零拷贝可用），不再把资源拷入 RAM。**必须使用固件侧已支持 romfs 挂载的新固件**，旧固件会因元数据不匹配直接报错
- SOC 元数据：`rom.fs.res.type` 只接受 `"romfs"`（旧值 `"luadb"` 报错 "Resource partition type must be romfs"），`bkcrc: true` = 帧化、`false` = 不帧化的裸 romfs；`bkcrc` 缺失同样报错。`soc info` 改为按实际字段打印 `Res Addr: 0x006D7000  (1088 KB, romfs, bkcrc=true, payload 1024 KB)`
- 容量：帧化后净载荷上限 = `size / 34 * 32`（约 5.9% 的容量用于 CRC 帧），超容量镜像仍在连接串口前拒绝
- 新增打包限制与告警：单级文件名 ≤ **64 字节**（超限直接报错），旧 Luadb 资源路径的 31 字节名与 1–1024 文件数限制随格式一并取消；目录最多 **4 层**，第 5 层及更深的文件打印 `Skipped (目录深度超过 4 层): <路径>` 告警后跳过（不报错）
- 测试与文档：`tests/air8101_resource_download/` 生成脚本与验收脚本改为 romfs 口径（干净镜像 1MiB，帧化后 1114112 字节正好填满临时布局的 1088KiB 资源分区）

#### EC718（Air8000/Air780x）刷机端口识别修复（macOS/Linux）

- 修复 macOS/Linux 下 `serialport` 上报的是 CDC **数据接口号**（3/5/7）而非通信接口号（2/4/6），导致 x.2 SOC/DIAG 口始终匹配失败、回退到首个同 VID 端口（常是用户 AT 口 x.6），`AT+ECRST` + DIAG `7E 00 02 7E` 无法触发下载模式重启，刷机在等待 30s 后超时
- `find_ec718_port_by_interface` 现同时接受 `target` 与 `target + 1`（通信/数据接口交替占用 2..=7，不会冲突）；macOS 同时暴露 `/dev/cu.*` 与 `/dev/tty.*` 时优先 `cu`（打开不等载波，更稳定）
- `auto_enter_boot_mode` 将 `--port auto` / 空串归一为「未指定」，避免进入下载模式失败后回退去打开名为 `auto` 的设备

#### SF32LB 系列改为默认关闭（feature 裁剪）

- `luatos-cli` / `luatos-flash` 的 `sf32lb52`~`sf32lb58` feature **默认全部关闭**，默认构建不再编译 SF32LB 刷机代码，`sftool-lib` 依赖变为 optional；release exe 由 9.60 MiB 降至 7.00 MiB（省约 2.6 MiB）
- 需要 SF32LB 刷机时显式开启：`cargo build --release --features sf32lb58`（8.27 MiB）
- `sf32lb52/55/56/57` 为纯 stub 数据 feature（供外部工具使用），刷机代码仅随 `sf32lb58` 编译（luatos-soc 把 sf32lb52~58 全部映射到 Sf32lb58 族，刷机实现固定使用 SF32LB58）
- feature 未启用时：`flash run/script/clear-kv` 遇到 SF32LB SOC 给出明确错误提示；`guide models` 不列出 SF32LB 条目
- `luatos-mcp` 改为 `luatos-flash` 的 `default-features = false`，避免 workspace 构建时 feature 统一导致 SF32LB 被隐式拉入

### 重构

- 全仓排版按 rustfmt 1.10.0 归一化（`cargo fmt --all`）：`cmd_guide.rs`、`luatos-log/src/lib.rs`、`luatos-log/src/printf.rs` 等此前按旧版 rustfmt 排版的文件已更新，`cargo fmt --all -- --check` 现全仓通过
- `ccm4211` 的 ramrun 加载逻辑（`ramrun.bin` → 同目录 `ccm4211_ramrun_default.bin` 回退）抽取为 `load_ramrun_data()`，消除 `flash_script_ccm4211` 与 `erase_partition_ccm4211` 中的重复实现
- `bk7258` 的 `reboot_and_close` 拆出 `reboot_port()`（不含关串口），供 raw 路径借用句柄调用，行为与原路径一致

### 维护

- 适配 Rust 1.99.0 工具链：修复 clippy 新增 lint `chunks_exact_to_as_chunks`（`sftool-lib/src/common/sifli_debug.rs`，`chunks_exact(4)` 改为 `as_chunks::<4>()`）
- CI action 版本更新：`actions/checkout` v6 → **v7**（v7 默认拒绝 checkout fork PR 代码，v6 及更早版本已在 2026-07-20 回移植同等防护）、`codecov/codecov-action` v4 → **v5**；`actions/cache` 保持 v5（已是最新）。Rust 工具链继续用 `dtolnay/rust-toolchain@stable` 跟随最新 stable

### 新增

#### `flash raw` 支持 XT804（Air6208 / Air101 / Air103）

- `flash raw` 芯片族扩展到 XT804。写入机制与 BK7258/CCM4211 不同：XT804 没有
  「写 N 字节到地址 M」的原语，只有 XMODEM-1K 整镜像传输，**写入位置由我们发送的
  镜像头 `run_img_addr` 字段决定**（官方 `wm_tool` 以 `-ra run_address` 暴露同一机制，
  见 `wm_sdk_w800/tools/w800/wm_tool.c`）。使用 `img_type=1` 分区镜像配置
  （`img_header_addr = 0x20008000` 落 SRAM，不占 flash 槽位），行为与 `flash script` 一致
- 新增 `RawChip::Xt804` 与能力声明 `supports_erase()` / `supports_read()` /
  `supports_digest_verify()`，以及连硬件前生效的 `check_capabilities()`
- XT804 的能力边界（后续版本已修正擦除一项，见下条）：
  - `--verify` 被拒 —— 无读回/CRC 命令，无法判定写入结果
  - `flash dump` 不支持 —— 无读回命令
- 写入地址要求 1024 字节（XMODEM-1K 块）对齐；bootloader+core 区间
  `[0, script_addr)` 默认受保护需 `--force`
- 修正 `docs/air6208-flash-protocol.md`：旧文档写 `script_addr: 0x200000` 与实际不符。
  V2001 Air6208 实测为 `script_addr=0x08430000`、`fs_addr=0x084B0000`(3328KB)、
  `kv_addr=0x08420000`(64KB)，已补入分区布局表并提示以 `soc info` 为准；
  同时补上 bootloader 完整命令集（来源 `wm_tool.c`）

#### `flash dump`：读回任意 Flash 区间到文件（Air8101）

- 新增 `luatos-cli flash dump --soc --port --addr --len -o`，只读导出任意区间。
  不触碰受保护区间，因此不需要 `--force`；输出打印区间 md5 便于比对
- 从 Beken SDK `cp/components/bk_download/dl_protocol.h` 确认 BK7258 存在读命令
  `FLASH_CMD_READ`(0x08) 与 `FLASH_CMD_SECTOR_READ`(0x09)，并真机验证可用。
  **本仓库协议文档此前未覆盖这两个命令**，`docs/air8101-flash-protocol.md` 已补齐
  （含 LEN 含 CMD 字节、应答头布局等易错点）
- **Air8101 的 `--verify` 从「只记录设备端 CRC32」升级为真校验**：改为读回 flash
  逐字节比对，比对失败时报错给出首个差异字节位置。`CMD 0x10` 的 CRC32 仅保留作
  排障诊断。同时移除了此前「BK7258 无法校验」的 CLI 告警
- `RawFlashDevice` 新增 `read()`：Air8101 支持；CCM4211 明确报错（实测
  `GET_FLASH_DATA` 无应答，该协议无读回通道）
- 读取采用「先读 11 字节应答头、按 LEN 精确取 body、失败重试」；`SECTOR_READ`
  突发读失败时自动降级为 16 次 `READ` 小包读。原因是实测 2Mbps 下 4111 字节的
  突发应答会随机丢尾部字节（`4109/4111`、`4096/4100`）

### 修复

- `flash raw` 在 CCM4211 上新增**擦除对齐预检**。真机实测发现 `FLASH_ERASE_BLOCK` 会向下对齐到 256KB 块边界整块擦除，此前 CLI 在连通硬件前不拦未对齐地址，用户擦 4KB 实际会连带清掉整块 256KB（包含未请求的下方数据）。现在连硬件前即拒绝未对齐的 `--erase` 地址，并在报错中指出会被连带擦除的具体区间；已对齐时也会提示实际擦除量远大于写入量

### 真机验证（Air1601 / Air8101，2026-10）

在 CH343/COM23、`+HW: Air1601_A11`、固件 `LuatOS_V1027_Air160X` 上完成 CCM4211 侧验证，
新增两个 `#[ignore]` 探针（CI 不跑，需接真机并显式 `--ignored`）：

- `hw_probe_raw_capabilities`：确认 `CHECK_CODE` 回读 MD5 与主机侧**完全一致**（真校验可用）；
  `block_len = 262144`(256KB)；**`GET_FLASH_DATA`(0x06) 无应答** —— Air1601 目前无可用 flash 读回通道，
  该芯片上无法实现 `flash raw dump`
- `hw_measure_erase_granularity`：实测擦除范围**正好一个 256KB 块**，且对块内非对齐地址同样向下取整
  整块擦除（对 `0x14701000` 发命令会连带清掉 `0x14700000`）

以上结论已回填 `docs/flash-raw-design.md` 与 `docs/ccm4211-flash-protocol.md`。

在 CH340/COM12 上完成 Air8101(BK7258) 侧验证（固件 `LuatOS-SoC_V2015_Air8101.soc`，
`script_addr = 0x40d000`），新增 `hw_probe_bk7258_read` 探针（`#[ignore]`，CI 不跑）：

- `FLASH_CMD_READ`(0x08) 与 `FLASH_CMD_SECTOR_READ`(0x09) 均可用，status=0x00，
  地址回显正确，能读回 4096 字节
- 首次探测两个命令都返回 `PACK_LEN_ERROR`（只收到 15 字节头）。原因是**帧内 LEN
  包含 CMD 字节本身**（handler 收到 `cmd_len - 1`），LEN 各少 1。该易错点已写入
  `docs/air8101-flash-protocol.md`
- 写入 → 读回 → dump 端到端逐字节比对：4096 字节 **0 差异**，MD5 与主机侧一致
- 多扇区连续 dump（0x3000）、非扇区对齐 dump（0x1800，含 CMD 0x08 小包降级路径）
  均验证通过
- **擦除精确性**：写入三个相邻标记扇区后只重刷中间一个，dump 确认左右邻居
  **0 字节差异** —— 与 CCM4211 的整块擦除形成明确对比

**至此两颗芯片均完成真机验证**，结论已回填 `docs/flash-raw-design.md` 与两份协议文档。

在 CH340/COM12 上完成 Air6208(XT804) 真机验证（`LuatOS-SoC_V2001_Air6208_101.soc`，
`script_addr=0x08430000`）：

- 四道护栏均在连串口前生效：`--erase` 被拒（整片擦除变砖）、`--verify` 被拒
  （无读回命令）、非 1024 对齐被拒、写 bootloader 区被拒
- 真机写入成功：XMODEM 传 5 块（64 字节镜像头 + 4096 字节负载）
- 对三个**不同**地址（`0x08430000` script、`0x084B0000` FS、`0x084F0000` 无分区地址）
  均传输成功，说明 bootloader 接受任意 `run_img_addr` 而非按固定分区表校验
- 测试后已恢复：脚本分区用 `flash script`、文件系统用 `flash clear-fs`

⚠️ **XT804 无法做字节级验证** —— bootloader 没有读回命令，只能确认「传输成功」，
无法确认「数据确实落在指定地址」。这是协议限制，不是实现取舍。

### 变更

#### 资源清单

- 资源清单首选地址切换为 `https://cdn18.luatos.com/files/files.json`（`cdn18.air32.cn` 清单滞后，会导致 `soc_script` 等资源 404）；保留旧域名与内网地址作为回退

#### Air8101 / BK7258 刷机

- 全量 / 脚本 / 文件系统操作一律走原生 ISP，**不再**在 `.soc` 含 `air602_flash.exe`（实为 SDK 打包的 `bk_loader.exe`）时优先拉子进程；该 exe 在 Electron 无控制台环境下会挂起且无进度
- 写完后按 LuaTools `_reboot_and_close` 做 RTS+DTR 拉高 500ms 再关口；只关串口会让 Air8101 停在 ROM 下载模式（黑屏）
- `--script` 目录改为递归收集（跳过 `.git/.svn/.hg`）；LuaDB 仍按文件名（basename）入包，同名后者覆盖前者
- `flash run` 对 BK 的 `boot_log` 字段现为空数组（原生 ISP 不再抓文本启动关键字；SOC UART 为 0xA5 二进制）

#### 设备重启与日志口选路

- 通用 UART 重启由短 DTR 脉冲改为 RTS+DTR 同时拉 500ms（对齐 LuaTools；许多 CH340 板 RESET 接 RTS#）
- `--port auto` / 空字符串在 `device reboot` / `device boot` 视为未指定
- EC718 运行时重启优先对 USB SOC 日志口（x.2）发 DIAG：`7E 00 00 7E` 握手 + `7E 00 01 7E` 重启（921600，DTR/RTS HIGH）；找不到日志口才回退用户口（x.6）`AT+RESET` / `AT+ECRST`
- `log view-binary` 按**实际打开的口**选协议：仅当打开的是 EC718 USB CDC 日志口才 2M→921600 并走 0x7E HDLC；同机插着 4G USB 时 CH340 调试口仍保持用户波特率 + 0xA5
- USB CDC `--probe` 改为 `7E 00 00 7E`（打开打印通道）；CH340 / 非 CDC 仍发 0xA5 SOC 探测帧

#### 日志解码与 Windows 串口

- SOC 帧 `cmd != 0`（探测/读写应答）不再当日志行；去掉格式串尾随 `\r\n`，空消息丢弃
- Windows 日志口 `SetupComm` 收发队列提到 100KB、读缓冲 64KB，减轻 2Mbps RX overrun

### 修复

- **SOC 日志 V2（type 3）格式串不被替换**：CCM4211 / Air1601 正常应用打印走 `SOC_LOG_TYPE_V2`，此前只有 type 0 走 printf 参数还原，导致这类日志只显示格式串字面量。现 type 0/3 共用同一解码路径（二者 payload 布局相同，仅传输层不同）
- **SOC 日志 printf 宽度/精度修饰符静默失效**：`%08x` 不补零、`%.2f` 不截精度、`%5d` 不居右，且 `*` 宽度未被消费导致后续参数全部错位。现完整解析 `%[flags][width][.prec][length]conv`（含 h/hh/ll 收窄、`0` 标志对整数带精度时忽略、对浮点始终有效）；`%*s` / `%.*s` 按设备侧 dump 描述符（am_log.c `PUT_PARAMM` / `soc_dump()`，[4B 地址][4B 长度][数据]）扩展解析，`%.*s` 出字符串、`%*s` 出 hex dump；新增 `crates/luatos-log/src/printf.rs`，范围仅 SOC 链路（Air1601/CCM4211），EC718 / RDA8910 解码器未改动
- **Air1601 / Air1602（CCM4211）Linux 刷机**：CH343（`1a86:55d3`）在 ISP 波特率切换后关闭并重开串口会导致二次同步超时。现 ISP 的 115200→1Mbps 与 ramrun 后的 SOC 下载波特率切换均复用同一串口句柄，并在切换后清空驱动缓冲，覆盖全量刷机、仅刷脚本和分区擦除路径。

## [1.10.0] - 2026-08-31

### 变更

- `flash run --script` / `flash test --script` 在 **EC718** 与 **CCM4211** 上会覆盖 SOC 包内的 `script.bin`（此前参数会被静默忽略，设备仍跑固件自带脚本）
- **修复 luac 编译产物在 64 位宿主上不可加载**（`luatos-luadb`）：`ldump.c` 的长字符串 `size_t` 按宿主 `sizeof(size_t)`（x86-64=8 字节）写出，而字节码头声明 `size_t=4`（设备为 32 位 size_t），导致加载错位、报 `memory allocation error: block too big`（复杂含长字符串的脚本如 `libfota2.lua` 必现）。现固定按 4 字节写出并新增回归测试

#### 新增芯片支持（RDA8910 / Air724UG）

- 新增 `luatos_flash::rda8910` 模块：支持 Air724UG（UIS8910DM / RDA8910）分级下载刷机（ROM → FDL1 → FDL2 → Flash 分区），含 HDLC 帧/转义、ROM 阶段 CRC16 与 FDL 阶段 CheckSum 双校验算法、PAC 私有固件包解析（magic `0xFFFAFFFA`）
- `luatos-soc` 新增 `ChipFamily::Rda8910` 族（`uis8910` / `rda8910` / `air724ug` / `8910dm`）
- `flash run` / `flash script` 支持 rda8910 族；`flash run --script` 会覆盖 PAC 内 LUA 分区（与 EC718/CCM4211 一致）；`flash test` 明确提示暂不支持（FOTA 支持见下文）
- 提供 `load_fdl2_only` 调试接口 + `#[ignore]` 硬件测试：仅加载 FDL1/FDL2 到 RAM 并复位（不写 Flash 分区），可安全反复验证下载链路而不触碰 modem/factory 等关键分区
- `log view --port auto` 与 `flash run --tail-log-secs` 支持自动识别 RDA8910 运行模式 log 口（按 VID/PID + USB 接口号：0x4d11→x.6、0x4e00→x.2，对齐 luatools_py3 端口表；接口信息缺失时降级 AT 行为探测）；刷机后等待 log 口重新枚举再抓启动日志
- 新增协议文档 `docs/rda-flash-protocol.md`
- **修复 RDA8910 log 口日志解码**：`Rda8910LogDecoder` 此前只做可打印段提取，C 侧 `LLOGx(fmt, ...)` 日志的格式串参数（`%s`/`%ld`/`%x` 等）被整体丢弃，导致 `I/main LuatOS@%s base %s bsp %s 64bit` 这类开机日志只显示格式串字面量。现按 `luatos-sdk-rda8910` `osi_log.c` 的参数编码（`%s`→NUL 结尾 4 对齐字符串、整型→u32 LE、`%lld`/double→8 字节 LE）消费帧内二进制参数并做 printf 替换；新增传输层反转义（`5c ee/ec/a3` → `0x11`/`0x13`/`0x5c`，对齐 luatools_py3 `host_device.handle_data`）；过滤两类**不会误伤真实日志**的假阳性 `[DIWE]/` 标记：落在帧二进制 `sn/tick/tag` 头部的、以及落在 **fmtid 型帧**（tag 最高位 `TRACE_TDB_FLAG` 置位 + level≤5 + 字符可打印，帧内仅 fmtid+原始 u32 参数，如 CFW 组件的 `I/mCFW_GprsGetstatus`）参数里的

#### 芯片族统一建模（ChipFamily）

- 新增 `luatos_soc::ChipFamily` 枚举（Bk72xx/Xt804/Ccm4211/Ec718/Sf32lb58/Rda8910/Air6201/Unknown），`SocInfo::family()` 提供归一化映射；刷机/日志/FOTA/设备控制的分发点全部收敛到该枚举，消除各模块芯片字符串匹配不一致（如 `air8000m` 此前仅 device/量产 GUI 支持、CLI 刷机会报不支持，现已统一归入 EC718 家族）

#### FOTA

- `fota build` 新增 `--force-par`：EC7xx 差分时若底层固件相同，默认自动回落为脚本包；加 `--force-par` 强制走差分并拒绝回落（此前文档已描述该参数但代码缺失）
- 移除已失效的 `--soc-tools` 参数（`soc_tools.exe` 已被纯 Rust OTA 实现替代）
- **Air724UG(RDA8910) FOTA 支持**（`ChipFamily::Rda8910`，镜像 EC7xx）：差分（`--old`，AP 全量 + CP 差分）/ 仅脚本（`--script-only`），产物为 `.sota`，无 `--old` 且非脚本时报错提示提供 `--old`；依赖外部 `dtools`（`lzmare2`/`fotacreate2`，RDA 专用格式无法纯 Rust 复现），工具发现镜像 ec7xx
- `luatos-soc` 新增 `build_rda_sector_block`（`CoreUpgrade_SectorCalMD5Struct` 分区块）；差分时 `STDVersion[4]` 取旧包 CP 版本；格式源自 UIS8910 SDK 源码，经真实 V1009/V1007 `.soc` + Linux `dtools` 端到端验证（Sector MD5 == csdk.img MD5）
- `soc combine` 扩展支持 RDA8910：替换 PAC 内 `LUA`（脚本）条目并重打包（`luatos_flash::rda8910::rebuild_pac`，重算文件头 size/offset、pac_size、CRC16-ARC），EC7xx 仍为 flash 地址注入；`--addr` 改为可选（仅 EC7xx 需要）

#### flash test 退出码

- `flash test` 内部不再直接 `std::process::exit(1)`，改为返回 `Result<bool>`，由 CLI 层决定退出码（FAIL 仍为 1），为库复用与 MCP 集成铺路

#### 资源下载安全

- zip 解压增加路径穿越防护（拒绝 `..` 与绝对路径条目，防 zip-slip）
- 下载与清单抓取增加连接/读超时（15s/60s）与大小上限校验，防止挂起与恶意大文件
- 明文 HTTP 镜像源使用前输出中间人风险警告

#### Lua 编译器 helper 缓存健壮性

- helper 缓存目录支持 `LUATOS_CLI_HELPER_CACHE` 环境变量覆盖，并改为候选链（env → LOCALAPPDATA/XDG → temp），目录不可写时自动降级，不再因单个目录权限问题导致 luac 功能不可用

#### 日志与串口打磨

- 串口文本日志行缓冲增加 16KB 上限，防止无换行数据流耗尽内存
- 智能诊断 low_memory 规则收紧：仅匹配 `free mem` 前缀并支持 KB/MB 单位换算，消除误报
- 日志解析时间戳改为线程局部秒级缓存，降低每行日志的格式化开销
- `luatos_log_ffi` 输出字符串截断改为按 UTF-8 字符边界回退，避免 C 端收到无效 UTF-8

#### 内部 / CI

- 删除已移出 workspace 的 `crates/luatos-mfgui` 残留目录
- `flash run`/script/clear-kv 的 SF32 复位参数收敛为 `Sf32ResetArgs`（flatten），消除三处重复定义；Ctrl+C 处理器统一提取为公共函数
- 补齐 luatos-flash 协议模块硬件无关纯函数测试（帧编解码/CRC/头部布局/binpkg 解析等 11 个）
- 修正 README trun 示例（`--full-soc` → `--full`）与 ctx.json 监听描述（监听器已移除）

## [1.9.1] - 2026-08-10

### 变更

- fota build（EC7xx/EC618/Air8000 差分包）：新增差分包大小防御，从 mem_map.txt 解析 `FLASH_FOTA_REGION_LEN` 并减去 96KB 保留区作为上限，`delta.par` 超限直接报错（对齐 luatools_py3 06c2179）
- 资源清单首选地址切换为 `https://cdn18.air32.cn`（对齐 luatools_py3 2bc7e67）
- 修复 SOC/EC718 二进制日志解析遗漏 `printf` 的 `h`/`hh` 长度修饰符，`%hd`、`%hu`、`%hx` 等格式现在可正确还原，且不会造成后续参数错位

### 内部 / CI

- 从 workspace 移除 luatos-mfgui，精简 CI 依赖
- Release 产物新增 `aarch64-pc-windows-msvc`（windows-11-arm 原生编译）和 `aarch64-unknown-linux-gnu`（ubuntu-24.04-arm 原生编译）
- macOS 新增 universal 单文件包（`lipo` 合并 x86_64 + aarch64），同时保留按架构的包；luatos-log-ffi 动态库同样处理
- Release workflow 支持 `workflow_dispatch` 手动触发（仅构建验证，不创建 Release）

## [1.9.0] - 2026-07-08

### 变更

#### trun 单点调试子命令（取代 luatos-autotest-v2 开发期临时合成）

- 新增 `luatos-cli trun` 子命令（test run），一站式完成「testcase 解析 → 合成 (script.bin + 自动烧入 ctx.json + soc) → 刷机 → 抓日志 → 关键字校验」全流程
- 子命令：
  - `trun <name_or_path>` — 跑一个 testcase（默认行为，支持名称或路径）
  - `trun list [--luatos-root DIR] [--category CAT]` — 列出 LuatOS 仓库下所有 testcase
  - `trun validate <name_or_path>` — 校验 testcase 目录结构（不刷机）
- 关键参数：
  - `--soc FILE` 源 .soc（必填）
  - `--port PORT` 串口（必填）
  - `--luatos-root DIR` LuatOS 仓库根（默认从 CWD 向上找 `testcase/` 标记）
  - `--keyword KW` / `--fail-keyword KW`（可重复，逗号分隔）
  - `--full-soc` 冷路径：合新 soc 后刷整个固件（默认仅刷 script.bin）
  - `--keep-soc DIR` 保留合成的 script.bin / soc
  - `--ctx FILE` / `--full-ctx FILE` 三档 ctx.json 合并（base → local_ctx.json → --ctx；--full-ctx 短路）
  - `--smart` 启用 SmartAnalyzer 智能诊断（默认开）
- 退出码：`Pass → 0` / `Fail → 1` / `Indeterminate → 2` / `Error → 3`（Indeterminate 保留以兼容旧脚本；当前 trun 因不监听设备回调，不会产出 Indeterminate）
- JSON 输出新增字段 `verdict` / `test_id` / `keywords` / `fail_keywords` / `matched_fail_keywords` / `fast_failed` / `phase_durations_ms`
- 与 luatos-autotest-v2 兼容性：ctx.json 字段名（`test_id` / `runner_id` / `runner_mode` / `report_url` / `status_url` / `mqtt.*` / `wifi_ssid`）完全兼容；`test_id` 格式 `test_<unix_secs_base36>_<random_hex>` 一致；CLI 的 `runner_id` 用 `cli-<hostname>-<pid>` 后缀避免和 autotest-v2 真实 runner_id 冲突
- 新增 crate `luatos-testcase` (path crate, lib only) 承载 metas / ctx / discovery / lua_bin / hooks 独立可测逻辑
- 43 个新增单元测试覆盖 metas 解析、testcase 发现（explicit / 顶层 / 嵌套）、ctx.json 深合并、script.bin 构建、Python 钩子调用

##### trun 移除 ctx.json 回传监听器

- 删除 `crates/luatos-cli/src/cmd_trun_ctx_server.rs`（含 3 个集成测试）
- 移除参数 `--ctx-listen-port` / `--ctx-timeout` / `--no-listener`：当前实现里 listener URL 不会到达设备（ctx.json 未烧入 script.bin），server 起在 127.0.0.1 上永远收不到请求，只是把流程撑到超时
- 移除 `luatos-cli` 对 `tokio` / `axum` 的依赖（仅此一处使用）
- 移除 JSON 输出的 `listener` 字段
- 退出码映射收敛：`Indeterminate` 保留为枚举变体和退出码 2 但不再构造（`Pass=0` / `Fail=1`，`Indeterminate=2` / `Error=3` 为未来保留）
- 新增单元测试 `trun_run_removed_listener_args_rejected`：确认 `--ctx-listen-port` / `--ctx-timeout` / `--no-listener` 已被 clap 拒绝

##### trun 关键字匹配走真实 LogEntry 字段

- `trun run` 新增 `--match-field {message,raw,any,all}` 参数, 默认 `message`; 默认行为从"raw 字符串 contains"改为"在 LogEntry.message 上 contains"
- 默认走 `message` 字段而非 `raw`, 避免 bk72xx 文本日志 SOH+len+type 帧头在 raw 字节里污染关键字匹配
- `message` 模式剥掉帧头后干净匹配; `raw` 模式保留为降级路径
- `any` / `all` 模式在 message / module / level 三个字段上分别"任一命中"/"全部命中"
- `any` / `all` 注意: 单字符关键字 ("I"/"W"/"E"/"D"/"T") 会匹配 level 字段, 通常不是想要的
- 内部 API: `cmd_log::CaptureOutcome.lines: Vec<String>` 改为 `entries: Vec<LogEntry>`, `luatos_log::LogEntry` 显式 derive Clone
- 删除 `evaluate_keywords` 旧函数, 替换为 `match_keyword(entries, keyword, field) -> bool`
- 真机验证: V2017 soc @ COM7, default / raw / any(module="user.testrunner") / negative 四种 case 全部符合预期, boot_log_count 269~288, verdict 与 keyword 命中位与 brief 期望一致

##### trun 自动把 ctx.json 烧入 script.bin

- `build_script_image` 接受 `ctx: &serde_json::Value` 参数，内部调用 `write_ctx_to_temp` 写到临时目录后作为 `ctx_tmp_dir` 传给 `build_script_bin`
- 设备端 SDK 启动后可 `io.open("/ctx.json")` 拿到 `test_id` / `runner_id` / `runner_mode` / `local_ctx.json` 字段（mqtt.* / wifi_ssid 等）
- 阶段顺序调整：`ctx → build → flash → log_capture → finalize`，保证 ctx 在 build 之前就准备好
- `prepare_ctx` 返回值由 `String`（仅 test_id）改为 `CtxBuildResult`，上层既拿到 test_id 也拿到最终 value 用于烧入

##### trun 移除 process/ 子目录钩子（preprocess.py / midprocess.py）

- 删除 `crates/luatos-testcase/src/hooks.rs`（含 6 个测试）
- `ResolvedTestcase` 移除 `process_dir` / `preprocess_py` / `midprocess_py` 字段；discovery.rs 不再检测 `process/` 子目录
- `trun validate` 移除 `preprocess` / `midprocess` 输出行与 `has_preprocess` / `has_midprocess` JSON 字段
- 移除参数 `--python` / `--force-preprocess`
- 移除 `trun run` 的 preprocess 阶段、Phase::Preprocess、ArtifactSummary.ctx_json 字段、`run_preprocess` 函数
- 新增单元测试 `trun_run_removed_process_args_rejected` 确认 `--python` / `--force-preprocess` 已被 clap 拒绝
- 新增 `discovery::tests::ignores_process_directory` 确认 process/ 子目录被忽略（不阻断 testcase 解析）

##### trun Air8101 刷机策略与参数调整

- `--full-soc` 参数移除，改为 `--full`，语义更明确
- 新增 `--clear-fs`，刷机前擦除文件系统分区
- Air8101(BK72XX) 默认仅刷 script 分区，`--full` 才刷 base + script
- 保持 ctx.json 临时目录在刷机阶段存活，确保设备启动后可读取 `/ctx.json`

##### trun 分布式 Runner / 只刷机模式

- 新增 `--flash-only`，仅合成 + 刷机后返回，跳过日志抓取与关键字判定
- 适配分布式 Runner 场景：只负责烧录，PASS/FAIL 由其他节点判定
- `--flash-only` 全量刷机后显式执行 RTS 复位，确保新脚本从 flash 启动
- ctx.json 中 `test_id` / `runner_id` / `runner_mode` 优先使用用户传入值，便于 Orchestrator 统一分配

##### trun 日志抓取流式化与取消响应

- `trun run` 日志抓取接入 `cmd_log::capture_log_lines` 流式实现
- 支持关键字命中早退，命中后立即进入 finalize
- ctrlc 触发时通过 cancel / stop 传播立即终止日志抓取，避免等待超时
- ctrlc handler 二次注册改为容错，解决 trun 内部组合调用冲突

#### C ABI 导出 luatos-log（luatos-log-ffi）

- 新增 `luatos-log-ffi` cdylib crate，导出 `luatos_soclog_analyze()` 与 `pySoclogAnalyze()` 别名（与第三方 `pySoclogAnalyze` DLL 签名完全一致）
- 函数可解码 Air1601/CCM4211 SOC 二进制日志帧，支持**日志帧/命令帧双模式**：
  - 日志帧（`cmd==0`）：输出 `[device_time] L/module message` 文本
  - 命令帧（`cmd!=0`）：输出 raw payload 字节，并填充 `*address` 字段
- 错误码：0=OK、-1=CRC、-2=header 长度、-3=buffer 太小、-4=参数、-5=空数据、-6=截断
- 新增手写 C 头 `crates/luatos-log-ffi/include/luatos_log.h`（MSVC / gcc 兼容）
- 新增 C / Python ctypes 调用示例（`examples/c/demo.c`、`examples/python/demo_ctypes.py`）
- 新增文档 `docs/luatos-log-c-abi.md`，覆盖编译、调用、线程安全、已知限制
- 新增 `release.yml` 任务 `build-ffi`，4 个目标（windows-msvc / linux-gnu / darwin x64+arm64）产出 .dll/.so/.dylib 并打包
- `luatos-log` 内部改动（**不破坏 semver**）：
  - `crc16_soc_log` 由 `fn` 改为 `pub fn`
  - `SOC_LOG_CRC_TABLE` 由 `const` 改为 `pub const`
  - 新增 `pub struct SocLogFrameHeader { ms, tag, cmd, sn, msg_type, cpu }`
  - 新增 `pub struct SocCmdFrame { ms, address, len, cmd, sn, msg_type, cpu, payload }`
  - 新增 `pub enum SocFrame { Log(LogEntry, SocLogFrameHeader), Cmd(SocCmdFrame) }`
  - 新增 `pub fn SocLogDecoder::decode_one(data: &[u8]) -> Option<SocFrame>` (stateless 单帧入口)
  - 新增 `pub fn SocLogDecoder::decode_frame_with_header(data: &[u8]) -> Option<(LogEntry, SocLogFrameHeader)>`
- 单元测试：luatos-log 新增 5 个 decode_one 测试（35 → 35+5=40 tests），luatos-log-ffi 新增 9 个 c_abi 测试，全部通过

#### FOTA：新增 Air8101(BK72XX) 新格式包生成

- `fota build` 新增 `bk72xx/air8101` 分支：支持新格式**全量**与`--script-only`脚本包生成
- 新增 `luatos_soc::ota` BK72XX 打包实现：脚本包（1KB 头 + BK CRC16）与全量包（RBL + 固定 gzip 头 + AES256-CBC）
- 新增文档 `docs/air8101-fota-format.md`，沉淀 Air8101 新格式结构说明
- 更新 OTA/型号/README 文档，补充 Air8101 FOTA 用法与支持矩阵
- 同步 `refs/soc_files/` 到最新样本集合（含 `LuatOS-SoC_V2015_Air8101.soc`、`LuatOS-SoC_V1021_Air1602.soc`）

#### FOTA：EC7xx / Air8000 / Air780E 差分自动回落

- 当 `--new` 与 `--old` 的 binpkg entry 集合（剔除 `name == "script"` 的 entry 后）`(name, addr, flash_size, img_size)` 元数据完全一致时，CLI 自动跳过 FotaToolkit 差分，改走 `--script-only` 路径，`log::warn!` 提示已回落
- 新增 `--force-par` 关闭自动回落，强制走差分 FOTA（供调试/边缘场景使用）
- `luatos-soc` 新增 `binpkg_diff` 模块：公开 `BinpkgDiff` 枚举与 `compare_binpkg_underlying()` 函数；`combine::EntrySpan` 提升 `pub` 并增 `flash_size`/`img_size` 字段供下游复用
- 边界：luadb-in-AP 形态（`rom.fs.script.offset == 0`，脚本嵌入 `ap` entry）下无独立 `script` entry，`ap.img_size` 变化自然被识别为"底层不同" → 走 FotaToolkit 差分（无需特例）
- 检测失败（binpkg 不可读、单边无 entry 等）一律 `bail!` 报错，不静默走错路径
- 单元测试：`luatos-soc::binpkg_diff` 9 个、集成测试 `cmd_fota` 5 个（含 3 个新 auto-fallback 用例）全部通过
- 文档：`docs/ota-guide.md` 新增"EC7xx 差分 FOTA 自动回落"小节；`docs/models/air8000-ec7xx.md` 推荐命令补充；`README.md` 功能特性 + 快速开始同步

#### flash test 关键字判定与失败诊断增强

- `flash test` 关键字默认策略收敛：未传 `--keyword` 时默认 `LuatOS@`，显式传入时仅按传入关键字判定
- 修复 Air1601/Air1602 `flash test --script` 被忽略的问题：现在会在全量刷机后覆盖脚本分区，再进行关键字判定
- 新增 `--fail-keyword`（可重复）用于快速判 FAIL：命中任意一项立即失败；未传时不启用快速失败判定
- `flash test` 结果为 `FAIL` 时，文本输出新增 `Missing keywords` 汇总，便于快速定位未命中项
- JSON/JSONL 结果新增 `missing_keywords` 字段，便于 MCP/自动化流程直接消费

#### flash script 支持预编译 script.bin

- `flash script --bin <path>` 新增直接烧录预编译脚本镜像能力，跳过 Lua 编译与 LuaDB 打包
- 适用于 Luatools 等外部工具生成的 `.script.bin`，或 `trun --keep-soc` 保留的脚本镜像
- 当前支持 chip：`ec7xx` / `air8000` / `air780epm` / `air780ehm` / `air780ehv` / `air780ehg` / `air1601` / `air1602` / `ccm4211`

#### AI 工具调用友好性改进（文档拆分 + 型号帮助 + 刷机后日志续接）

- **README 按型号拆分**：首页改为轻量索引，新增 `docs/models/*.md` 型号文档，按 Air1601/Air8000/Air8101/Air6208/SF32 分流
- **`--help` 二级菜单入口**：顶层帮助新增型号导航提示，新增 `guide models` / `guide model --model <型号>` 输出推荐命令与文档位置
- **刷机后继续监听日志**：`flash run` 新增 `--tail-log-secs`，按芯片自动选择日志模式与波特率，降低启动日志丢失概率
- **命令逻辑抽象**：提取日志模式判定 `resolve_log_mode` 与脚本镜像构建共享逻辑，减少 `cmd_flash` / `cmd_log` 重复代码

#### 日志采集新增 RTS 复位触发

- `log view` / `log view-binary` 新增 `--rts-reset` 参数
- 打开串口后通过 RTS 脚复位模组，再采集开机日志，便于捕获完整启动输出
- `luatos-serial` 新增 RTS 复位 helper，供 CLI / GUI / MCP 复用

#### Air1602 (CCM4211) 刷机/日志别名支持

- 将 `Air1602` 作为 `Air1601 / CCM4211` 的别名接入刷机、分区操作、闭环测试、日志探测、FOTA、设备控制、GUI 与 MCP 工具
- `luatos-soc` 的芯片默认位宽与 LuaTools 项目导入/向导识别同步支持 `air1602`
- 更新 `README.md`、`docs/ccm4211-flash-protocol.md`、`docs/dev-hardware-env.md`，统一说明 Air1602 与 Air1601 刷机行为一致

#### 量产刷机 GUI 升级 egui 0.34.1

- 将 `luatos-mfgui` 的 egui/eframe 从 0.27 升级至最新稳定版 **0.34.1**
- 适配 0.34 API 变更：
  - `eframe::App` 必须实现方法改为 `fn ui(&mut self, ui, frame)`（原 `fn update` 已废弃）
  - 非绘制逻辑（worker 轮询、`request_repaint`）迁移到 `fn logic(&mut self, ctx, frame)`
  - `font_data` HashMap 值类型改为 `Arc<FontData>`，字体插入语句更新
  - `AppCreator` 返回值改为 `Result<Box<dyn App>>`，入口处加 `Ok()`
- 更新 `docs/mfgui-dev-notes.md`，记录 0.27→0.34 迁移要点与 rsproxy.cn 镜像配置方法

### 新增

#### 量产刷机 GUI（luatos-mfgui）

新增独立图形界面工具 `luatos-mfgui`，基于 egui 纯 Rust 实现，单可执行文件，适合生产线量产刷机使用。

- **窗口标题** 含版本号：`合宙简易量产刷机程序 v{版本}`
- **固件选取** — 浏览对话框选取 `.soc` 固件文件，自动解析芯片类型和版本号
- **串口选取** — 下拉框 + 刷新按钮；EC718/Air780 系列自动通过 USB VID 检测，无需手动选串口
- **开始/停止** — 开始刷机与中途取消，状态机保证操作互斥
- **进度条 + 日志** — 实时显示刷机阶段和百分比，彩色日志滚动显示（最多 500 行）
- **全芯片支持** — 覆盖 BK7258、XT804、CCM4211、EC718、SF32LB58 五大芯片系列
- **18 个单元测试** — 覆盖串口需求判断、启动条件校验、日志截断、状态重置、消息转发等逻辑
- **CJK 字体支持** — 启动时自动加载 Windows 系统字体（微软雅黑 → 宋体 → 黑体），确保中文正确渲染

### Bug Fixes

#### testcase metas.model 接受整数 ID 数组

- 修复 `metas.model` 字段仅支持字符串数组，导致产线配置使用整数模组 ID 时解析失败
- 现在 `model` 同时兼容 `string` 与 `integer` 元素，与产线约定一致
- 新增单元测试覆盖整数 ID、混合类型等场景

#### Air1601 (CCM4211) SOC 下载数据块参数修复，兼容 V1013 固件 6M 波特率

- **修复 `soc_download_file` 数据块参数** — 移除基于波特率的条件判断（旧代码在 >2M 时使用 400 字节子块/100ms 超时），统一改为 3KB/100ms，与 Python 参考实现 (`efe356f`) 保持一致
- **兼容 V1013 SOC 文件** — V1013 新版 Air1601 固件下载波特率从 2M 升级至 6M（`download.force_br=6000000`），KV 分区地址迁移至 `0x101F0000`；SOC 文件内置 `ramrun.bin`（优先使用），以上均由程序自动识别，无需额外配置
- **不影响 V1009** — V1009 SOC 文件（2M 波特率）行为与修复前完全一致

#### SF32LB58 `flash clear-kv` KV 区清除支持（luatos-flash + luatos-cli）

- **`flash clear-kv --soc <path> --port <port>`** — 支持 SF32LB58 通过 sftool-lib `erase_region` 擦除 KV（Key-Value）分区，需 info.json 中 `rom.fs.kv` 包含 `offset` 和 `size` 字段
- **`--auto-reset` / `--baud` 支持** — `clear-kv` 子命令新增 `--baud`、`--auto-reset`、`--dtr-boot`、`--rts-reset`、`--reset-ms`、`--boot-wait-ms` 参数，与 `flash script` 命令完全对齐，支持 CH340X 改装硬件一键进入/退出 ROM BL
- **进度上报** — 清除过程全程上报进度（prepare → erase → done），支持 JSON 格式输出

#### SF32LB58 刷机波特率协商支持（sftool-lib 本地化 + luatos-flash + luatos-cli）

将 sftool-lib 纳入 workspace 本地管理（`crates/sftool-lib/`），通过 `[patch]` 覆盖 git 依赖，支持对底层协议库独立修改。

- **实现 `set_speed`** — 修复 `SF32LB58Tool::set_speed` 原为 `todo!()`，现委托 `SpeedOps`：发送 `burn_speed` 命令后切换串口波特率，并等待 `msh >` 确认
- **`flash run --baud <N>`** — 全量刷机时，ROM BL 仍以默认 1M 连接，stub 加载完成后协商至指定波特率再传输固件
- **`flash script --baud <N>`** — 脚本区刷写同样支持波特率协商
- **CH342K 支持 3M** — CH342K USB 转串口最高支持 3Mbps，推荐值 `--baud 3000000`
- **向后兼容** — 不加 `--baud` 时行为完全不变，保持 1M

#### SF32LB58 (Air8101/SF32) CH340X 增强 DTR 一键下载支持（luatos-flash + luatos-cli）

通过改装 CH340X 6# 脚（外接 4.7kΩ 下拉电阻）启用增强 DTR 模式，实现 SF32LB58 一键自动进入/退出 ROM BL，无需手动短接 MODE 跳线。

- **`flash run --auto-reset`** — 全量刷机前自动控制 DTR（BOOT0）/ RTS#（RESET）进入 ROM BL，刷机后自动恢复正常运行
- **`flash script --auto-reset`** — 脚本分区刷写同样支持自动复位序列
- **DTR/RTS 电平可配置** — 新增 `--dtr-boot <high|low>`、`--rts-reset <high|low>` 参数，支持调试不同极性的硬件接法
- **时序可调** — 新增 `--reset-ms <N>`（复位脉冲宽度，默认 100ms）、`--boot-wait-ms <N>`（进入 boot 后等待时长，默认 500ms）
- **默认值修正** — `--dtr-boot` 默认值由 `high` 修正为 `low`（实测 DTR LOW 时 BOOT0 有效，符合 CH340X 改装电路实际行为）
- **向后兼容** — 不加 `--auto-reset` 时行为完全不变，仍需手动操作 MODE 跳线
- **下载口与日志口统一** — 最新版 LuatOS-SF32LB58 固件下载口和日志口为同一串口，刷机和查看日志无需切换端口
- **协议文档** — 更新 `docs/sf32lb58-flash-protocol.md`，修正 DTR 极性说明，补充统一串口说明

#### 刷机进度步进控制（luatos-cli）

- **`flash --progress-step <N>`** — 控制进度输出频率，默认每 10% 输出一次，范围 1~50%
  - 新阶段切换（Connecting → Erasing → Writing 等）始终输出，无论步进值
  - `done` / `error` 事件始终输出
  - 适用于所有 flash 子命令：`run`、`script`、`clear-fs`、`flash-fs`、`clear-kv`、`ext-flash`、`ext-erase`、`test`

## [1.8.1] - 2026-05-30

### 变更

#### flash test 快速判 FAIL 支持

- 新增 `--fail-keyword`（可重复）用于快速判 FAIL：命中任意一项立即失败；未传时不启用快速失败判定
- `flash test` 结果为 `FAIL` 时，文本输出新增 `Missing keywords` 汇总，便于快速定位未命中项
- JSON/JSONL 结果新增 `missing_keywords`、`fail_keywords`、`matched_fail_keywords`、`fast_failed` 字段，便于 MCP/自动化流程直接消费
- 修复 Air1601/Air1602 `flash test --script` 被忽略的问题：现在会在全量刷机后覆盖脚本分区，再进行关键字判定
- `flash test` 关键字默认策略收敛：未传 `--keyword` 时默认 `LuatOS@`，显式传入时仅按传入关键字判定

## [1.8.0] - 2026-04-26

### Features

#### SF32LB58 (Air8101) 刷机支持（luatos-flash）

基于 `sftool-lib`（纯 Rust 实现，Apache-2.0），无需 `ImgDownUart.exe`，跨平台支持。  
**实机验证通过**（2026-04-26，SF32LB58 开发板）。

- **`flash run`** — 全量刷机：bootloader(NOR) + ftab(NOR) + app(NAND) + script(NAND)
  - 分区：bootloader @ `0x1C020000`，ftab @ `0x1C000000`，app @ `0x68000000`，script @ `0x69800000`
  - 实测写入：44 KB + 11 KB + 579 KB，设备成功启动
- **`flash script`** — 仅刷脚本分区（NAND @ `0x69800000`），速度更快
- **ROM BL 进入提示** — `device_enter_boot("sf32lb58")` 打印 MODE 引脚 + RESET 手动操作步骤
- **进度适配** — `SifliProgressSink` 将 sftool-lib 结构化事件映射到 `FlashProgress` 回调

#### luatos-soc schema 扩展

- **`SocFileEntry` 结构体** — `{ name, file }` 表示多 bin SOC 中的单个文件
- **`SocRom.files`** — `Option<Vec<SocFileEntry>>`，支持 SF32 等多文件 SOC 格式
- **`SocDownload.ftab_addr`** — `Option<String>`，NOR Flash 分区表地址
- **`SocInfo::ftab_addr()`** / **`SocInfo::extra_file(name)`** — 新 helper 方法

#### pack_soc.py 修复（luatos-sdk-sf32lb5x）

- 补充 `bl_addr = "0x1C020000"`、`ftab_addr = "0x1C000000"`、`force_br = "1000000"`

## [1.7.0] - 2026-04-18

### Features

#### Air6208 分区操作完整支持 (luatos-flash)
- **修复 XMODEM block 3 CAN 问题** — `xmodem_transfer` 入口添加 `serial_drain`，清除 `sync_bootloader` 阶段积累的 stale `'C'` 字节
  - 根因：设备在 XMODEM 就绪阶段持续发送 `'C'`，旧实现未清空缓冲区，导致 block 3 前后发生脏 ACK 链式消耗，设备等待超时后发送 CAN 中止传输
  - 修复后与 `wm_tool.c` 的 `uart_clear()` 行为一致
- **`flash clear-kv`** — 清除 Air6208 KV 分区（64 KB / 65 blocks，实机验证通过）
- **`flash clear-fs`** — 清除 Air6208 文件系统分区（3328 KB / 3329 blocks，实机验证通过）
- **`flash flash-fs`** — 打包 LuaDB 并烧录到 Air6208 文件系统分区（3329 blocks，实机验证通过）

#### SOC 信息展示增强 (luatos-soc / luatos-cli)
- **`soc info` 新增 FS/KV 分区信息** — 文本模式输出 FS Addr / KV Addr，JSON 模式在 `data` 中携带 `filesystem` 和 `kv` 字段

### Features

#### 环境诊断 — `doctor` 命令 (luatos-cli)
- **新增 `luatos-cli doctor` 子命令** — 一键诊断开发环境
  - 7 项自动检查：串口检测、项目配置验证、SOC 固件读取、Lua 编译器测试、资源目录、脚本目录、CDN 连通性
  - 每项检查返回 ✅/❌ + 改进建议
  - 支持 `--dir` 指定项目目录（默认当前目录）
  - 支持 Text / JSON / JSONL 三种输出格式

#### 智能日志分析 — `--smart` 标志 (luatos-log / luatos-cli)
- **新增 `log view --smart` 和 `log view-binary --smart`** — 实时智能诊断
  - 14 条诊断规则：OOM、低内存、Lua 运行时错误、require 失败、看门狗复位、SIM 卡/网络、DNS 失败、供电异常、I2C/SPI 错误、文件系统、panic、栈溢出、重复重启检测
  - 流式分析：每条日志实时检测，命中时立即输出诊断建议
  - 会话结束时输出诊断摘要（统计 + 建议列表）
  - 有状态分析：追踪启动次数，检测循环重启

#### MCP Server 重构 (luatos-mcp)
- **查询类工具重构为库直调** — serial_list、soc_info、soc_files、soc_unpack、soc_pack、project_info、resource_list 直接调用库函数，无需 spawn 子进程
  - 响应速度提升：消除进程启动开销（约 100ms → <1ms）
  - 无需 luatos-cli 二进制在 PATH 中（纯查询场景）
- **新增 `project_wizard` MCP 工具** — AI agent 可通过非交互模式创建 LuatOS 项目
- **新增 `device_reboot` / `device_boot` MCP 工具** — 设备重启和进入 bootloader 模式（库直调）
- **新增 `doctor` MCP 工具** — AI agent 可诊断用户开发环境
- 硬件操作（flash、log）仍走子进程保证进程隔离

### Tests
- 新增 4 个 doctor 单元测试
- 新增 9 个 SmartAnalyzer 单元测试（覆盖 14 条诊断规则 + 去重 + 摘要）
- 测试总数从 136 增至 159

---

## [1.6.2] - 2026-04-13

### Features

#### 向导式项目创建 (luatos-cli / luatos-project)
- **新增 `project wizard` 子命令** — 10 步交互式引导创建 LuatOS 项目
  - 从 CDN manifest 自动拉取型号列表（含 fallback 预置列表）
  - 引导选择：模组型号 → 固件版本 → 项目模板 → COM 口 → soc_script 版本
  - 可选立即下载固件和 soc_script 扩展库
  - 可选 `git init` + 自动生成 `.gitignore`
  - 全参数时跳过交互（CI/脚本友好）：  
    `project wizard --name my-app --model Air8101 --template helloworld --no-git --no-download`
- **`project new` 省略 `--chip` 自动进入向导** — 对齐新手使用习惯
- **新增 `TemplateKind` 模板系统** — `helloworld` / `ui` / `empty` 三种模板
  - `helloworld`：标准 Hello World 入门模板
  - `ui`：AirUI 风格 UI 模板（仅 bk72xx/air6208/air101 芯片）
  - `empty`：空模板（仅生成配置和 README）
- **新增 manifest 缓存** — `MANIFEST_CACHE_TTL_SECS = 300`（5 分钟，源码可调）
  - 缓存路径：`~/.cache/luatos-cli/manifest.json`（Linux/macOS）/ `%LOCALAPPDATA%\luatos-cli\manifest.json`（Windows）

### Tests
- 新增 14 个单元测试（wizard 数据层 6 个、template 渲染 5 个、向导非交互 3 个）

---

## [1.6.0] - 2026-04-13

### Features

#### soc_script 扩展库版本管理 (luatos-project)
- **新增 `build.soc_script` 配置项** — 控制 LuatOS 扩展库（CDN `public/soc_script`）的版本
  - `"latest"`（默认）：自动使用 `resource_dir/public/soc_script/` 下最新版本（字典序最大）
  - `"disable"`：不使用 soc_script 扩展库
  - 具体版本号（如 `"v2026.04.10.16"`）：使用指定版本
  - 未找到时输出提示：`luatos-cli resource download public`
- **新增 `build.resource_dir` 配置项**（默认 `"resource/"`）— 对应 `resource download --output` 目标目录
- **新增 `resolve_soc_script_lib_dir()` 公共函数** — 解析 soc_script `lib/` 目录路径
- **新增 `project build` 子命令** — 读取项目配置、自动注入 soc_script lib 目录后构建脚本镜像
- `project info` 输出新增 `soc_script` 和 `resource_dir` 字段展示

#### resource 下载 zip 自动解压 (luatos-resource)
- **zip 文件自动解压** — SHA256 校验通过后，`.zip` 文件自动解压到同级 `{stem}/` 子目录
  - 与 LuaTools 行为一致（`v2026.04.10.16.zip` → `v2026.04.10.16/lib/*.lua`）
  - 内部目录结构完整保留
- **新增 `DownloadEvent::Extracted`** — 解压完成后触发，携带目标目录路径

### Tests

- 新增 7 个单元测试（luatos-project: 5 个 soc_script 场景；luatos-resource: 2 个 zip 解压场景）
- 测试总数从 113 增加到 124

---

## [1.5.0] - 2026-04-12

### Features

#### GUI 桌面版 (luatos-gui)
- **Tauri 2 + Vue 3 图形界面** — 新增 `luatos-gui` crate，功能对标 LuaTools
  - 刷机视图 — 全量刷机/刷脚本区，支持所有 4 芯片系列，实时进度条，取消操作
  - 日志视图 — 文本+二进制日志流式显示，日志级别着色，过滤搜索，错误提示
  - 项目视图 — 新建/打开/编辑保存/导入 LuaTools INI 项目，最近项目侧栏，多项目切换
  - 构建视图 — Lua 编译 + LuaDB 打包，多目录支持
  - 固件视图 — 在线 CDN 固件清单浏览、按模组下载、SHA256 校验、进度显示
  - 设置视图 — 全局偏好持久化 (JSON)
- **全局串口工具栏** — 选一次串口，所有视图共享
- **刷机→日志自动跳转** — 刷完自动切到日志视图查看启动日志
- **暗色主题** — Tailwind CSS 深色界面

#### 固件资源库 (luatos-resource)
- **新增 `luatos-resource` crate** — 将资源清单获取/下载逻辑从 CLI 中抽取为独立库
  - `fetch_manifest()` — 从 CDN 获取资源清单 (JSON)
  - `collect_files()` — 按模组名/版本过滤可下载文件
  - `download_files()` — 多镜像回退下载 + SHA256 校验
  - `DownloadCallback` — 类型化进度回调，CLI 和 GUI 各自实现展示层
  - 9 个单元测试覆盖清单解析、文件条目、大小格式化、SHA256 等

#### EC718 (Air8000/Air780E) 完整刷机支持
- **EC718 刷机协议** — 纯 Rust 实现，支持 Air8000/Air780E/Air201 系列
  - 全量刷机 (`flash run`) — 自动进入 boot 模式，多串口自动检测
  - 单刷脚本区 (`flash script`) — CP 协议修正，测试脚本验证
  - USB 端口自动检测 — VID/PID 匹配 + 端口映射修正
- **EC718 日志解析**
  - 0x7E HDLC 帧解码器 — DTR/RTS 控制
  - 自动端口检测 + 串口日志抓取

#### 项目管理增强
- **完善项目管理功能** — 对标 LuaTools 功能集

#### 代码重构
- **CLI 模块拆分** — main.rs 拆分为 `cmd_serial.rs`、`cmd_soc.rs`、`cmd_flash.rs`、`cmd_log.rs`、`cmd_project.rs`、`cmd_build.rs`、`cmd_resource.rs` 功能模块
- **BUILTIN_MODULES 整理** — 统一内置模块注册

### Bug Fixes

- **EC718 USB 端口检测修正** — 修正 USB 端口映射和 CP 刷机协议
- **EC718 脚本区刷写修正** — 修正 script flash 协议，添加测试脚本
- **修复 cargo fmt 和 clippy 警告** — 清理 rustfmt.toml

### Documentation

- `docs/air6208-flash-protocol.md` — Air6208 刷机协议文档
- `docs/air8101-flash-protocol.md` — Air8101 刷机协议文档
- `docs/ec718-flash-protocol.md` — EC718 刷机协议文档（含端口映射、CP 修正）
- 更新 copilot-instructions，添加提交前检查清单

### Tests

- 测试数从 ~80 增加到 99（+2 ignored）

---

## [1.2.0] - 2026-04-11

### Features

#### Air1601 (CCM4211) 完整刷机支持
- **ISP + SOC 双阶段刷机协议** — 纯 Rust 实现
  - ISP 阶段：115200→1Mbps 切换，ramrun 加载，WRITE_RAM 分片传输
  - SOC 阶段：2Mbps，0xA5 帧协议，CRC16 校验，MD5 完整性验证
- **全量刷机** (`flash run`) — bootloader + core 固件下载
- **脚本区刷写** (`flash script`) — LuaDB 格式，Lua 5.3 64-bit
- **清除文件系统** (`flash clear-fs`) — 擦除 0x14D00000 分区
- **清除 FSKV** (`flash clear-kv`) — 擦除 0x14FF0000 分区
- **闭环测试** (`flash test`) — 自动刷机 + SOC 二进制日志抓取 + 关键字验证
- **CMD 11 重试机制** — 10 次重试、10ms 退避，应对 CH343 USB-Serial 丢帧

#### SOC 日志探测
- **日志探测帧** (`--probe`) — Air1601 固件内部有缓存机制，需发送 CMD_GET_BASE_INFO 探测帧触发日志输出
- **`log view-binary --probe`** — 打开串口后自动发送探测帧
- **`flash test` 自动探测** — Air1601/CCM4211 芯片自动发送探测 + SocLogDecoder 解码
- **`stream_binary()` 扩展** — 支持 `init_data` 参数

#### 文档
- `docs/ccm4211-flash-protocol.md` — ISP/SOC 刷机协议完整文档
- `docs/ccm4211-debug-notes.md` — CMD 11 超时调试经验和教训

### Changes

- **移除实验性 GUI** — 移除 `gui/` 目录及 workspace 成员
- **擦除超时增加** — erase_partition_ccm4211 超时从 2s 增加到 10s
- **修复 clippy 警告** — 消除所有 `-D warnings` 报错

### Dependencies

- 新增 `md5 = "0.7"` (CCM4211 固件校验)
- 新增 `windows-sys` (仅 Windows, overlapped I/O 支持)

---

## [1.1.0] - 2026-04-11

### Features

#### 内嵌 Lua 编译器
- **内嵌 Lua 5.3.6 编译器** — 不再依赖外部 luac 可执行文件
  - 编译期通过 cc crate 构建 32/64 位 luac helper
  - 运行时通过 `include_bytes!()` 嵌入并缓存到用户本地目录
  - 新增 `compile_lua_bytes()` API：源码字节输入，字节码输出
  - 刷机命令自动从 SOC info.json 读取 bitw/use-luac/use-debug 配置

#### XT804 完整刷机支持
- **XT804 刷机操作全面完善**
  - 文件系统区刷写 (`flash flash-fs`) — 基于 LittleFS
  - 清除文件系统区 (`flash clear-fs`)
  - 清除 FSKV 键值区 (`flash clear-kv`)
  - XT804 镜像头构建 (`build_xt804_image`) 含 CRC32 校验
- **内嵌 mklfs** — LittleFS 镜像构建工具作为 C helper 嵌入
  - 新增 `build_littlefs_image()` API

#### 资源管理
- 新增 `resource list` / `resource download` 子命令 — CDN 资源下载
- 新增 `version` / `help` 子命令

#### CI/CD
- macOS (x86_64 + aarch64) CI 及发布工作流支持
- Unix 平台 luac 查找改用 `which` 替代 Windows-only `where`

### Bug Fixes

- **XT804 脚本/分区刷写修正** — 修正镜像头地址、CRC32 计算、payload 对齐 (1024 字节 / 0x00 填充)
- **Windows luac helper 二进制模式** — 修复 stdin/stdout 文本模式导致字节码损坏
- **Linux 并行提取竞态修复** — 添加 per-helper Mutex 防止 ETXTBSY 错误
- **resource JSON 反序列化** — 支持数组格式文件条目、可选 desc 字段

### Tests

- 测试数从 52 增加到 59
- 新增 32/64 位编译、strip 模式、语法错误等测试用例

---

## [1.0.0] - 2026-04-11

### 🎉 Initial Release

LuatOS 命令行工具集 v1.0.0 — 纯 Rust 实现的 LuatOS 开发工具。

### Features

#### 刷机 (Flash)
- **Air8101 (BK7258)** 完整刷机支持
  - 全量刷机 (`flash run`) — 原生 Rust 协议 + subprocess 模式双通道
  - 单刷脚本区 (`flash script`) — 开发迭代最常用
  - 烧录文件系统区 (`flash flash-fs`)
  - 清除文件系统区 (`flash clear-fs`)
  - 清除 FSKV 键值区 (`flash clear-kv`)
- **Air6208 (XT804)** 刷机支持
  - 全量刷机 (`flash run`) — XMODEM-1K 协议
  - 单刷脚本区 (`flash script`)
- **闭环刷机测试** (`flash test`)
  - 自动流程：刷机 → 抓取 boot log → 验证关键字 → PASS/FAIL
  - 支持自定义超时、多关键字验证
  - JSON 输出方便 CI 集成

#### 日志 (Log)
- 实时查看串口文本日志 (`log view`)
- SOC 二进制日志解码 (`log view-binary`) — 支持 Air6208 JTT 格式
- 日志录制到文件 (`log record`) — 文本 + JSON 双格式
- 已保存日志文件解析 (`log parse`)
- 可扩展日志解析器 (`LogParser` trait)
  - 内置: LuatOS 标准格式、BK72xx Boot 日志、SOC 二进制帧

#### SOC 文件管理
- SOC 文件信息查看 (`soc info`)
- SOC 文件解包 (`soc unpack`) — 支持 ZIP + 7z 格式
- SOC 文件列表 (`soc files`)
- SOC 文件打包 (`soc pack`) — 纯 Rust 7z 压缩 (sevenz-rust2)

#### 项目管理
- 项目脚手架 (`project new`) — 芯片感知的默认配置
- 项目信息查看 (`project info`)
- 项目配置管理 (`project config`) — 读取/修改 TOML 配置

#### 构建系统
- Lua 脚本编译 (`build luac`) — 自动查找 luac / luac_64bit
- LuaDB 文件系统镜像合成 (`build filesystem`)
  - 多目录脚本源支持
  - 可选 BK CRC16 适配 (Air8101)
  - 可选 luac 预编译

#### 工具
- 串口枚举 (`serial list`) — 包含 VID/PID/设备名
- 全局 `--format json` 输出格式

### Architecture

- 7-crate Rust workspace 架构
- 纯 Rust 实现，无外部可执行文件依赖 (7z 使用 sevenz-rust2)
- Git LFS 管理大型二进制文件 (*.soc, *.exe, *.dll, *.bin)
- 52 个单元测试覆盖
