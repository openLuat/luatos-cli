# F101S3 / F101S4 刷机协议（101 分区固件包）

## 适用范围与验证状态

- 目标芯片（包内 `info.json` 的 `chip.type`，固件号来自 `partitions.json` 的 `firmware_type`）：
  - F101S3：`chip.type` 为 `f101` / `f101s3`，NOR 16 MiB、PSRAM 16 MiB，固件号 101。
  - F101S4：`chip.type` 为 `f101s4`，NOR 16 MiB、PSRAM 32 MiB，固件号 101。
- 型号差异（本工具实现）：**S3/S4 完全同构，没有型号分支**——同一份 Bootloader、同一套分区布局、同一份 Bootloader 更新流程。101 包只有 `bootloader` / `app` 两个镜像（SDK 自 2026-12-03 起不再把 Lua 脚本打进固件包，`script` 分区改由刷机工具合成 LuaDB 写入），完整 `flash run` 统一只写 app（带 `--script` 时再写 script）、只要求 `PARTITION`。SDK 自 2026-12-04 起 101 布局改为六段（`bootloader`/`app`/`script`/`upgrade`/`littlefs`/`kv`），`reserved` 已取消；`kv`/`littlefs` 等分区元数据原样保留，不会虚构 `res`。`res` 只能由库 API `luatos_flash::f101::write_partition(..., "res", ...)` 显式传镜像写入（要求 `MAINTENANCE` 能力），workflow 与 CLI 都没有入口，`flash flash-res` 不支持。Bootloader 有 UART 维护写与 USB FEL 两条通道，先 UART、失败降级 FEL（见第 6 节）。
- 上位机实现：`crates/luatos-flash/src/f101/`（`mod.rs` 顶层、`workflow.rs` 编排、`bootloader.rs` 更新判定与 UART→FEL 降级、`uart.rs` 串口加载器、`fel.rs` USB FEL、`spinor.rs` SPI NOR、`controller.rs` 光耦控制器），CLI 入口在 `crates/luatos-cli/src/cmd_flash.rs`，包解析在 `crates/luatos-soc/src/f101.rs`。
- 协议参考：SDK 的 `scripts/auto_flash/README.md` 与同目录 `flash_uart.py` / `auto_fel.py`；USB FEL 与 SPI helper 逐字节对齐 xfel v1.4.0（MIT，见 `crates/luatos-flash/src/f101/XFEL-LICENSE`）。
- 验证状态：**本文内容来自实现、SDK `loader/main.c` 与协议文本核对；真机验收记录集中在 9.5，其余章节仍不能当作实机证据。** 设备事实：任何 `COMMIT` 成功后 `phase=COMMITTED`；该状态下除 `RESET` 外的命令都回 `BAD_SEQUENCE`（同一会话的 `HELLO` 仍会应答，但 `PARTINFO` 等不行），约 2 秒后自动启动应用。解除 `COMMITTED` 只有两类方式：`RESET` 命令，或真正的物理复位（断电重新上电、控制器 EN 脉冲、目标串口 RTS 脉冲）；**换新会话号再 `HELLO` 不清 `phase`**，不同会话号的帧会被设备忽略。因此本工具**每个分区写入后都重新打开串口、真正复位（目标串口 RTS / EN / 人工）并重新握手**——「一个 loader 会话连写多个分区（app/script）」在真机上必然失败。2026-11-30 已完成人工真机验证（S3 旧版含 `res` 包）：FEL Bootloader 读回一致，2 Mbps UART 的旧版包三个分区设备读回一致，软件复位与断电冷启动均捕获匹配 `source_id` 的启动标记和连续心跳；**该记录不代表对当前 SDK 双镜像 S3 包的真机回归**。当前没有外接光耦控制器，全自动路径（CH3 EN / CH4 FEL）仍未做无人值守实机验收；**F101S4 与 `--rts-reset` 已于 2026-12-01 在 COM38 完成真机验收**（见 9.5），仓库里的 `mock.rs`、内存 NOR、假加载器只覆盖协议编码与编排分支，**不是实机证据**。当前 SDK 应用改用 `F101_CSDK_BOOT`/`F101_CSDK_READY`，工具同时兼容两代标记与 `LuatOS@` 版本行（见 9.4）。**2026-12-02 在 COM37（CH343，RTS→RESET）用标准包 `LuatOS-SoC_V1001_F101S4_101.soc` 复测**（当时的包还带 `script.bin`）：`flash run --rts-reset --baud 2000000` 写 app/script 并读回、每次 `COMMIT` 后重连复位、`source=` 与 `LuatOS@` 就绪证据均通过；不含 `F101_CSDK_READY` 的自定义脚本同样通过启动核对。**2026-12-03 再次用 SDK 最新双镜像包在 COM37 复测（脚本由 `--script` 现场合成）**：`flash run --script` 写 app + 自定义 LuaDB、`flash script --script`/`--bin` 单独写脚本分区、不带 `--script` 的 `flash run` 只写 app 并保留设备脚本，三条路径都通过设备读回与 `source=`+`LuatOS@` 启动证据。**2026-12-04 的六段分区表与 Bootloader 双通道更新（UART 维护写优先、失败降级 FEL）尚无真机验收记录**：现有记录都来自七段布局（`bootloader`/`app`/`script`/`upgrade`/`reserved`/`kv`/`littlefs`）与「S4 只能走 UART」的旧流程，新流程需按第 6 节逐条重跑。

## 1. 101 分区 SOC 包

`.soc` 是 ZIP 归档，遵循 SDK 的统一打包格式：`info.json` 是各型号共用的标准元数据，F101 的 NOR 布局单独放在 `partitions.json`。归档里没有镜像清单，也不声明镜像字节数与 SHA-256。

`info.json`（只列与刷机相关的字段；当前 SDK 的 101 包保留 `script` 段，只声明现场合成的镜像名与 VM 参数，归档里没有该镜像）：

```json
{
  "version": 1,
  "chip": { "type": "f101s3", "ram": { "total": 16384, "sys": 1024, "lua": 512 } },
  "rom": {
    "file": "app.img",
    "fs": {
      "filesystem": { "offset": "c20000", "size": 3904, "type": "lfs" },
      "script": { "offset": "3a0000", "size": 3584, "type": "luadb" },
      "kv": { "offset": "ff0000", "size": 64, "type": "fskv" }
    },
    "version-bsp": "V1001"
  },
  "script": { "file": "script.bin", "lua": "5.3", "bitw": 64, "use-luac": true, "use-debug": true },
  "download": {
    "bl_addr": "0", "app_addr": "20000", "script_addr": "3a0000",
    "nvm_addr": "ff0000", "fskv_addr": "ff0000", "fs_addr": "c20000", "force_br": "115200"
  },
  "user": { "log_br": "6000000", "type": "soc" }
}
```

`script` 段（`file`/`lua`/`bitw`/`use-luac`/`use-debug`）声明的是「刷机工具现场合成脚本镜像时用的镜像名与 VM 参数」，当前 SDK 的归档里并没有 `script.bin`（旧包有）。工具按 `bitw`/`use-luac` 编译 `--script` 目录；调试信息仍由 `--luac-debug`（默认 `99`）控制，`use-debug` 作为包内声明原样展示在 `soc info` 的 `Script VM` 行与 JSON 里。

`partitions.json`（F101 的 NOR 布局；偏移与容量都是字节，hex 字符串或数字都接受。下面是 2026-12-04 起的六段布局，S3/S4 相同）：

```json
{
  "firmware_type": 101,
  "flash_size": "0x1000000",
  "erase_size": "0x1000",
  "psram_base": "0x40000000",
  "psram_size": "0x1000000",
  "partitions": {
    "bootloader": { "offset": "0x000000", "size": "0x020000" },
    "app":        { "offset": "0x020000", "size": "0x380000" },
    "script":     { "offset": "0x3A0000", "size": "0x380000" },
    "upgrade":    { "offset": "0x720000", "size": "0x500000" },
    "littlefs":   { "offset": "0xC20000", "size": "0x3D0000" },
    "kv":         { "offset": "0xFF0000", "size": "0x010000" }
  }
}
```

S4 的同一份表只差 `chip.type` 与 `psram_size`（`0x2000000`，32 MiB）；`psram_size` 不参与刷机判定，两个型号的分区几何逐项可比。

