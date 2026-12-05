# luatos-cli

LuatOS 命令行工具集（纯 Rust）——刷机、日志、项目管理、固件资源与构建。

[![CI](https://github.com/wendal/luatos-cli/actions/workflows/ci.yml/badge.svg)](https://github.com/wendal/luatos-cli/actions/workflows/ci.yml)

## 功能特性

- **EC7xx 烧录防错**：自动模式遇到多块板会列出候选端口并停止；指定端口后只跟踪该 USB 插口。首次擦写前核对 Boot ROM 芯片族、AgentBoot 返回的 Flash 容量校验结果，并检查最终脚本镜像是否超出脚本区。

- **多芯片刷机**：Air8101(BK7258)、Air6208(XT804)、Air1601/Air1602/Air1603/Air1604(CCM4211)、EC618/Air780E/Air780EG、Air8000/Air780EPM(EC718)、Air724UG(UIS8910DM/RDA8910)；EC618 优先使用 SOC 内的专用 AgentBoot，CP 写入独立 CP Flash；Air8101 走原生 ISP，写完 RTS+DTR 复位；`flash run --script` 支持 BK7258 / XT804 / CCM4211 / EC718 / RDA8910 脚本覆盖
- **CCM4211 下载提速**：Air160x 系列固件分区按设备上报的块长（通常 256KB）做 LZMA 压缩后下发，与 LuaTools 行为一致；压缩无收益或失败自动回落明文，设备端 MD5 校验不通过则自动改明文重传一次（`LUATOS_CCM_LZMA=0` 可强制关闭压缩）；装载 ramrun 前会先关掉其他串口的时钟门控（IPSCGTCR），避免 PCBA_TYPE2 板子上多出的串口干扰下载口
- **Air8609W（D126）`flash run/script`**：原生实现 ArtInChip AIC USB 升级协议（`33c3:6677`，CBW/CSW），自动完成 Boot ROM → U-Boot 阶段切换；支持全量镜像、脚本分区及 `--script` 合并（自动保留 corelib），`soc inject-scripts` 可生成带新脚本的 `.soc`，`fota build` 生成 LFTA 包；`.soc` 解析 A/B 脚本槽（`script_r`、`app1_addr`、`script1_addr`）和运行期 `data`/`fskv` 分区
- **F101S3 / F101S4 刷机（101 固件包：标准 `info.json` + `partitions.json`）**：USB 原生 FEL（`1F3A:EFE8`，帧格式与 SPI helper 对齐 xfel v1.4.0，MIT）**只**刷 Bootloader，S3/S4 相同，其余分区全部走串口加载器（COBS + CRC32 帧，可切 1/2/6 Mbps、按设备能力用 deflate）。加载器握手速率默认自动探测：先试包内 `info.json` 的 `download.bootloader_br`（新 SDK 6000000），无应答再回退 115200/6000000，兼容旧 Bootloader 与新 Bootloader；也可用 `--loader-baud` 固定速率。Bootloader 更新成功后回连自动改用包内声明的速率，传输速率默认取包内 `download.force_br`。握手成功后一次性全量比对设备 `PARTINFO` 与包内 `partitions.json`（任一分区 offset/size 不符或包内分区缺项即需更新，设备多出的条目不算），需要更新且已授权时先走 UART 维护写（`MAINTAIN(4)`），设备侧失败再降级 FEL，主机侧校验失败直接报错，不按 hash 猜版本。S3/S4 共用同一份 Bootloader 与同一套六段布局，完整 `flash run` 统一只写 `app`（带 `--script` 时再写 `script`）、只要求分区读写（`PARTITION`），不要求也不写 `res`；当前 SDK 的包只有 bootloader/app 两个镜像，可直接 Run。SDK 自 2026-12-03 起不再把 Lua 脚本打进 101 固件包：`info.json` 的 `script` 段只声明现场合成的镜像名与 VM 参数（`bitw=64`、`use-luac`、`use-debug`），归档里没有 `script.bin`，脚本分区由工具按该段参数把 `--script` 目录编译成 LuaDB 后写入，`sys`/`sysplus` 来自固件只读 `/lua`。CLI 没有写 `res` 的命令入口，`flash flash-res` 仍不支持。F101 的两个型号都不做 PSRAM 初始化（那是 SDK `fel_psram.py` 的职责），需要更新 Bootloader 时用 `--update-bootloader` 授权（默认关闭，只授权、不改变判定与降级策略），或直接 `flash bootloader`（自带授权；给 `--port` 先走 UART 维护写，省略则只走 FEL）。app 用 8/16 字节 `BEGIN`，其它分区用 20 字节分区形式，kv/littlefs 可独立擦除。`--script <目录>` 是完整替换：只从该目录构建脚本镜像（目录里的 `.lua` 编译为 64 位 luac，`--luac-debug` 生效；不读取、不合并包内 `script.bin`，也不对文件名做白名单）；不带 `--script` 时旧包原样写包内 `script.bin`，新包（无脚本镜像）的 `flash run` 跳过脚本分区并保留设备现有脚本，`flash script` 则直接报错要求 `--script`/`--bin`。设备每成功 `COMMIT` 一个分区就进入 `COMMITTED`（除 `RESET` 外命令都 `BAD_SEQUENCE`，约 2 秒后自动启动），所以 `flash run` 每写一个分区都会重新打开串口、复位（RTS→RESET / 控制器 EN / 人工）、重新握手并切速，最后在同一个会话上取启动证据：启动行 `F101_CSDK_BOOT`/`F101_BOOT source=` 加就绪证据——显式 `F101_CSDK_READY`/`F101_UART_READY`，或标准 `luat_main()` 的 `LuatOS@<型号>` 版本行（用户烧自定义脚本时仍能核对；`source=` 必须与从 `app.img` 启动行里提取的 `source_id` 完全一致）；启动验证优先设备 `RESET`，否则按目标串口 RTS → 控制器 EN → 人工退让，`RESET` 失败时来源记为 `automatic`。把串口 **RTS 接 RESET（低有效，2026-12-01 COM38 实测确认）、DTR 不接**即可用 `--rts-reset` 在同一串口自动复位（默认脉宽 100 ms，`--rts-reset-ms` 可调），首次进入和每个分区 `COMMIT` 后的重连都执行；RTS 与 `--control-port` 互斥，`flash bootloader` 也接受 `--rts-reset`（RTS 只能复位到 UART，进不了 FEL）。Bootloader 镜像还要先过宿主端 eGON 校验（长度/对齐/magic/长度字段/`JAL` 目标/BROM 校验和）才会写入，UART 维护写与 FEL 两条通道都如此。`flash script`/`flash-fs`/`clear-fs`/`clear-kv` 均已接入（`flash bootloader` 两个型号都支持）；无控制器时按提示人工复位/进入 FEL，人工窗口默认 120 秒。`flash raw`/`dump`/`flash-res`/`test`、FOTA 与 `trun` 暂不支持
- **ESP32-C3 / ESP32-S3 烧录**支持 `luatos-soc-esp32` 生成的 `.soc`，提供整包烧录、脚本覆盖和单独更新脚本分区。通过串口直接与芯片 ROM 通信，无需安装 ESP-IDF 或 esptool。
- **任意地址刷机**：`flash raw` 绕过 `info.json` 分区定义，按 `--addr` 直接擦写 Flash（Air8101 / Air6208 / Air1601），适合单独补刷外置字库/TTS/fs 等分区表覆盖不到的资源。bootloader/core 默认受保护需 `--force`。校验能力因芯片而异：Air8101 读回逐字节比对、Air1601 用设备回读 MD5，Air6208(XT804) 无读回命令故不支持 `--verify`。擦除三颗都支持，粒度各异：Air8101 4K 精确、Air1601 256KB 向下对齐整块擦、Air6208(XT804) 走 ROM `QFlash 擦除 0x32` 的 Sector 模式，4KB 精确
- **任意地址读回**：`flash dump` 把任意 Flash 区间导出到文件并打印 md5（仅 Air8101 支持）。Windows CH340 默认以 115200 小包读回，`--baud` 可单独指定速率。
- **FOTA 打包**：支持 EC7xx 差分/脚本、CCM4211 全量/脚本、Air8101(BK72XX) 新格式全量/脚本、Air724UG(RDA8910) 差分/脚本；EC7xx 差分时若底层固件相同自动回落到脚本更新包（`--force-par` 可强制走差分）
- **二级帮助入口**：`--help` 提示型号入口，`guide models` / `guide model --model <型号>` 直接给推荐命令
- **刷机后继续监听**：`flash run --tail-log-secs <N>` 刷机后自动按型号波特率续接日志，减少开机日志丢失；EC718 / RDA8910 会等待运行模式 log 口重新枚举
- **脚本调试信息可控**：用 `--script <dir>` 打包脚本时支持 `--luac-debug 0|1|2|99`（默认 `99`=全部调试信息，非法值直接报错），覆盖 BK7258 / XT804 / CCM4211 / EC718 / RDA8910 / ESP32-C3 / ESP32-S3 / F101 的脚本编译路径。接近分区容量上限时可用 `0` 或 `1` 缩小镜像。
- **脚本下载容量检查**：脚本下载前检查目录编译、`flash script --bin` 和整包刷机中的独立脚本镜像。ESP32-C3 / ESP32-S3 从包内 ESP-IDF 分区表读取容量，传统 SOC 从 `rom.fs.script.size` 读取（KB，按 1024 字节换算）。BK7258 / XT804 同时检查对齐后的写入长度。镜像超限或缺少容量信息时停止烧录。
- **trun 单点调试**：`trun <name> --soc base.soc --port COM6` 一站式完成 testcase 合成 → 刷机 → 抓日志 → 关键字校验，取代 luatos-autotest-v2 在开发期的临时合成
- **刷机链路零临时文件**：脚本编译、ctx.json 合入、XT804 文件系统合并全部在内存完成；`flash run/script/test`、`flash flash-fs` 与 `trun` 默认不再创建每次运行的临时目录/文件；luac 与 mklfs 均为进程内静态链接，不释放 helper 或启动子进程，详见 [刷机链路零临时文件设计](docs/in-memory-flash-pipeline.md)
- **日志系统**：文本 / 二进制日志查看、录制、解析，支持智能诊断；`--port auto` 按 USB 接口号自动识别 EC718 / RDA8910 的 log 口；`log view-binary` 按实际打开的口选 0x7E（EC718 USB CDC）或 0xA5（CH340 / SOC UART），不因同机插着 4G USB 而误切协议；Air160x / Air8101 日志口的 cmd=21 IP 包首包自动生成 PCAPNG，保留网卡与 RX/TX，支持 `--no-pcap` / `--pcap-dir`，详见 [日志口 IP 抓包](docs/netdrv-ip-capture.md)
- **项目与构建**：项目向导、配置管理、Lua 依赖分析、luac/LuaDB 构建
- **AI 友好输出**：全局 `--format text|json|jsonl`
- **HZV 视频转换**：`hzv probe/convert/verify`，兼容 AirMaster HZV v1，支持 MJPEG + MP3/PCM、分辨率/帧率调整、画面适配、音视频交错索引与 CRC32 校验；Rust 原生封装，发布包自带 FFmpeg，运行时无需安装 Python/FFmpeg，详见 [HZV 使用说明](docs/hzv.md)

## 安装

```bash
cargo build --release -p luatos-cli
```

HZV 使用的 FFmpeg 随发布包提供，请保留可执行文件旁的 `tools` 目录。自行构建时，
Windows x64 请拉取本项目 Git LFS 资源；其他平台先按 [随包资源说明](vendor/ffmpeg/README.md)
准备对应平台 FFmpeg，构建时自动复制到产物旁。

Windows x64 随包 FFmpeg 使用 HZV 精简构建，保留常见视频解码与 MJPEG/MP3/PCM 输出；
AV1 等未启用编码可通过 `--ffmpeg` 使用完整 FFmpeg，具体范围见 [HZV 使用说明](docs/hzv.md)。

## Air8101 通用资源分区下载

使用带 `rom.fs.res` 描述的固件（例如 Air8101B 108），指定资源目录即可
打包标准 romfs 镜像并写入资源分区：

```bash
luatos-cli soc info LuatOS-SoC_V2021_Air8101_108.soc
luatos-cli flash flash-res --soc LuatOS-SoC_V2021_Air8101_108.soc --port COM6 --resource ./resources
# 可重复指定；相同相对路径由后面的目录覆盖
luatos-cli flash flash-res --soc firmware.soc --port COM6 --resource ./base --resource ./overrides
```

资源分区镜像是**标准 romfs（`-rom1fs-`，与核心 `tools/romfs/mkromfs.py`
逐字节一致）**，并按 BK CRC 每 32 字节数据 + 2 字节 CRC 帧化写入；
`rom.fs.res` 元数据形如：

```json
{"offset": "0x6D7000", "size": 1088, "type": "romfs", "bkcrc": true}
```

`type` 必须是 `"romfs"`（旧的 `"luadb"` 直接报错），`bkcrc: true` 表示帧化、
`false` 表示不帧化的裸 romfs，`size` 单位为 KiB，地址与容量按 4KiB 对齐，
可选 `download.res_addr` 必须与 offset 一致。设备端经 CPU flash 窗口指针
直读镜像（`luat_fs_mmap` 零拷贝可用），不再把资源拷入 RAM，只读挂载 `/res/`。

递归保留文件相对路径，跳过 `.git/.svn/.hg`，不编译 `.lua`、不改变文件
内容或扩展名，也不添加脚本分区使用的 Beken CRC。资源目录可以完全不含
TTS 或字体。romfs 约束：单级文件名 ≤ **64 个 UTF-8 字节**（超限直接报错），
目录最多 **4 层**（第 5 层及更深的文件打印告警后跳过），文件数不再有旧
Luadb 的 1–1024 上限。空目录、错误元数据和超容量镜像在连接串口前报错。

帧化让每 34 字节只承载 32 字节数据，净载荷上限 = `size / 34 * 32`（约 5.9%
的容量用于 CRC 帧；3MiB 分区净载荷 2891KiB，3008KiB 分区净载荷 2831KiB =
2,898,976 字节）。`soc info` 按实际元数据打印：

```
Res Addr:   0x006D7000  (1088 KB, romfs, bkcrc=true, payload 1024 KB)
```

只擦写镜像覆盖的资源扇区，末尾扇区以 FF 补齐；
更新后旧文件是否可见由新镜像文件清单决定，尾部旧数据不作安全擦除。
写入后自动复位，由固件只读挂载 `/res/`。目前下载后端支持 BK72xx。

可重复生成的测试目录、验收脚本及实机记录见
[资源下载测试](tests/air8101_resource_download/README.md)。

## Air8609W / D126 固件包

Air8609W（D126）的 `.soc` 是 ZIP 归档，`info.json` 描述 16 MiB NOR 分区和 A/B 脚本槽：

```bash
luatos-cli soc info LuatOS-SoC_V1001_Air8609W_1.soc
luatos-cli soc files LuatOS-SoC_V1001_Air8609W_1.soc
luatos-cli soc unpack LuatOS-SoC_V1001_Air8609W_1.soc -o d126_soc
```

USB 烧录（按住 BOOT 上电进入升级模式）：

```bash
luatos-cli flash run    --soc LuatOS-SoC_V1001_Air8609W_1.soc --port auto
luatos-cli flash script --soc LuatOS-SoC_V1001_Air8609W_1.soc --port auto
luatos-cli flash run    --soc LuatOS-SoC_V1001_Air8609W_1.soc --script ./lua --port auto
luatos-cli soc inject-scripts --soc LuatOS-SoC_V1001_Air8609W_1.soc --script ./lua -o custom.soc
luatos-cli fota build --new LuatOS-SoC_V1001_Air8609W_1.soc -o d126_fota.bin
luatos-cli flash dump --soc LuatOS-SoC_V1001_Air8609W_1.soc --port auto --partition scripts -o scripts.bin
```

详见 [D126](docs/models/d126.md)。

## 快速开始

```bash
# 普通视频转 HZV（直接使用随包 FFmpeg）
luatos-cli hzv probe input.mp4
luatos-cli hzv convert input.mp4 -o output.hzv --width 480 --height 320 --fps 10
luatos-cli hzv verify output.hzv --deep

# 查看型号二级帮助
luatos-cli guide models
luatos-cli guide model --model air1601

# 常规刷机
luatos-cli flash run --soc firmware.soc --port COM10

# Air780EPM：自动重启进入 USB 下载模式，烧录 SOC 中的底层与脚本
luatos-cli flash run --soc LuatOS-SoC_V2054_Air780EPM_1.soc --port auto

# Air8000W 和 Air780EPM 同时连接时，指定目标板实际端口（此处以 COM12 为例）
luatos-cli flash run --soc LuatOS-SoC_V2054_Air780EPM_1.soc --port COM12

# ESP32-C3：初次烧录写入整包，后续可仅更新脚本
luatos-cli flash run --soc LuatOS-SoC_V1001_ESP32C3.soc --port COM6
luatos-cli flash script --soc LuatOS-SoC_V1001_ESP32C3.soc --port COM6 --script ./lua

# ESP32-S3：使用与开发板 Flash 和 PSRAM 配置对应的固件
luatos-cli flash run --soc LuatOS-SoC_V1001_ESP32S3.soc --port COM6
luatos-cli flash script --soc LuatOS-SoC_V1001_ESP32S3.soc --port COM6 --script ./lua

# EC618 / Air780E / Air780EG：免 BOOT 失败时先按住 BOOT 复位，再运行
luatos-cli flash run --soc helloworld_1.0.0_LuatOS-SoC_V1124_EC618_FULL.soc --port auto

# 往任意 Flash 地址刷机（低阶操作，bootloader/core 需 --force）
luatos-cli flash raw --soc firmware.soc --port COM10 \
  --addr 0x200000 --file font.bin --erase --verify

# 读回任意 Flash 区间到文件（Air8101），可用 --baud 指定读回速率
luatos-cli flash dump --soc firmware.soc --port COM10 --baud 460800 \
  --addr 0x40d000 --len 0x1000 -o dump.bin

# 刷机后继续监听启动日志（30 秒）
luatos-cli flash run --soc firmware.soc --port COM10 --tail-log-secs 30

# 仅刷脚本分区；脚本偏大超出脚本分区时，用 --luac-debug 0 去掉调试信息（默认 99）
luatos-cli flash script --soc firmware.soc --port auto --script lua/ --luac-debug 0

# Air6208 / XT804：全量刷机与脚本编译分两步执行
luatos-cli flash run --soc air6208.soc --port COM7
luatos-cli flash script --soc air6208.soc --port COM7 --script lua/ --luac-debug 0

# F101S3（101 分区包）：有外接控制器时全自动，默认 CH3=EN / CH4=FEL
luatos-cli flash run --soc LuatOS-SoC_V1001_F101S3_101.soc --port COM36 --control-port COM15

# F101S3：没有控制器就省略 --control-port，按提示人工复位/进入 FEL
luatos-cli flash run --soc LuatOS-SoC_V1001_F101S3_101.soc --port COM36 --script lua/

# F101S3 / F101S4（101 分区包）：RTS 接 RESET、DTR 不接即可自动复位
# 新 SDK 的包不含脚本：带 --script 时同时写 app 与脚本分区
luatos-cli flash run --soc LuatOS-SoC_V1001_F101S4_101.soc --port COM38 --rts-reset --script lua/

# 不带 --script 时只写 app，设备上已有的脚本保持不动
luatos-cli flash run --soc LuatOS-SoC_V1001_F101S4_101.soc --port COM38 --rts-reset

# F101S4 同样支持只更新脚本/文件系统/擦除（S3/S4 走同一套流程）
luatos-cli flash script --soc LuatOS-SoC_V1001_F101S4_101.soc --port COM38 --rts-reset --script lua/

# 只更新 Bootloader（S3/S4 相同）：给 --port 先走 UART 维护写、失败降级 FEL
luatos-cli flash bootloader --soc LuatOS-SoC_V1001_F101S3_101.soc --port COM36 --rts-reset

# 省略 --port 则只走 USB FEL，需要控制器或人工按住 FEL 复位
luatos-cli flash bootloader --soc LuatOS-SoC_V1001_F101S3_101.soc --control-port COM15

# 文本日志（EC718 可用 --port auto 自动识别 log 口）
luatos-cli log view --port auto --baud 921600

# 二进制日志（Air1601/Air1602/Air1603/Air1604/EC718）
luatos-cli log view-binary --port COM10 --baud 6000000 --probe

# 日志口 IP 抓包：首条合法记录自动建立 PCAPNG（默认 ./pcap）
luatos-cli log view --port COM11 --baud 2000000 --pcap-dir captures
luatos-cli log record --port COM11 --output logs --no-pcap

# Air1603 刷机（与 Air1601/1602 完全同路径，直接吃 .soc，无需 --chip）
luatos-cli flash run --soc LuatOS-SoC_V1027_Air1603_101.soc --port COM10

# Air8101(BK72XX) 新格式脚本 FOTA
luatos-cli fota build --new air8101.soc --script-only -o air8101_script_fota.bin

# Air780EPM / Air780EHM / Air8000 仅脚本 FOTA
luatos-cli fota build --new firmware.soc --script-only

# Air724UG(RDA8910) 差分 FOTA（需 dtools，自动发现或 --fota-toolkit 指定）
luatos-cli fota build --new v2.soc --old v1.soc

# Air724UG(RDA8910) 仅脚本热更新
luatos-cli fota build --new v2.soc --script-only

# 修改内置脚本后重打包 soc（soc combine 自动识别芯片，RDA8910 替换 PAC 内 LUA，无需 --addr）
luatos-cli soc combine --soc base.soc --bin build/script.bin -o patched.soc

# trun 单点调试（自动找 testcase，合成 script.bin + 刷机 + 抓日志 + 关键字）
luatos-cli trun list --luatos-root D:/github/LuatOS
luatos-cli trun validate exftp --luatos-root D:/github/LuatOS
luatos-cli trun exftp --luatos-root D:/github/LuatOS --soc base.soc --port COM6 --keyword "LuatOS@" --fail-keyword panic

# EC7xx 差分 FOTA：底层固件相同时自动回落到脚本更新包
luatos-cli fota build --new v2.soc --old v1.soc          # 自动回落
luatos-cli fota build --new v2.soc --old v1.soc --force-par  # 强制走 FotaToolkit 差分
```

## 型号文档（按型号拆分）

- [Air1601 / Air1602 / Air1603 / Air1604 / CCM4211](docs/models/air1601-air1604.md)
- [Air8000 / EC7xx / Air780E 系列](docs/models/air8000-ec7xx.md)
- [EC618 / Air780E / Air780EG](docs/models/ec618.md)
- [Air8101 / BK72xx](docs/models/air8101-bk72xx.md)
- [Air6208 / XT804 / Air101/Air103](docs/models/air6208-xt804.md)
- [Air724UG (UIS8910DM / RDA8910)](docs/models/air724ug.md)
- [F101S3 / F101S4（101 分区固件包）](docs/models/f101s3.md)
- [D126 (ArtInChip)](docs/models/d126.md)
- [ESP32-C3 / ESP32-S3](docs/esp32-flash-protocol.md)

## trun 单点调试

`trun` 子命令（test run）把 luatos-autotest-v2 在开发期的"合成 → 刷机 → 抓日志 → 关键字校验" 四步流程合成一条命令。无需启动 Flask/MQTT/Runner 多进程，开发期单点验证从分钟级降到秒级。

### 三档 ctx.json 合并规则

```text
1. base = {} (空对象)
2. <LuatOS>/testcase/local_ctx.json    (默认覆盖)
3. --ctx <FILE>                          (CLI 本地覆盖)
4. --full-ctx <FILE> 若指定 → 跳过 1-3，仅用此文件 + 注入 test_id
```

数组不 concat，直接覆盖（避免 `mqtt.status_topic` 等被意外追加）。

### 典型用法

```bash
# 列出 LuatOS 仓库下所有 testcase
luatos-cli trun list --luatos-root D:/github/LuatOS

# 按子目录过滤
luatos-cli trun list --luatos-root D:/github/LuatOS --category function_testcase_network

# 校验结构（不刷机）
luatos-cli trun validate exftp --luatos-root D:/github/LuatOS

# 快路径：仅刷 script.bin（默认）
luatos-cli trun exftp \
  --luatos-root D:/github/LuatOS \
  --soc base.soc \
  --port COM6 \
  --keyword "LuatOS@" \
  --fail-keyword panic

# 全量刷机：刷底层固件 + 脚本分区（--keep-soc 把本次 script.bin 保留到指定目录）
luatos-cli trun exftp \
  --luatos-root D:/github/LuatOS \
  --soc base.soc \
  --port COM6 \
  --full --keep-soc ./artifacts

# 传入额外 ctx.json 字段（与 <LuatOS>/testcase/local_ctx.json 合并）
luatos-cli trun exftp \
  --luatos-root D:/github/LuatOS \
  --soc base.soc --port COM6 \
  --ctx ./my_local_ctx.json

# testcase 依赖 testrunner/common 之外的脚本库时（如 require "libnet"），
# 用 --libs 追加脚本库目录（可重复传入；建议只放所需子集，脚本分区容量有限）
luatos-cli trun run func/network/TCP \
  --luatos-root D:/github/LuatOS \
  --soc base.soc --port COM6 \
  --libs D:/github/LuatOS/script/libs_min \
  --keyword '### OVERALL_PASS ###' --fail-keyword '### OVERALL_FAIL ###'
```

### 退出码

| Verdict | 退出码 | 含义 |
|---|---|---|
| `Pass` | 0 | 所有关键字命中且未触发 fail_keyword |
| `Fail` | 1 | 关键字缺失 / 命中 fail_keyword |
| `Indeterminate` | 2 | 当前 trun 不会构造（保留以便未来重新接 ctx.json 回传监听器时使用） |
| `Error` | 3 | 端口被占 / soc 读取失败 / 解析失败 |

### 与 luatos-autotest-v2 的边界

- **不替代**：Runner 多进程池、Orchestrator 派发、relay 时序、SQLite 历史、MQTT 双向桥、飞书/钉钉 webhook、FOTA 多机差异化烧写
- **ctx.json 字段名完全兼容**：`test_id` / `runner_id` / `runner_mode` / `report_url` / `status_url` / `mqtt.*` / `wifi_ssid` 等 autotest-v2 设备端 SDK 不感知来源
- **test_id 格式一致**：`test_<unix_secs_base36>_<random_hex>`，CLI 的 `runner_id` 用 `cli-<hostname>-<pid>` 后缀避免和 autotest-v2 真实 runner_id 冲突
- **未来桥接**：autotest-v2 想用 Rust CLI 替代 Python 烧写，只需在 Orchestrator 调 `luatos-cli trun <name> --ctx <ctx.json> --full --keep-soc ./artifacts --jsonl`

## 常用命令分组

```bash
luatos-cli serial list
luatos-cli soc info firmware.soc
luatos-cli flash run --help
luatos-cli flash script --help
luatos-cli flash test --help
luatos-cli log view --help
luatos-cli log view-binary --help
luatos-cli project wizard --help
luatos-cli doctor --help
```

### `flash test` 关键字判定说明

- 未传 `--keyword` 时，默认检查 `LuatOS@`
- 显式传入 `--keyword` 时，仅按传入关键字判定
- 可选 `--fail-keyword`（可重复）用于快速判失败：命中任意一项立即结束并判定 FAIL
- Air1601/Air1602/Air1603/Air1604/EC718/Air6208(XT804) 执行 `flash test --script <dir>` 时，会在全量刷机阶段覆盖脚本分区后再抓日志判定关键字（XT804 为固件 + 脚本两阶段）
- 结果为 `FAIL` 时会输出缺失关键字列表（JSON 输出为 `missing_keywords`）

## 支持的模组（摘要）

| 模组 | 芯片 | 刷机 | 脚本区 | 文件系统 | FSKV | FOTA | 日志 | 任意地址<br>`flash raw` | 闭环测试 | trun |
|------|------|:----:|:------:|:--------:|:----:|:----:|:----:|:------:|:--------:|:--------:|
| Air8101 | BK7258 (bk72xx) | ✅ | ✅ | ✅ | ✅ | ✅（新格式全量/脚本） | 文本/A5 + IP 抓包 | ✅（真校验 + 可指定读回速率） | ✅ | ✅ |
| Air6208 | XT804 (air6208) | ✅ | ✅ | ✅ | ✅ | ✅（全量） | 二进制 | ✅（仅写，无擦除/校验/读回） | ✅ | ✅ |
| Air101/103 | XT804 | ✅ | ✅ | — | — | ✅（全量） | 二进制 | ✅（仅写，无擦除/校验/读回） | ✅ | ✅ |
| Air1601 / Air1602 / Air1603 / Air1604 | CCM4211 | ✅ | ✅ | ✅ | ✅ | ✅（全量/脚本） | 二进制 (`--probe`) + IP 抓包 | ✅（MD5 真校验，无读回） | ✅ | ✅ |
| Air8000 / Air8000W / Air780EPM / Air780EHx | EC718 (ec7xx) | ✅（烧录前校验容量） | ✅ | — | — | ✅（差分/脚本） | 二进制 (`--probe`) | — | ✅ | ✅ |
| EC618 / Air780E / Air780EG | EC618 | ✅ | ✅ | — | — | ✅（差分/脚本） | 二进制 (`--probe`) | — | ✅ | ✅ |
| Air724UG | UIS8910DM (rda8910) | ✅ | ✅ | — | — | ✅（差分/脚本） | 二进制 (`--probe`) | — | — | — |
| Air8609W（D126） | D126 | ✅（USB） | ✅（`--script`/`--bin`/`.soc` 内置） | ✅ | ✅（清空） | ✅（LFTA） | 文本 | — | — | — |
| F101S3 / F101S4 | F101 (f101s3 / f101s4) | ✅（UART + USB FEL，两个型号相同） | ✅ | ✅ | ✅（清空） | — | 二进制 SOC 日志（默认按包内 `user.log_br`，新 SDK 6M） | — | ✅（`log ramdump`） | — |
| ESP32-C3 | ESP32-C3 | ✅（UART / USB Serial/JTAG） | ✅（`--script`/`--bin`/`.soc` 内置） | — | — | — | 文本 | — | ✅ | — |
| ESP32-S3 | ESP32-S3 | ✅（UART / USB Serial/JTAG） | ✅（`--script`/`--bin`/`.soc` 内置） | — | — | — | 文本 | — | ✅ | — |

> D126 已接入 USB 全量烧录、脚本合并、`soc inject-scripts`、文件系统/FSKV 和 LFTA FOTA；`flash raw`/`flash test` 尚未实现；
> Air724UG 的 `trun` 脚本/全量路径已实现（含 RDA 运行口日志等待），本次未接入真机，矩阵暂保持 `—`；
> XT804 的 `flash run/test --script` 已改为“固件 + 脚本分区”两阶段。
> F101S3 / F101S4 已接入串口加载器写 app/script/kv/littlefs 与 USB FEL 刷 Bootloader（两个型号相同，无型号分支）：完整 `flash run` 对两个型号都只写 `app`（带 `--script` 时再写 `script`）、只要求 `PARTITION`，当前 SDK 的双镜像包可直接 Run；101 布局没有 `res` 镜像，只有库 API `luatos_flash::f101::write_partition(..., "res", ...)` 显式传镜像才要求 `MAINTENANCE`，CLI 无写 `res` 入口，`flash flash-res` 仍不支持。握手成功后全量比对设备 `PARTINFO` 与包内 `partitions.json`，需要更新 Bootloader 且已授权（`--update-bootloader`，默认关闭、只做授权）时先走 UART 维护写（`MAINTAIN(4)`），设备侧失败再降级 FEL，主机侧校验失败直接报错；`flash bootloader` 走同一流程（给 `--port` 先走 UART、省略则只走 FEL，自带授权）。两个型号都支持 RTS→RESET 同口复位：`--rts-reset`（默认脉宽 100 ms，`--rts-reset-ms` 可调；RTS 接 RESET 为低有效接线，2026-12-01 COM38 实测确认，DTR 不接），与 `--control-port` 互斥，`flash bootloader` 也接受它；
> 每个分区 `COMMIT` 成功后设备进入 `COMMITTED`（只接受 `RESET`，约 2 秒后自动启动），所以 `flash run` 每写一个分区都会重新打开串口、复位、重新握手；
> `flash raw`/`dump`/`flash-res`/`test`、FOTA 与 `trun` 尚未实现。2026-11-30 人工真机已完成 S3 的 FEL Bootloader 读回、旧版含 res 包的 2 Mbps UART 分区读回、软件复位启动与断电冷启动；**2026-12-01 F101S4 + `--rts-reset` 已在 COM38 真机验收通过**：只写 app/script（app 2496960 字节 crc32=0x1B721F19、script 38480 字节 crc32=0xFC9368DC，均 deflate、COMMIT 与设备读回通过），Bootloader 未改动、未走 FEL；两次加载器入口 RTS 100 ms 成功，最终复位来源是设备 `RESET`；捕获匹配 `source_id` 的 `F101_CSDK_BOOT`/`F101_CSDK_READY`。现场有 `LittleFS mount failed (-84), preserved` 警告（不影响启动标记，文件系统未验证、本次不修）；仅 S4 真机，S3 未做本轮回归；
> 全自动仍需外接控制器，当前控制器不在线，尚未做无人值守实机验收，矩阵不把仿真测试当作实机结果。

## 结构化输出

```bash
luatos-cli --format json serial list
luatos-cli --format json flash test --soc firmware.soc --port COM6
luatos-cli --format jsonl flash run --soc firmware.soc --port COM10 --tail-log-secs 30
```

## 开发

```bash
cargo fmt --check
cargo clippy -- -D warnings
cargo test --workspace
```

## License

MIT