归档里的角色镜像固定为 `bootloader.bin` 与 `rom.file`（`app.img`）；S3/S4 只差 `chip.type` 与 `psram_size`。当前 SDK 的包不再有 `script.bin`：`info.json` 的 `script` 段只声明现场合成的镜像名与 VM 参数（`bitw`/`use-luac`/`use-debug`），刷机工具据此编译用户脚本；脚本分区位置由 `rom.fs.script` 与 `download.script_addr` 描述。旧包带 `script.bin` 时它仍作为 `script` 镜像被识别。

元数据规则（`luatos_soc::F101Package::load` 在打开任何硬件之前全部校验）：

- `chip.type` 必须属于 F101 族（`f101`/`f101s3`/`f101s4`）；`partitions.json` 的 `firmware_type` 必须是 `101`。`partitions.json` 缺失时直接报错，不会把包当 legacy SOC。
- `flash_size` > 0 且不超过 32 位地址空间；`erase_size` 缺省 4096，也必须 > 0。
- 每个分区 `offset + size` 不越界、不溢出、互不重叠；分区名不能为空或带首尾空白。
- 角色分区（`bootloader`/`app`/`script`）存在时，对应镜像文件必须真实存在于归档内，字节数 > 0 且不超过分区容量；文件名只允许简单相对名（不含 `/`、`\`、`:`、`..`）。分区不存在就没有该镜像，工具不会虚构。**`script` 是唯一允许「有分区、无镜像」的角色**：新 SDK 的包就是这样，脚本由工具现场生成。
- 脚本分区的两份元数据（`rom.fs.script.offset`、`download.script_addr`）必须与 `partitions.json` 的 `script` 偏移一致，否则加载阶段直接报错。
- 镜像字节数与 SHA-256 在加载时按归档内容现算，**写入前再按同一份记录复核**。
- `source_id` 不在元数据里：从 `app.img` 的 `F101_CSDK_BOOT … source=<id>` 启动行提取。完整刷机（`flash run`）要求 `bootloader`/`app` 齐全且能提取到 `source_id`，否则在打开串口前报错；脚本分区不是必需项。
- 旧版把分区/镜像清单内嵌在 `info.json`（`format` = `f101s3-partitioned-soc-v1` / `f101s4-partitioned-soc-v1`）的包不再支持，解析时直接提示用新版 SDK 重新打包。

101 固件包的实际几何（当前 SDK 的 S3/S4 共用同一套 `partition_layout.py`；16 MiB NOR，与 SDK 出厂包一致。工具本身不硬编码任何地址，全部取自 `partitions.json`）：

| 分区 | 偏移 | 容量 | 职责 |
| --- | --- | --- | --- |
| `bootloader` | `0x000000` | `0x020000` | eGON 引导；UART 维护写（`MAINTAIN(4)`，需 `MAINTENANCE`）或 USB FEL 更新，S3/S4 相同 |
| `app` | `0x020000` | `0x380000` | 应用镜像（`app.img`） |
| `script` | `0x3A0000` | `0x380000` | LuaDB 脚本分区；包内不一定有镜像，`--script` 现场合成 `script.bin` |
| `upgrade` | `0x720000` | `0x500000` | 升级/只读区，**本工具不写** |
| `littlefs` | `0xC20000` | `0x3D0000` | 用户文件系统（3904 KiB，到 `0xFEFFFF`） |
| `kv` | `0xFF0000` | `0x010000` | FSKV 键值区（NOR 末尾 64 KiB） |

包里 `kv`/`littlefs` 等分区元数据必须原样保留：工具按名字查 `script`/`kv`/`littlefs` 等分区，不会为任何型号推断一个不存在的 `res`。101 布局没有 `res` 镜像；协议层的分区 ID 6 仍叫 `res`（`uart.rs` 的映射表未变），但 2026-12-04 起的六段布局里没有对应分区条目，只有库 API `luatos_flash::f101::write_partition(..., "res", ...)` 显式传镜像时才可用（要求 `MAINTENANCE` 能力），workflow 与 CLI 都没有这个入口，`flash flash-res` 仍不支持。**旧布局包（含 `res`/`reserved`）会被判为「分区布局与固件包不一致」**：`reserved` 在协议映射表里没有分区 ID（`partition_id("reserved")` 返回 `None`），`res` 在新设备 `PARTINFO` 里也没有第 6 项，两者都会成为「设备缺失」的差异；即使授权更新 Bootloader，回连后的重新比对仍不一致，工具会停在「更新 Bootloader 后加载器仍不满足要求」并提示人工检查——这类包请用新 SDK 重新打包。

## 2. 串口链路

### 2.1 物理参数

- 烧录/日志口：2026-12-04 起的 SDK 把控制台、Bootloader 协议口和 RTS 复位都放在 **DBG_UART**（PD6/TX、PD7/RX，物理 UART4，台架为 CH343 的 COM37），3.3 V TTL、共地、TX/RX 交叉。旧镜像应用控制台曾在 UART1（PB0/PB1）或 DBG UART4（PE2/PE3），以实际固件的 `verification.json` 为准。
- 8N1、无流控；打开时显式把 DTR 置低、RTS 置为释放（`write_request_to_send(false)`），避免干扰目标复位电路。DTR 全程保持低、**不参与复位**。
- **握手速率由设备上已安装的 Bootloader 决定**：2026-12-04 之前的旧 Bootloader 固定 115200；新 SDK 的 Bootloader 用 `info.json` 的 `download.bootloader_br`（当前 6000000）。CLI 默认**自动探测**：先按包内 `download.bootloader_br` 握手，无应答再回退 115200/6000000；RTS/控制器自动复位时每个候选约 3 秒，人工复位时约 20 秒，最后一个候选使用完整 `uart_timeout`。`--loader-baud` 可固定速率、跳过探测。`download.bootloader_br` 描述的是**包内** Bootloader 装好之后的速率，所以旧设备 + 新包会先试 6 Mbaud 再回退 115200。
- 握手后的传输速率默认取 `download.force_br`（新 SDK 6000000，旧包 115200），也可用 `--baud` 覆盖；Bootloader 更新成功后，回连自动改用包内 `download.bootloader_br` 握手。
- 复位有三种方式：目标串口 **RTS→RESET**（`--rts-reset`，控制线只多接一根 RTS 到 RESET、DTR 不接；RESET 低有效接线已由 2026-12-01 COM38 实测确认。软件侧 **断言 RTS（`write_request_to_send(true)`）→ 保持脉宽（默认 100 ms，`--rts-reset-ms` 可改）→ 释放（`false`）→ `HELLO`**，脉冲与 `HELLO` 在同一个已打开句柄上，中间不重开串口；跨分区重连会先重开串口再在新句柄上脉冲）、外接光耦控制器的 EN 脉冲、人工复位。RTS 与 `--control-port` 互斥；RTS 只能复位到 Bootloader UART，**进不了 FEL**，需要进 FEL 时仍要靠控制器 CH EN/FEL 序列或人工按住 FEL 复位。F101 不使用 `--boot-wait-ms`，复位后的等待由握手窗口与启动标记窗口负责。
- **RTS 极性分软件与物理两层**：`write_request_to_send(true/false)` 分别是断言/释放 RTS；引脚实际电平由适配器与板级决定。本项目既有约定是 CH340X 一类适配器 **RTS# 反相输出**：断言（`true`）→ 引脚输出低 → 按低有效接线，RESET 被拉低（复位有效）；释放（`false`）→ RTS# 输出高 → RESET 释放。该极性与接线已由 2026-12-01 COM38 真机实测确认（RTS 100 ms 两次成功进入加载器）。
- 握手成功后可切到 1 Mbps / 2 Mbps / 6 Mbps（见 2.7）。

### 2.2 帧格式

线路字节为 `00 | COBS(帧体) | 00`，`00` 为帧分隔符：

| 字段 | 长度 | 说明 |
| --- | --- | --- |
| `version` | 1 | 帧格式版本，固定 `1`（与协议版本无关） |
| `command` | 1 | 命令号；应答为请求命令号按位或 `0x80` |
| `length` | 2 | 载荷长度（u16 小端），上限 4100 |
| `session` | 4 | 会话号（u32 小端），主机随机生成且非 0 |
| `sequence` | 4 | 命令序号（u32 小端），应答必须与请求一致 |
| `payload` | `length` | 载荷；应答首字节是状态码 |
| `CRC32` | 4 | CRC-32/IEEE（`crc32fast`），覆盖帧头与载荷，**不含本字段** |

解码要求：去掉前后 `00` 后做 COBS 解码，校验帧格式版本、长度字段与实际长度一致、CRC32 一致；任何一项不符都按噪声丢弃。COBS 码字为 0 或越界视为坏帧。

### 2.3 命令号

| 命令 | 值 | 本工具是否实现 | 说明 |
| --- | --- | --- | --- |
| `HELLO` | `0x01` | 是 | 握手，固定序号 `0` |
| `BEGIN` | `0x02` | 是 | 开始一次镜像传输 |
| `DATA` | `0x03` | 是 | 一个数据块（载荷 = 偏移 u32 + 数据） |
| `COMMIT` | `0x04` | 是 | 提交，设备擦写并整区读回 |
| `STATUS` | `0x05` | 是 | 会话内状态，**不推进序号** |
| `ABORT` | `0x06` | 否（仅常量） | 本工具不发送 ABORT |
| `BAUD` | `0x07` | 是 | 切换速率 |
| `PARTINFO` | `0x08` | 是 | 查询分区表 |
| `ERASE` | `0x09` | 是 | 独立擦除 kv/littlefs |
| `RAMRUN` | `0x0A` | 否 | 从 PSRAM 执行 |
| `NORREAD` | `0x0B` | 否 | 读 NOR |
| `RAMREAD` | `0x0C` | 否 | 读 RAM |
| `RAMLOAD` | `0x0D` | 否 | 写 RAM |
| `RAMEXEC` | `0x0E` | 否 | 执行 RAM |
| `INFO` | `0x0F` | 否 | 设备信息 |
| `RESET` | `0x10` | 是 | 软件复位（需要能力位 bit6） |
| `MAINTAIN` | `0x11` | 是 | 维护写授权（`bootloader`/`res`） |

### 2.4 状态码

| 值 | 名称 | 含义 |
| --- | --- | --- |
| 0 | `OK` | 命令成功 |
| 1 | `BAD_FRAME` | 帧已通过外层校验，但载荷或当前状态不符合要求 |
| 2 | `BAD_SEQUENCE` | 命令序号或数据块偏移不匹配 |
| 3 | `BAD_IMAGE` | 镜像长度、头记录或 CRC 不符 |
| 4 | `BUSY` | `COMMIT`/`ERASE` 正在擦写和读回 |
| 5 | `FLASH_ERROR` | Flash 几何、读写、擦除或等待失败 |
| 6 | `VERIFY_FAILED` | Flash 读回与待写入数据不一致 |
| 7 | `UNSUPPORTED` | codec、分区 ID 或参数不受支持 |

### 2.5 会话、序号与重发

- `HELLO` 固定用序号 `0`，在 15 秒窗口内约每 50 毫秒重发一次。
- 除 `HELLO` 外的每条命令发送前把序号 +1；`STATUS` 是会话内查询，不推进序号。
- 普通命令（含 `DATA`）最多 5 次，每次重发**逐字节相同**（同序号同内容）；设备据此返回上一结果而不重复推进。
- `COMMIT` / `ERASE` / `RESET` 只发一次，不自动重发。
- `COMMIT` / `ERASE` 收到 `BUSY` 时按应答载荷前 4 字节报告进度，并重新开始计时（默认 25 秒）。
- 等待应答时，文本噪声、坏帧、其它会话或其它序号的帧全部丢弃。
- **一旦某个分区 `COMMIT` 返回 `OK`，设备就进入 `COMMITTED`**：除 `RESET` 外的命令（`BAUD`、`PARTINFO`、`BEGIN`、`MAINTAIN`、`ERASE`…）一律回 `BAD_SEQUENCE`，同一会话的 `HELLO` 仍会应答但后续命令依然不可用；`COMMITTED` 期间约 2 秒没有命令，设备会自动启动应用。解除方式只有两类：`RESET` 命令，或真正的物理复位（断电重新上电、控制器 EN 脉冲、目标串口 RTS 脉冲）。`main.c` 里 `HELLO` **不会**清 `phase`，来自不同会话号的帧会被直接忽略——换一个新会话号重新 `HELLO` 绕不过 `COMMITTED`。本工具因此在**每个分区写完之后丢掉旧会话、重新打开串口、真正复位（RTS 脉冲 / EN 脉冲 / 人工）并重新握手**，绝不在同一个会话里连写多个分区（见 3.3 与 6）。

### 2.6 HELLO 应答与能力位

`HELLO` 应答载荷有两种长度：

| 长度 | 字段 |
| --- | --- |
| 12 字节 | `protocol_version`(u32) / `app_limit`(u32) / `installed_size`(u32)；版本 1 加载器没有能力字，按 0 处理 |
| 16 字节 | 上三字段 + `capabilities`(u32) |

- 协议版本为 `0` 或高于本工具支持的最高版本 `2` 时**直接报错**（提示升级工具），绝不按旧字段猜答案，也不会因此降级去动 FEL。
- 其它长度按噪声处理，继续在握手窗口内重发。

能力字：

| 位 | 名称 | 含义 | 本工具用法 |
| --- | --- | --- | --- |
| 0 | `RAW` | 明文传输 | 记录用 |
| 1 | `DEFLATE` | deflate 传输 | 有则优先压缩 |
| 2 | `PARTITION` | 分区命令 | app/script/kv/littlefs 写入与完整刷机必需；库 API 显式写 `res` 也要求它 |
| 3 | `RAMRUN` | 从 PSRAM 执行 | 不使用 |
| 4 | `NORREAD` | 读 NOR | 不使用 |
| 5 | `RAM_DEBUG` | RAM 调试命令 | 不使用 |
| 6 | `DEVICE_CONTROL` | `INFO`/`RESET` | 有则优先用设备 RESET 重启，否则用目标串口 RTS、控制器 EN 或人工复位 |
| 7 | `MAINTENANCE` | 维护写（`bootloader`/`res`） | Bootloader 的 UART 维护写必需；库 API 显式写 `res` 也要求；完整 `run` 的普通分区写入不要求 |
| 16..31 | `DATA` 上限 | 单帧 `DATA` 载荷上限 | 未声明按 1024 兜底，最大 4096 |

### 2.7 速率

`BAUD` 载荷是目标速率的 u32 小端，应答必须原样回显同一 4 字节：

- 可切到 `1000000` / `2000000` / `6000000`。
- 发 `BAUD` 之前先做**主机侧预检**：把主机串口切到目标速率再立刻切回当前握手速率（旧 Bootloader 115200，新 Bootloader 6000000）。预检失败（驱动/适配器不支持该速率）时**不发送 `BAUD`**，链路仍停在握手速率——否则设备已经切速、主机还停在旧速率，只能复位重来。
- `115200` 只能作为握手/回退速率，**不能**用 `BAUD` 切回；设备复位/提交后回到各自 Bootloader 的握手速率，主机侧用 `restore_default_baud` 本地切回。
- 握手已经是 6 Mbaud 时，传输速率不能设成 115200；CLI 在打开硬件前直接拒绝这种组合。
- 切速后先丢旧速率残留字节，再用同会话 `STATUS` 确认；确认失败提示复位后重新握手。
- 单帧 `DATA` 载荷：115200 档 1024 字节，高速档 4096 字节，并且不超过设备能力字声明的上限。

### 2.8 PARTINFO 与分区 ID

`PARTINFO` 应答 = `count`(u32) + `count` 个 12 字节条目（`offset` / `size` / `flags`，各 u32 小端），数组下标即分区 ID：

| ID | 分区 | 本工具能否经 UART 写 |
| --- | --- | --- |
| 0 | `app` | 写（需 `app_limit` 容量检查） |
| 1 | `script` | 写 |
| 2 | `kv` | 写 / 独立擦除 |
| 3 | `littlefs` | 写 / 独立擦除 |
| 4 | `bootloader` | 维护写（`MAINTAIN(4)`，需 `MAINTENANCE`）；普通写拒绝 |
| 5 | `upgrade` | **不写**（只读） |
| 6 | `res`（协议名；2026-12-04 起的六段布局无对应条目） | 普通写拒绝；只有库 API 显式传 `res` 镜像时才是单次维护写（CLI 无入口） |

上表的 ID 是本工具按分区名映射的固定值（`app`=0 … `res`=6），写前一律用设备 `PARTINFO` 的 `offset`/`size` 核对几何并检查分区自身 flags。分区 4 只能走维护写：`MAINTENANCE` 能力 + `MAINTENANCE` flag 齐全才发 `MAINTAIN(4)`，普通写入口会明确拒绝。分区 6 在六段布局里没有对应条目，完整 `run` 与 CLI 都没有任何命令会写它，只有库 API 显式传 `res` 镜像时才走单次维护写。

`flags` 位：bit0 `WRITE`、bit1 `ERASE`、bit2 `APP_IMAGE`、bit3 `READ`、bit4 `MAINTENANCE`、bit5 `BOOT_IMAGE`。写前除能力位外，还要求分区自身具备对应 flag（维护写要 bit4——`res` 与 `bootloader` 都是；其它要 bit0，独立擦除要 bit1），并且设备的 `offset`/`size` 必须与固件包完全一致，否则报「分区几何不一致」并停止。唯一的例外是 Bootloader 维护写：它正是用来修几何的，因此不比对 `offset`/`size`，只要求条目存在且带 `MAINTENANCE` flag（见 3.1）。

## 3. 分区写入（UART）

### 3.1 BEGIN 的三种长度

| 目标 | 长度 | 字段顺序 |
| --- | --- | --- |
| `app`，明文 | 8 字节 | `image_size`(u32) / `image_crc32`(u32) |
| `app`，deflate | 16 字节 | 上两项 + `packed_size`(u32) + `codec`(u32=1) |
| 其它分区（`script`/`kv`/`littlefs`/`res`，以及 `bootloader` 维护写），任意编码 | 20 字节 | 前四项 + `partition_id`(u32) |

- `image_size` 是解压后的镜像字节数，`image_crc32` 是原始镜像的 CRC32。
- `app` 还要求 `image_size` 不超过握手返回的 `app_limit`（含 4 KiB 应用头的上限）。
- `BEGIN` 应答 4 字节，表示已接收字节数，必须为 0。
- `res`（库 API）与 `bootloader`（维护写）在 `BEGIN` 前先发一次 `MAINTAIN`：载荷 = 分区 ID u32（`res`=6、`bootloader`=4），应答必须原样回显；授权只保留在当前会话、当前目标、一次 `COMMIT` 内。维护写不比对分区几何（几何不符正是它要修复的状态），只要求条目存在且带 `MAINTENANCE` flag。

### 3.2 传输与压缩

- `DATA` 载荷 = 偏移 u32 小端 + 数据块；应答 4 字节回显累计接收字节数，必须等于本机已发送的偏移终点。
- 编码选择：设备声明 `DEFLATE` 时用标准 zlib（RFC 1950）级别 9 压缩，**只有压缩后更小才用**，否则退回明文；实际使用的编码写进报告（`raw` / `deflate`）。
- 压缩只影响串口上传，NOR 里落地的始终是原始镜像。
- `DATA` 超时 = 500 毫秒 + (10 × 块长 / 当前速率) 秒，允许重发。

### 3.3 提交与读回

`COMMIT` 应答只在设备完成「整区擦除 → 逐页编程 → 整区读回核对」后返回 `OK`；中途通过 `BUSY` 帧报告进度。

- `COMMIT` 不重发：擦写已经开始，重发只会打扰设备。
- 只有 `COMMIT` 返回 `OK`，主机才把该分区记为 `readback_verified = true`；任何其它状态或超时都按失败处理，后续分区不再写入。
- **`COMMIT OK` 之后设备停在 `COMMITTED`**（见 2.5）：同一会话里连 `PARTINFO` 都不可用，换会话号也不会被设备接受，而且约 2 秒后会自动启动。本工具因此把「写下一个分区」实现成完整重来：丢弃旧会话 → 重新打开串口 → 复位（目标串口 RTS 脉冲 / EN 脉冲 / 提示人工复位）→ `HELLO` → 复核能力位 → 重新切速（没有真正复位就写不了，只换会话号无效）。顺序不变（`app → script`；script 只在有脚本来源时写）；每次写入都在**新会话**里进行，报告里的 `hello` 是最后一次（即真正用于写入的）握手。
- 用 `--rts-reset` 时，上面的「复位」就是在**本次连接刚打开的那个句柄**上做 RTS 脉冲（断言 `true` → 保持脉宽（默认 100 ms）→ 释放 `false`），随后在同一句柄上 `HELLO`；写下一个分区前的重连会**先关闭旧串口、重新打开**，再在新句柄上脉冲。脉冲前主机侧先本地切回 115200（设备复位后不会回到高速档）。RTS 脉冲只发一次，失败即中止，不重试（重试会把设备按在复位里）。
- 镜像本身的字节数与 SHA-256 在主机侧已核对（包内镜像），自定义镜像则受分区容量与设备 `PARTINFO` 几何约束。

### 3.4 独立擦除

`ERASE` 载荷 = 分区 ID u32，只允许 `kv` / `littlefs`，且分区必须置位 `ERASE` flag。应答 4 字节是设备报告的擦除字节数，必须等于分区容量；成功时报告 `readback_verified = true`（设备确认首扇区读回全 `0xFF`）。

### 3.5 状态与复位

- `STATUS` 应答固定 20 字节：`phase` / `received` / `last_status` / `installed_size` / `installed_payload_crc32`（各 u32）。`phase`：0 空闲、1 接收中、2 擦写中、3 已提交、4 失败。
- `RESET` 需要能力位 bit6；应答只证明设备接受复位，之后主机侧切回 115200。**复位应答不是启动证据**。
- `COMMITTED` 状态下 `RESET` 是唯一被接受的命令。`RESET` 失败（无应答/超时）**不再直接判失败**：设备本来就会在约 2 秒后自动启动，工具继续等待启动行（`F101_CSDK_BOOT`/`F101_BOOT`）与就绪证据（`F101_CSDK_READY`/`F101_UART_READY` 或 `LuatOS@` 版本行），但报告里的复位来源写成 `automatic`（"COMMIT 后自动启动（RESET 未成功）"），绝不冒充 `device`。

## 4. FEL 路径（只写 Bootloader，S3/S4 相同）

USB FEL 是 F101 的 BROM 下载通道，与 Allwinner FEL 同源，帧格式按 xfel v1.4.0 `fel.c`。**本节对 S3 与 S4 完全适用**：两个型号走同一条 FEL 路径，FEL 只写 NOR 的 Bootloader 区。FEL 不初始化 PSRAM（那是 SDK `fel_psram.py` 的职责，本工具没有对应实现），因此也不需要按 16 MiB / 32 MiB 做型号区分。

- USB 设备：VID `0x1F3A` / PID `0xEFE8`；版本握手返回的 chip id 必须是 `0x00193700`，否则明确报「请确认设备处于 FEL 模式」。
- 选择器 `--fel-device`：`auto`（缺省，要求恰好一个设备）或 `bus:port`（如 `1:2-4-2`）；多个设备且未指定时列出候选并拒绝。
- 每笔传输：32 字节 `AWUC` 请求（magic `"AWUC"`、`length`、固定 `0x0c000000`、`request`、`length2`、补齐），数据，13 字节 `AWUS` 应答（校验 magic 与长度）。
- AWUC request：写 `0x12`、读 `0x11`。
- FEL 命令是 16 字节帧（`request` u32 / `address` u32 / `length` u32 / 补齐）：`0x001` version、`0x101` write、`0x102` exec、`0x103` read。
- 单次读写按 65536 字节分块，Bulk 传输按 128 KiB 分块，单次传输超时 10 秒。

### 4.1 SPI helper

FEL 只提供内存读写/执行，访问 NOR 必须下载 helper：

- helper 机器码原样取自 xfel v1.4.0 `chips/f101.c::chip_spi_init` 的 `payload[]`（1112 字节，SHA-256 在单元测试里锁定）。
- 地址：helper `0x00028000`、命令缓冲 `0x00029000`（上限 4096 字节）、swap 缓冲 `0x0002A000`（8192 字节）。
- 上电流程：写 payload → `SPI_CMD_INIT` + `SPI_CMD_END` 触发一次执行；之后每条命令写入命令缓冲再 `exec` helper。
- 识别顺序与 xfel 相同：先读 SFDP 基本参数表，失败再退回 JEDEC ID 表；容量、地址长度、擦除/写使能指令必须齐全。
- 擦除按「尽量大的块」依次尝试 256 KiB → 64 KiB → 32 KiB → 4 KiB。
- **与 xfel 的唯一差别**：单条 `PROG` 额外按 NOR 页大小（256 字节）截断，避免跨页写入时地址在芯片内部回卷。

### 4.2 Bootloader 烧录计划

镜像字节来自包内 `bootloader` 分区，地址与容量全部取自元数据，调用方无法指定任意 flash 地址：

1. 镜像非空、长度等于元数据 `bytes`、SHA-256 等于元数据 `sha256`、镜像区间落在 `bootloader` 分区内。
2. **eGON 结构校验（宿主端等价于 SDK `main.c::boot_image_valid`）**：长度 ≥ 8192 字节、按 8192 字节对齐、不超过分区容量、`image+4` 是 `"eGON.BT0"`、`image+16` 的长度字段等于实际字节数、首指令是 `JAL`（低 12 位 `0x6f`）且解码后的跳转目标落在 `[0x40, size)`、校验和满足 BROM 规则（第 3 个字按常数 `0x5f0a6c39` 求和后等于 `image+12`）。任何一条不符都在打开 USB 之前拒绝——只核对 SHA-256 说明不了镜像能被 BROM 引导。
3. 按 SOC 的 `erase_size` 计算擦除窗口；连上芯片后再按实际擦除块（SFDP/JEDEC 报的最小块）重算，并要求擦除窗口与镜像区间都完全落在分区内——否则直接拒绝，不会擦到 `app`。
4. 校验芯片容量等于 SOC 的 `flash_size`，不一致时不擦除。
5. 擦除 → 每 4096 字节写入 → 整段回读 → SHA-256 与包内哈希比对。
6. 断电/取消可能留下不完整的 Bootloader：只能重新进入 FEL 再刷一次；这也是 UART 维护写失败后必须降级 FEL、而不是反复擦写的原因。

许可证：`fel.rs` / `spinor.rs` / `payload.rs` 是 xfel 的衍生作品，按 MIT 使用与分发，全文见 `crates/luatos-flash/src/f101/XFEL-LICENSE`。

## 5. 分区职责：Bootloader 双通道，FEL 只刷 Bootloader

| 分区 | 通道 | 命令入口 |
| --- | --- | --- |
| `bootloader` | UART 维护写优先，失败降级 USB FEL（S3/S4 相同） | `flash bootloader`；`flash run` 等在 `--update-bootloader` 授权后按需更新 |
| `app` / `script` | UART | `flash run`（先 app；带 `--script` 或包内有脚本时再写 script）、`flash script` |
| `res` | UART（单次维护写，仅库 API 显式传镜像） | 库 API 显式写 res；workflow 与 CLI 都无入口；完整 `flash run` 不写 |
| `kv` / `littlefs` | UART | `flash-fs`（littlefs 写入）、`clear-kv` / `clear-fs`（擦除） |
| `upgrade` | 不写 | 只读 |

设计约束：

- USB FEL 只提供「刷 Bootloader」一条上层入口，不允许任意地址写 NOR；UART 侧的 Bootloader 写入也只有维护写一条入口。
- UART 层普通写明确拒绝 `bootloader` / `upgrade`：`bootloader` 只能走维护写（`MAINTAIN(4)` 授权 + 主机侧 eGON 校验），库 API 显式写 `res` 同样必须先申请维护授权（workflow 与 CLI 无入口）。
- Bootloader 镜像先在主机侧校验（包内字节数/SHA-256、分区容量、eGON 结构），失败直接报错，两条通道都不写、也不碰 FEL。
- 有控制器时，FEL 完成后立即释放 CH4（FEL 触点会短路 NOR 片选），否则后续 UART/NOR 访问会失败。

## 6. 升级决策：全量比对分区表，先 UART 后 FEL

S3 与 S4 走同一份流程，没有型号分支；顺序固定，不因「觉得版本旧」而升级 Bootloader：

1. 打开目标串口失败、`--rts-reset` 与 `--control-port` 同时给出（互斥）、端口/通道/速率/选择器非法、`.soc` 或镜像校验失败 → 直接报错，**不碰 FEL**。
2. 打开目标 UART，让设备回到 Bootloader（三种复位：目标串口 RTS 脉冲 `--rts-reset`；有控制器则 CH3 EN 脉冲；都没有则提示人工复位），在 120 秒窗口内反复 `HELLO`。复位一律在**串口打开之后**执行，避免漏掉复位后的第一轮 `HELLO`。
3. 握手成功后**一次性全量比对**设备 `PARTINFO` 与包内 `partitions.json`：任一分区 offset/size 不符，或包内分区在设备 `PARTINFO` 里缺项，都判定需要更新；**设备上多出的 `PARTINFO` 条目不算不一致**。能力位不足同样判定需要更新，且能力检查优先于几何比对（缺能力时 `PARTINFO` 不可信，按空表处理也会落到「缺项」）。
4. 不需要更新且能力满足 → 直接切速写入，**完全不访问 FEL**。
5. 需要更新但未授权 → 报错停下，提示加 `--update-bootloader` 或改用 `flash bootloader`。
6. 需要更新且已授权（`--update-bootloader`，或显式执行 `flash bootloader`）→ 先发 `MAINTAIN(4)` 做 UART 维护写（帧序 `PARTINFO` → `MAINTAIN(4)` → `BEGIN` → `DATA` → `COMMIT`）。
7. UART 维护写失败时分两类处理：**主机侧校验失败**（包内 SHA-256、容量、eGON 结构）直接报错，不写 Bootloader 也不碰 FEL；**设备侧或通信问题**才探测 FEL——已枚举到就直接写，否则进入 FEL 模式（控制器 CH EN/FEL 序列，或人工按住 FEL 复位）后写 Bootloader。握手完全没有应答（`NoLoader`）时没有 UART 会话可写，直接进入这一步的 FEL 探测。
8. 写完松开 FEL、复位回 UART、重新握手并重新比对：**握手成功但仍不一致 → 报错停下，不再二次写入**。回连握手失败分两支：**UART 维护写成功但回连握手失败 → 再降级 FEL 只写一次**；**FEL 写完回连握手失败 → 直接按「两条通道都失败」收尾，不会再写一次**。
9. 两条通道都失败时，错误信息写明「设备可能已无法从 NOR 启动，需要按住 FEL 上电」。
10. 每写一个分区（`COMMIT OK` → `COMMITTED`）都要复位、重新打开串口并重新握手，才能写下一个分区；启动验证留在最后一个分区那次会话上。
11. 协议版本为 0 或高于 2 属于兼容性/配置错误，直接返回，不降级去动 FEL。

`flash bootloader` 省略 `--port` 时没有 UART 会话，直接从第 7 步的 FEL 探测开始；给了 `--port` 就先走第 6 步的 UART 维护写。该命令**不需要** `--update-bootloader`（它本身就是显式更新），也接受 `--rts-reset`（只用于 UART 通道的复位）。`--update-bootloader` 只是**授权开关**（默认关闭），不改变判定阈值与降级策略。

各操作要求的能力位：

| 操作 | 必需能力 | 说明 |
| --- | --- | --- |
| `flash run`（S3/S4） | `PARTITION` | 只写 app（有脚本来源时再写 script）与启动验证 |
| 库 API 显式写 `res`（CLI 无入口） | `PARTITION` + `MAINTENANCE` | 单次维护写；`flash-res` 不支持 |
| `flash script` | `PARTITION` | 只写 script（S3/S4 相同）；包内没有脚本镜像时必须给 `--script`/`--bin`，否则在开串口前报错 |
| `flash-fs` / `clear-fs` / `clear-kv` | `PARTITION` | littlefs 写；kv/littlefs 擦除（S3/S4 相同） |
| Bootloader 的 UART 维护写 | `MAINTENANCE`（外加上面的操作能力） | 缺 `MAINTENANCE` 时维护写算设备侧失败，自动降级 FEL |
| `flash bootloader`（省略 `--port`） | 无（不握手） | 只走 USB FEL |

`DEFLATE`、`NORREAD`、`DEVICE_CONTROL` 都是可选增强：缺少 deflate 只走明文、缺少 `RESET` 就按「目标串口 RTS → 控制器 EN → 人工」改用别的复位方式，不因此把加载器判成「版本过低」。

`F101CTL HASHFW` 在 SDK 侧已停用，**本工具不发送、也不把它作为任何判定条件**；启动证据只认下一节的 UART 标记。

## 7. 完整时序

### 7.1 人工（没有外接控制器，也没有 RTS 接线）

`luatos-cli flash run --soc <101.soc> --port COM36`（只走其中一条分支：能力与布局都满足走 4–5；需要更新 Bootloader 时**未授权停在 5**，加了 `--update-bootloader` 才走 6–7）：

1. 校验参数 → 加载并校验 `.soc` → 在内存里读完角色镜像（S3/S4 都是 bootloader/app；旧包还带 script）并核对字节数与 SHA-256。**eGON 结构校验作用于写入 Bootloader 的两条通道**（UART 维护写与 FEL，见 4.2），S3/S4 相同。
2. 打开 COM36（115200 8N1、DTR 低、RTS 释放），提示「无控制器：请保持 FEL 松开，手动 EN 复位或断电重新上电」。**先打开串口再 EN 复位**，复位后的 HELLO 不会漏。
3. 人工复位后工具持续握手（120 秒窗口，每轮 `HELLO` 内部 15 秒重发）。这个窗口默认给足 2 分钟，就是为了人慢一点也不会被误判成「没有 Bootloader」而去擦写 FEL。
4. 握手成功、能力足够且分区表一致：切速（可选，先做主机侧预检）→ 每次写入前 `PARTINFO` 核对分区几何 → `BEGIN`/`DATA`/`COMMIT` 写 `app`。
5. `app` 的 `COMMIT OK` 之后设备进入 `COMMITTED`：丢弃会话 → 重新打开串口 → 提示再次人工复位 → `HELLO` → 复核能力 → 重新切速 → 写 `script`（只在有脚本来源时：`--script` 合成的 LuaDB 或旧包自带的 `script.bin`；新 SDK 的包两者都没有时跳过，脚本分区保持设备现状）。顺序固定为 app → script（S3/S4 相同），只是每个分区都在新会话里写。
6. 握手失败、能力不足或分区表不一致且已授权：有 UART 会话时先做 `MAINTAIN(4)` 维护写；维护写失败（设备侧/通信）再提示「按住 FEL 触点，再手动 EN 复位/重新上电」，检测到 `1F3A:EFE8` 后提示松开 FEL，静置约 800 毫秒后复查设备仍在，再走 FEL 只刷 `bootloader` 并整段读回。S3/S4 相同。
7. FEL 完成后提示「再次手动 EN 复位/断电重新上电，回到 Bootloader UART」，**先重新打开串口再复位**，重新握手、确认能力、再写 app/script（每次 COMMIT 后同样重连）。
8. 最后一个分区写完后不再重连：在最后一次会话上优先用设备 `RESET`（有 bit6），否则按「目标串口 RTS → 控制器 EN → 人工」退让；在同一条 UART 上等待启动行 `F101_CSDK_BOOT`/`F101_BOOT source=<source_id>` 与就绪证据（`F101_CSDK_READY`/`F101_UART_READY`，或标准 `luat_main()` 的 `LuatOS@<型号>` 版本行），超时 35 秒。`RESET` 失败时继续等自动启动，来源记为 `automatic`。

### 7.2 RTS 复位（RTS→RESET 接线，无控制器）

`luatos-cli flash run --soc <101.soc> --port COM38 --rts-reset [--rts-reset-ms 250]`：

接线：目标串口适配器的 **RTS 接核心板 RESET（低有效，2026-12-01 COM38 实测确认）**，**DTR 不接**；DTR 全程保持低、不参与复位。软件侧 `write_request_to_send(true)` 为断言 RTS、`false` 为释放；引脚电平按适配器极性（CH340X 一类 RTS# 反相：断言 → 引脚低 → RESET 有效）。本次 COM38 适配器已确认，其它适配器仍需核对极性与接线。

1. 参数校验：`--rts-reset` 与 `--control-port` 互斥、脉宽必须 > 0，非法直接报错。
2. 打开 COM38（115200 8N1、DTR 低、RTS 释放即 `write_request_to_send(false)`）。
3. **在刚打开的句柄上**执行复位：断言 RTS（`true`）→ 保持 `--rts-reset-ms`（默认 100 ms）→ 释放（`false`）；脉冲前先本地切回 115200。随后立即在同一句柄上 `HELLO`（RTS 与 `HELLO` 之间不回关串口、不改接线）。
4. 握手成功且能力足够 → 切速 → 按分区写入；每个分区 `COMMIT OK` 之后**先关闭旧串口、重新打开**，再在**新句柄**上做一次完全相同的 RTS 脉冲，然后 `HELLO`、复核能力、重新切速，写下一个分区。
5. 握手失败/能力不足/分区表不一致且已授权：先走 UART 维护写，失败再走 FEL 只修 Bootloader（`--rts-reset` 与 FEL 不冲突；FEL 后的回连也用 RTS 复位回 UART）。S3/S4 相同。
6. RTS 脉冲失败（断言/释放失败、适配器不支持）→ 立即中止，不继续握手、不写任何分区，也不会因此去碰 FEL。
7. 启动验证仍优先设备 `RESET`（有能力位时），否则在**最后一个会话的句柄**上用 RTS 脉冲（不再重开串口）；报告 `boot.reset` 记为 `rts`，文本模式显示「复位来源 目标串口 RTS」。
8. F101 不使用 `--boot-wait-ms`：复位后的等待由 120 秒握手窗口与 35 秒启动标记窗口负责。

### 7.3 自动（外接光耦控制器）

在 7.1 的基础上把人工步骤换成控制器动作，其余完全相同（S3/S4 相同）：

- 进入 UART：先打开串口，再释放 FEL 通道、给 EN 通道 500 毫秒脉冲；随后照常握手。每个分区 `COMMIT` 后的重连也走这一套（先 open、再 EN）。
- 进入 FEL：释放 CH4 → CH3 ON 保持 300 毫秒 → CH4 ON → CH3 OFF → 每 250 毫秒轮询 `1F3A:EFE8`，直到 `fel_timeout`（120 秒）。探测错误分两类：**多设备歧义、`--fel-device` 选择器未命中、chip id 不是 `0x00193700` 立即报错**（轮询不会改变结果，绝不退化成「等满 120 秒也没出现」）；**枚举 USB、打开设备（权限/被占用）、版本握手与传输失败是可重试的**，在窗口内继续轮询，超时时把最后一次错误一起报出来（udev/Windows 的枚举与驱动就绪竞态只是慢一点，不是配置错误）。
- 枚举成功后释放 CH4、静置 100 毫秒再复查设备仍在（只靠 FEL 触点供电会掉设备）。
- 刷完 Bootloader 后立刻释放全部通道，再回 UART 模式。
- 没有 `RESET` 能力时按「目标串口 RTS → CH3 EN → 人工提示」选择复位方式。

控制器串口是 9600 8N1 的 4 字节帧（详见下一节），与目标 115200 烧录口**必须是两个不同端口**。

### 7.4 只刷 Bootloader

`luatos-cli flash bootloader --soc <101.soc> [--port COM36] [--control-port COM15]`（S3/S4 相同）：

1. 参数校验（允许省略 `--port`；`--rts-reset` 与 `--control-port` 互斥、脉宽必须 > 0）。
2. 加载包、要求存在 bootloader 镜像，并在打开任何硬件之前完成主机侧校验（包内字节数/SHA-256、分区容量、eGON 结构）。主机侧校验失败直接报错，**不写 Bootloader 也不碰 FEL**。
3. 给了 `--port`：打开串口 → 复位回 Bootloader（RTS 脉冲 / 控制器 EN / 人工）→ `HELLO` → 发 `MAINTAIN(4)` 做 UART 维护写（`PARTINFO` → `MAINTAIN(4)` → `BEGIN` → `DATA` → `COMMIT`）。
4. UART 维护写失败（设备侧或通信问题）：探测 FEL；已枚举到就直接写，否则有控制器则自动进入 FEL，没有则提示人工按住 FEL + 复位并轮询设备。
5. 省略 `--port` 时没有 UART 会话，直接从第 4 步的 FEL 探测开始。
6. FEL 只写 bootloader：擦除 → 写入 → 回读 SHA-256；写完松开 FEL、复位回 UART 重新握手并重新比对，仍不一致则报错停下（不再二次写入）。
7. 释放通道，输出报告；**不做启动标记验证**（没有在最后打开 UART 等待应用启动）。

### 7.5 只写分区

- `flash script`：握手（需要更新 Bootloader 且已授权时按第 6 节先 UART 后 FEL；未授权则报错停下）→ 写 script → 结束，不等待启动标记。带 `--script <目录>` 时写的是**完整替换镜像**（只从目录构建 LuaDB，目录 `.lua` 编译为 64 位 luac、`--luac-debug` 生效；不读取、不合并包内 `script.bin`）；不带 `--script` 时写旧包的 `script.bin`，新 SDK 的包没有这个镜像，此时直接报错要求 `--script`/`--bin`；`--bin` 也是完整镜像直写。
- `flash-fs`：本地按 4096 字节块、以包内 `littlefs` 分区容量构建 LittleFS 镜像 → 写 littlefs。
- `clear-fs` / `clear-kv`：发 `ERASE`，要求设备报告的擦除字节数等于分区容量。

以上命令都接受 `--rts-reset`：复位就是目标串口自己在**本次连接打开的句柄**上断言/释放 RTS（跨分区重连时先重开串口再在新句柄上脉冲），与控制器互斥。

`flash script` / `flash-fs` / `clear-fs` / `clear-kv` 与 `flash run` 走同一段 `connect_uart`：握手成功后同样做全量布局比对与能力检查。命中「需要更新 Bootloader」时**未授权会直接报错**（与 `flash run` 是同一条错误），授权后按第 6 节先 UART 维护写、失败再降级 FEL；这几条命令都会因此重建会话后再继续写入/擦除。设备仍跑旧布局 Bootloader 时，这几条命令与 `flash run` 一样需要 `--update-bootloader`。

## 8. 控制器协议（光耦板）

- 串口 9600 8N1、无流控、DTR/RTS 低；通道 1..=4，EN 与 FEL 必须不同。
- 命令帧 `A0 <通道> <操作> <校验>`，校验 = 前三字节之和的低 8 位；操作 `03` = ON、`02` = OFF、`05` = 查询、`00` = 无应答的兼容 OFF（释放失败时的兜底）。
- 应答 `B0 <通道> <状态> <校验>`（0 = OFF、1 = ON）或 `E0 <通道> <错误码> <校验>`；校验不符或帧头未知按噪声丢弃。
- 应答窗口 500 毫秒，两条命令之间至少间隔 20 毫秒。
- **控制器 ACK 只证明命令已收到，不代表硬件状态。** 目标是否真的停住/进入 FEL，必须由 UART `HELLO` 与 USB 枚举复查。
- 默认 CH3 控核心 EN（核心板 R6 两端，ON 拉低 U7 的 EN）、CH4 控 FEL 触点；可通过 `--en-channel` / `--fel-channel` 覆盖。
- **PD5 / DOWN（GPIO 101）是保留的下载选择输入，本工具禁止操作**：自检、复位、烧录流程都不配置、不拉高、不拉低该脚，也不能把它当 EN 使用。

## 9. 清理、取消、读回与启动证据

### 9.1 清理

- 用过的控制器通道记录在报告 `cleanup.channels`；正常结束与失败路径都会 `release_all`。
- 单个通道没有应答时补发一次无应答的兜底 OFF，并把失败原因写进 `cleanup.errors`；控制器对象析构时还会再尽力清理一次。
- 清理失败不会被吞掉：成功刷机但通道释放未确认时，命令以非零退出并明确报错。

### 9.2 取消

- 取消标志在 FEL 擦除前、每个 4 KiB 写入/回读分块前、每个 `DATA` 块前、握手与轮询循环里检查。
- 取消发生在 FEL 擦写中途时 Bootloader 可能不完整，必须重新进入 FEL 重刷；UART 路径取消时 `COMMIT` 没有发出，NOR 未被改写，但**本工具不发送 `ABORT`**，设备停在接收态，需要复位后重新握手。
- 进入 UART 的 EN 脉冲中途取消由 `hold_then_release` 释放通道；进入 FEL 中途取消由清理阶段释放用过的通道。

### 9.3 读回证据

| 环节 | 证据 | 能证明什么 |
| --- | --- | --- |
| FEL Bootloader | 整段回读 SHA-256 与包内一致 | NOR 中 bootloader 与包内镜像一致 |
| Bootloader 的 UART 维护写 | `COMMIT` 返回 `OK`（设备整区擦写并读回），外加回连后 `PARTINFO` 重新比对通过 | NOR 中 bootloader 与包内镜像一致，且加载器自报的几何已与包一致 |
| UART 分区写 | `COMMIT` 返回 `OK` | 设备完成整区擦除、编程与整区读回核对 |
| UART 独立擦除 | 应答擦除字节数 = 分区容量 | 设备擦到分区末尾，首扇区读回全 `0xFF` |
| 启动 | `F101_CSDK_BOOT source=<source_id>` + 就绪证据（`F101_CSDK_READY`，或 `luat_main()` 的 `LuatOS@<型号>` 版本行）；旧 S3 固件为 `F101_BOOT source=<source_id>` + `F101_UART_READY` | 本次写入的构建确实启动到 LuatOS 主流程 |

### 9.4 启动证据

- 同时接受两代标记，`source=` 都必须与 `app.img` 里提取的 `source_id` 完全一致：
  - 当前 SDK 应用（`projects/luatos/main.c`）：`main` 开头输出纯文本 `F101_CSDK_BOOT board=<board> model=<model> source=<source_id>`；打开 SOC 二进制日志后，标准 `luat_main()` 的 `I/main LuatOS@<型号> base … bsp …` 位于 `0xA5` 帧的 V2 载荷里（文本字面量仍在原始字节流中，工具按原始流即可找到）。新 SDK 不再打印 `F101_CSDK_READY`，`LuatOS@` 版本行是主要就绪证据。
  - 旧 S3 固件：`F101_BOOT ... source=<source_id>`，应用就绪输出 `F101_UART_READY`。
- 启动行与就绪证据都要各自出现；就绪证据可以是显式标记（前后边界完整的 `F101_CSDK_READY`/`F101_UART_READY`），也可以是 `luat_main()` 的 `LuatOS@` 版本行——用户烧了不含 CSDK 标记的自定义脚本时仍能核对启动。`F101_CSDK_BOOT` 只是启动行，不能当成就绪；`starting at`、HELLO、COMMIT 或其它日志里的 `source=` 也不能顶替启动行。
- `source=` 与 `source_id` 不一致立即报错，不会因为「加载器接受了镜像」或「标记里出现过任意 source」就放行。
- 等待前先清空控制台缓存，避免把上一轮启动的标记当成本次证据。
- 复位顺序：设备 `RESET`（有能力位时优先）→ 目标串口 RTS 脉冲 → 控制器 CH3 EN 脉冲 → 人工复位。报告记录复位来源：`device`（设备 RESET）、`rts`（目标串口 RTS）、`controller`（CH3 EN 脉冲）、`manual`（人工复位）、`automatic`（`RESET` 失败/不可用，标记来自 `COMMIT` 后的自动启动）。
- `RESET` 失败不直接判失败：设备在 `COMMIT` 后约 2 秒自动启动，工具继续等标记，但报告写 `automatic` 并明确提示「RESET 未成功」，不会虚称复位成功。RTS/控制器复位失败则不同：它们是真的把设备按了复位，失败就中止，不继续等标记。
- 不能当作启动证据的东西：控制器 ACK、FEL 枚举成功、`RESET` 应答、`COMMIT OK`、`F101CTL HASHFW`（已停用）。

### 9.5 真机验收记录（F101S4，COM38，2026-12-01）

> **以下是历史验收记录**：当时的分区表还是七段（`bootloader`/`app`/`script`/`upgrade`/`reserved`/`kv`/`littlefs`，`littlefs` 在 `0xE80000`、`kv` 在 `0xE70000`），Bootloader 只有 S3 的 FEL 通道。现行六段布局见第 1 节、S3/S4 统一的双通道更新流程见第 6 节；下列记录**没有按新布局/新流程重跑**，其中的旧包、旧地址与「未走 FEL」等表述都只描述当时的状态。

- 初始包的应用控制台在 UART4（PE2/PE3），COM38 只能看到 Bootloader 跳转；用户选择重建同口固件。当前 SDK 重建的 F101S4 101 包经新 ELF 反汇编确认应用改用 UART1（PB0/PB1）。
- 最终包 `LuatOS-SoC_V1001_F101S4_101.soc`（`source_id=a2fa9b8030b173871fe3b8523a295cc87b31275c9a9dba2e525e61e65e5920dc`），release CLI 执行 `flash run --port COM38 --rts-reset --rts-reset-ms 100 --baud 115200 --tail-log-secs 10` 完整通过。
- 只写 app/script：app 2496960 字节 crc32=0x1B721F19、script 38480 字节 crc32=0xFC9368DC，均 deflate 传输、`COMMIT` 成功并由设备整区读回；Bootloader 未改动，未走 FEL。
- 两次加载器入口 RTS 100 ms 均成功；最终复位来源是设备 `RESET`（不是 RTS），报告 `rts_reset_ms=100`。工作流捕获匹配 `source_id` 的 `F101_CSDK_BOOT` 与 `F101_CSDK_READY`。
- 随后在同一条串口句柄上独立 RTS 复位并抓取 15 秒：32 MiB PSRAM 初始化、`starting at`、同一 `source_id` 的 `F101_CSDK_BOOT`、`F101_CSDK_LUA_LOG hello from Lua`、`F101_CSDK_READY` 均出现。
- 现场警告：`I/storage 101 LittleFS mount failed (-84), preserved`，随后 vfs 提示 `/main.lua` 无挂载匹配，但 Lua 日志与 READY 仍正常出现。**文件系统未验证通过，本次也不修复**。
- 仅 F101S4 真机，S3 的 2026-11-30 记录保持不变、本轮未做 S3 回归。自动化：`cargo test --workspace` 807 passed / 0 failed，`cargo fmt --all -- --check` 与 release 构建通过；标准 `cargo clippy --workspace -- -D warnings` 仍只被未改动的 `crates/luatos-flash/src/esp32/layout.rs:250`（`chunks_exact_to_as_chunks`）阻塞，放行该单条 lint 后其余通过，**不宣称标准 clippy 全绿**。

### 9.6 应用二进制日志与 ramdump（2026-12-05）

新 SDK 的 `projects/luatos` 默认打开 SOC 二进制日志（`include/f101_soc_log_config.h` 的 `F101_SOC_LOG_ENABLE`）：控制台只保留两条纯文本行（启动身份 `F101_CSDK_BOOT …` 和死机行 `F101_FAIL`），其余都是

```text
0xA5 + escape(24B 头 + payload + CRC16_LE) + 0xA5
escape: 0xA5 -> 0xA6 0x01, 0xA6 -> 0xA6 0x02
CRC16: Modbus 反射多项式 0xA001，初值 0
头: ms:u64 | address:u32 | len:u32 | cmd:u32 | sn:u16 | type:u8 | cpu:u8
```

- `cmd == 0` 是日志帧，`type == 3`（V2）的载荷是「格式串 + 原始参数」，主机渲染；`cmd != 0` 是命令帧。
- 应用日志速率取 `info.json` 的 `user.log_br`（新 SDK 6000000），与 Bootloader 的握手速率分开。`flash run --tail-log-secs` 和 `log view` 都用混合解码：纯文本行照常输出，`0xA5` 帧解码成日志条目。
- 死机（`panic`/FreeRTOS 异常）后设备进入 ramdump 服务窗口：发 `!!BS` 信标、寄存器与候选回溯；主机拉完后 `SET_RAMDUMP_FINISH` 或 20 秒无活动由设备自行重启。
- `log ramdump --port COM37 --baud 6000000 --out dump` 按以下顺序工作：
  1. 可选 `--trigger`：发 `ASSERT(3)`，等待 `!!BS` 并收集死机日志；
  2. `GET_RAMDUMP_INFO(4)`：返回 2 段 `{address, length}`（镜像/BSS 与 boot 栈/newlib 堆）；
  3. `GET_RAM_DATA(5)`：按 `--chunk`（默认 1024，设备上限 4096）分块读取，应答的 `address`/`len` 必须匹配，丢包按 `--retry` 重发；
  4. `SET_RAMDUMP_FINISH(16)`：设备重启；`--trigger` 模式随后等待纯文本 `F101_CSDK_BOOT` 作为重启证据。
- 每段内存写到 `ramdump_<index>_0x<address>.bin`；报告记录地址、声明长度、实际字节数、是否完成与是否看到重启行。`GET_RAM_DATA` 只接受设备声明的两段区间，不能读任意地址。

## 10. 默认超时与节奏

| 参数 | 默认值 |
| --- | --- |
| 普通命令应答 | 500 毫秒 |
| `HELLO` 重发窗口 / 间隔 | 15 秒 / 50 毫秒 |
| `COMMIT`、`ERASE` 单次等待 | 25 秒（`BUSY` 后重新计时） |
| 握手总窗口 | 120 秒（轮次间隔 50 毫秒；无控制器时靠人工复位或 RTS，窗口给足） |
| FEL 等待窗口 | 120 秒（轮询 250 毫秒；人工进入同样 250 毫秒） |
| 启动标记窗口 | 35 秒 |
| 控制器 EN 脉冲 / FEL 保持 / 释放静置 | 500 毫秒 / 300 毫秒 / 100 毫秒 |
| RTS 复位脉宽 | 100 毫秒（`--rts-reset-ms` 可改，必须 > 0） |

## 11. 限制

- **不做 PSRAM 初始化**：FEL 与 UART 两条通道都只写 NOR；S3 的 16 MiB / S4 的 32 MiB PSRAM 初始化在 SDK 的 `fel_psram.py` 里，本工具没有对应路径，也不做地址适配。这不需要按型号分支，也不影响 Bootloader 写入。
- **不支持任意地址写/读**：`flash raw`、`flash dump` 对 F101 明确拒绝；FEL 也不提供任意地址写 NOR 的入口。
- **不支持 `flash flash-res`**：`res` 只能通过库 API `luatos_flash::f101::write_partition(..., "res", ...)` 显式传镜像来写（需要 `MAINTENANCE`）；workflow 与 CLI 都没有写 `res` 的命令入口；六段布局里没有 `res` 条目，完整 `flash run` 也不写它。
- **不支持 `flash test`**：闭环测试路径未接入，刷完请用 `log view` 单独抓日志。
- **FOTA 走独立命令**：`fota build` 生成 OTA2 升级包（默认 `app`，包内有 `script.bin` 时一起打包；`--script-only` 只打脚本），不支持差分。刷机命令本身不写 upgrade 分区；设备侧 `fota` 库把包写进 upgrade 并写 FOM2 元数据，Bootloader 下次启动时应用。
- **不使用 `HASHFW`**：`F101CTL` 已停用，它既不是启动证据也不是失败原因。
- **禁止 PD5**：PD5/DOWN 既不是 EN 也不是 FEL，任何流程都不得操作。
- 单应用槽，没有断电自动回滚；写应用过程掉电需重新执行 UART 更新。Bootloader 损坏时，S3/S4 都可以再用 USB FEL 重刷（需要能进入 FEL：控制器 CH EN/FEL 序列，或人工按住 FEL 上电）；两条通道都失败时按提示「按住 FEL 上电」恢复。

## 附：实现索引

| 主题 | 位置 |
| --- | --- |
| 包格式与硬件前校验 | `crates/luatos-soc/src/f101.rs` |
| Bootloader 计划、FEL 烧录入口 | `crates/luatos-flash/src/f101/mod.rs` |
| Bootloader 更新判定、失败分类、UART→FEL 编排 | `crates/luatos-flash/src/f101/bootloader.rs` |
| 顶层编排、报告、能力门槛 | `crates/luatos-flash/src/f101/workflow.rs` |
| COBS/CRC32 帧、命令、分区写 | `crates/luatos-flash/src/f101/uart.rs` |
| AWUC/AWUS 与 FEL 命令 | `crates/luatos-flash/src/f101/fel.rs` |
| SPI helper 与 NOR 擦写 | `crates/luatos-flash/src/f101/spinor.rs`、`payload.rs` |
| 光耦控制器 | `crates/luatos-flash/src/f101/controller.rs` |
| CLI 参数与入口 | `crates/luatos-cli/src/{main.rs,cmd_flash.rs,reset_args.rs}` |
