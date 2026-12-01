# F101S3 刷机协议（101 分区固件包）

## 适用范围与验证状态

- 目标芯片：F101S3（`info.json` 的 `chip.type` 为 `f101` / `f101s3`），固件号 101。
- 上位机实现：`crates/luatos-flash/src/f101/`（`mod.rs` 顶层、`workflow.rs` 编排、`uart.rs` 串口加载器、`fel.rs` USB FEL、`spinor.rs` SPI NOR、`controller.rs` 光耦控制器），CLI 入口在 `crates/luatos-cli/src/cmd_flash.rs`，包解析在 `crates/luatos-soc/src/f101.rs`。
- 协议参考：SDK 的 `scripts/auto_flash/README.md` 与同目录 `flash_uart.py` / `auto_fel.py`；USB FEL 与 SPI helper 逐字节对齐 xfel v1.4.0（MIT，见 `crates/luatos-flash/src/f101/XFEL-LICENSE`）。
- 验证状态：**本文内容来自实现、SDK `loader/main.c` 与协议文本核对，不能当作真机验收记录。** 设备事实：任何 `COMMIT` 成功后 `phase=COMMITTED`；该状态下除 `RESET` 外的命令都回 `BAD_SEQUENCE`（同一会话的 `HELLO` 仍会应答，但 `PARTINFO` 等不行），约 2 秒后自动启动应用。解除 `COMMITTED` 只有两种方式：`RESET`，或者断电/EN 复位（芯片重新上电）；**换新会话号再 `HELLO` 不清 `phase`，不同会话号的帧会被设备忽略**。因此本工具**每个分区写入后都重新打开串口、真正复位并重新握手**——「一个 loader 会话连写 app/script/res」在真机上必然失败。2026-11-30 已完成人工真机验证：FEL Bootloader 读回一致，2 Mbps UART 的 app/script/res 设备读回一致，软件复位与断电冷启动均捕获匹配 `source_id` 的启动标记和连续心跳。当前没有外接光耦控制器，全自动路径（CH3 EN / CH4 FEL）仍未做无人值守实机验收；仓库里的 `mock.rs`、内存 NOR、假加载器只覆盖协议编码与编排分支，**不是实机证据**。

## 1. 101 分区 SOC 包

`.soc` 是 ZIP 归档，根目录 `info.json` 描述全部固件与地址，没有 legacy 的 `rom` / `script` / `download` 字段：

```json
{
  "format": "f101s3-partitioned-soc-v1",
  "firmware_type": 101,
  "chip": { "type": "f101s3" },
  "source_id": "f101-20260101-abcdef",
  "flash_size": "0x1000000",
  "erase_size": "0x1000",
  "psram": { "base": "0x40000000", "size": "0x1000000" },
  "partitions": {
    "bootloader": { "offset": "0x000000", "size": "0x020000" },
    "app":        { "offset": "0x020000", "size": "0x380000" }
  },
  "images": [
    {
      "partition": "bootloader",
      "file": "bootloader.bin",
      "offset": "0x000000",
      "size": "0x020000",
      "bytes": 40960,
      "sha256": "<64 位小写十六进制>"
    }
  ]
}
```

元数据规则（`luatos_soc::F101Package::load` 在打开任何硬件之前全部校验）：

- `format` 必须是 `f101s3-partitioned-soc-v1`，`chip.type` 必须归一化为 F101，`firmware_type` 必须是 `101`。
- `flash_size` > 0 且不超过 32 位地址空间；`erase_size` 缺省 4096，也必须 > 0。
- 每个分区 `offset + size` 不越界、不溢出、互不重叠；分区名不能为空或带首尾空白。
- 镜像的 `offset` / `size` 必须与所属分区完全一致；`bytes` > 0 且 ≤ 分区容量；`sha256` 必须是 64 位十六进制；文件名只允许简单相对名（不含 `/`、`\`、`:`、`..`）。
- 每个分区最多一个镜像，镜像文件必须真实存在于归档内，**读取时再核对一次 `bytes` 与 SHA-256**。
- 完整刷机（`flash run`）要求 `bootloader` / `app` / `script` / `res` 四个角色镜像都存在，并要求 `source_id` 非空。

101 固件包的实际几何（16 MiB NOR，与 SDK 出厂包一致；工具本身不硬编码任何地址，全部取自 `info.json`）：

| 分区 | 偏移 | 容量 | 职责 |
| --- | --- | --- | --- |
| `bootloader` | `0x000000` | `0x020000` | eGON 引导，**只经 USB FEL 更新** |
| `app` | `0x020000` | `0x380000` | 应用镜像（`app.img`，含 4 KiB 应用头） |
| `script` | `0x3A0000` | `0x380000` | LuaDB 脚本镜像（`script.bin`） |
| `upgrade` | `0x720000` | `0x500000` | 升级/只读区，**本工具不写** |
| `res` | `0xC20000` | `0x250000` | 只读资源（字库等），**只能走单次维护写** |
| `littlefs` | `0xE70000` | `0x180000` | 用户文件系统 |
| `kv` | `0xFF0000` | `0x010000` | FSKV 键值区 |

## 2. 串口链路

### 2.1 物理参数

- 烧录/日志口：PD6/PD7（硬件 UART4），3.3 V TTL，共地，TX/RX 交叉。
- 默认 115200 8N1，无流控；打开时显式把 DTR/RTS 拉低，避免干扰目标复位电路。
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
| `MAINTAIN` | `0x11` | 是 | 维护写授权（`res`） |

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
- **一旦某个分区 `COMMIT` 返回 `OK`，设备就进入 `COMMITTED`**：除 `RESET` 外的命令（`BAUD`、`PARTINFO`、`BEGIN`、`MAINTAIN`、`ERASE`…）一律回 `BAD_SEQUENCE`，同一会话的 `HELLO` 仍会应答但后续命令依然不可用；`COMMITTED` 期间约 2 秒没有命令，设备会自动启动应用。解除方式只有两种：`RESET`，或者断电/EN 复位（芯片重新上电）。`main.c` 里 `HELLO` **不会**清 `phase`，来自不同会话号的帧会被直接忽略——换一个新会话号重新 `HELLO` 绕不过 `COMMITTED`。本工具因此在**每个分区写完之后丢掉旧会话、重新打开串口、真正复位并重新握手**，绝不在同一个会话里连写 app/script/res（见 3.3 与 6）。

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
| 2 | `PARTITION` | 分区命令 | app/script/kv/littlefs/res 写入必需 |
| 3 | `RAMRUN` | 从 PSRAM 执行 | 不使用 |
| 4 | `NORREAD` | 读 NOR | 不使用 |
| 5 | `RAM_DEBUG` | RAM 调试命令 | 不使用 |
| 6 | `DEVICE_CONTROL` | `INFO`/`RESET` | 有则用设备 RESET 重启，否则用控制器 EN 或人工复位 |
| 7 | `MAINTENANCE` | 维护写（bootloader/res） | `res` 写入与完整刷机必需 |
| 16..31 | `DATA` 上限 | 单帧 `DATA` 载荷上限 | 未声明按 1024 兜底，最大 4096 |

### 2.7 速率

`BAUD` 载荷是目标速率的 u32 小端，应答必须原样回显同一 4 字节：

- 可切到 `1000000` / `2000000` / `6000000`。
- 发 `BAUD` 之前先做**主机侧预检**：把主机串口切到目标速率再立刻切回 115200。预检失败（驱动/适配器不支持该速率）时**不发送 `BAUD`**，链路仍停在 115200——否则设备已经切速、主机还在 115200，只能复位重来。
- `115200` 只能作为握手/回退速率，**不能**用 `BAUD` 切回；设备复位/提交后本来就在 115200，主机侧用 `restore_default_baud` 本地切回。
- 切速后先丢旧速率残留字节，再用同会话 `STATUS` 确认；确认失败提示复位后从 115200 重新握手。
- 单帧 `DATA` 载荷：115200 档 1024 字节，高速档 4096 字节，并且不超过设备能力字声明的上限。

### 2.8 PARTINFO 与分区 ID

`PARTINFO` 应答 = `count`(u32) + `count` 个 12 字节条目（`offset` / `size` / `flags`，各 u32 小端），数组下标即分区 ID：

| ID | 分区 | 本工具能否经 UART 写 |
| --- | --- | --- |
| 0 | `app` | 写（需 `app_limit` 容量检查） |
| 1 | `script` | 写 |
| 2 | `kv` | 写 / 独立擦除 |
| 3 | `littlefs` | 写 / 独立擦除 |
| 4 | `bootloader` | **不写**（只走 FEL） |
| 5 | `upgrade` | **不写**（只读） |
| 6 | `res` | 写（必须先 `MAINTAIN`） |

`flags` 位：bit0 `WRITE`、bit1 `ERASE`、bit2 `APP_IMAGE`、bit3 `READ`、bit4 `MAINTENANCE`、bit5 `BOOT_IMAGE`。写前除能力位外，还要求分区自身具备对应 flag（`res` 要 bit4，其它要 bit0，独立擦除要 bit1），并且设备的 `offset`/`size` 必须与固件包完全一致，否则报「分区几何不一致」并停止。

## 3. 分区写入（UART）

### 3.1 BEGIN 的三种长度

| 目标 | 长度 | 字段顺序 |
| --- | --- | --- |
| `app`，明文 | 8 字节 | `image_size`(u32) / `image_crc32`(u32) |
| `app`，deflate | 16 字节 | 上两项 + `packed_size`(u32) + `codec`(u32=1) |
| 其它分区（`script`/`kv`/`littlefs`/`res`），任意编码 | 20 字节 | 前四项 + `partition_id`(u32) |

- `image_size` 是解压后的镜像字节数，`image_crc32` 是原始镜像的 CRC32。
- `app` 还要求 `image_size` 不超过握手返回的 `app_limit`（含 4 KiB 应用头的上限）。
- `BEGIN` 应答 4 字节，表示已接收字节数，必须为 0。
- 写 `res` 前先发一次 `MAINTAIN`：载荷 = 分区 ID u32，应答必须原样回显；授权只保留在当前会话、当前目标、一次 `COMMIT` 内。

### 3.2 传输与压缩

- `DATA` 载荷 = 偏移 u32 小端 + 数据块；应答 4 字节回显累计接收字节数，必须等于本机已发送的偏移终点。
- 编码选择：设备声明 `DEFLATE` 时用标准 zlib（RFC 1950）级别 9 压缩，**只有压缩后更小才用**，否则退回明文；实际使用的编码写进报告（`raw` / `deflate`）。
- 压缩只影响串口上传，NOR 里落地的始终是原始镜像。
- `DATA` 超时 = 500 毫秒 + (10 × 块长 / 当前速率) 秒，允许重发。

### 3.3 提交与读回

`COMMIT` 应答只在设备完成「整区擦除 → 逐页编程 → 整区读回核对」后返回 `OK`；中途通过 `BUSY` 帧报告进度。

- `COMMIT` 不重发：擦写已经开始，重发只会打扰设备。
- 只有 `COMMIT` 返回 `OK`，主机才把该分区记为 `readback_verified = true`；任何其它状态或超时都按失败处理，后续分区不再写入。
- **`COMMIT OK` 之后设备停在 `COMMITTED`**（见 2.5）：同一会话里连 `PARTINFO` 都不可用，换会话号也不会被设备接受，而且约 2 秒后会自动启动。本工具因此把「写下一个分区」实现成完整重来：丢弃旧会话 → 重新打开串口 → EN 复位或提示人工复位 → `HELLO` → 复核能力位 → 重新切速（没有真正复位就写不了，只换会话号无效）。`app → script → res` 的顺序不变，但每次写入都在**新会话**里进行，报告里的 `hello` 是最后一次（即真正用于写入的）握手。
- 镜像本身的字节数与 SHA-256 在主机侧已核对（包内镜像），自定义镜像则受分区容量与设备 `PARTINFO` 几何约束。

### 3.4 独立擦除

`ERASE` 载荷 = 分区 ID u32，只允许 `kv` / `littlefs`，且分区必须置位 `ERASE` flag。应答 4 字节是设备报告的擦除字节数，必须等于分区容量；成功时报告 `readback_verified = true`（设备确认首扇区读回全 `0xFF`）。

### 3.5 状态与复位

- `STATUS` 应答固定 20 字节：`phase` / `received` / `last_status` / `installed_size` / `installed_payload_crc32`（各 u32）。`phase`：0 空闲、1 接收中、2 擦写中、3 已提交、4 失败。
- `RESET` 需要能力位 bit6；应答只证明设备接受复位，之后主机侧切回 115200。**复位应答不是启动证据**。
- `COMMITTED` 状态下 `RESET` 是唯一被接受的命令。`RESET` 失败（无应答/超时）**不再直接判失败**：设备本来就会在约 2 秒后自动启动，工具继续等待 `F101_BOOT` 与 `F101_UART_READY`，但报告里的复位来源写成 `automatic`（"COMMIT 后自动启动（RESET 未成功）"），绝不冒充 `device`。

## 4. FEL 路径（只写 Bootloader）

USB FEL 是 F101 的 BROM 下载通道，与 Allwinner FEL 同源，帧格式按 xfel v1.4.0 `fel.c`：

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
6. 断电/取消可能留下不完整的 Bootloader：只能重新进入 FEL 再刷一次，这也是 UART 路径绝不写 `bootloader` 的原因。

许可证：`fel.rs` / `spinor.rs` / `payload.rs` 是 xfel 的衍生作品，按 MIT 使用与分发，全文见 `crates/luatos-flash/src/f101/XFEL-LICENSE`。

## 5. 分区职责：FEL 只刷 Bootloader

| 分区 | 通道 | 命令入口 |
| --- | --- | --- |
| `bootloader` | **只走 USB FEL** | `flash bootloader`；`flash run` 在握手失败/缺能力时自动补 |
| `app` / `script` | UART | `flash run`（app→script→res）、`flash script` |
| `res` | UART（单次维护写） | `flash run` 的 res 阶段 |
| `kv` / `littlefs` | UART | `flash-fs`（littlefs 写入）、`clear-kv` / `clear-fs`（擦除） |
| `upgrade` | 不写 | 只读 |

设计约束：

- USB FEL 只提供「刷 Bootloader」一条上层入口，不允许任意地址写 NOR。
- UART 层明确拒绝写 `bootloader` / `upgrade`；`res` 必须先申请维护授权。
- 有控制器时，FEL 完成后立即释放 CH4（FEL 触点会短路 NOR 片选），否则后续 UART/NOR 访问会失败。

## 6. 升级决策：按能力位，不猜版本

顺序固定，不因「觉得版本旧」而升级 Bootloader：

1. 打开目标串口失败、`--rts-reset`、端口/通道/速率/选择器非法、`.soc` 或镜像校验失败 → 直接报错，**不碰 FEL**。
2. 打开目标 UART，让设备回到 Bootloader（有控制器：CH3 EN 脉冲；无控制器：提示人工复位），在 120 秒窗口内反复 `HELLO`。
3. 握手成功且能力位满足本次操作 → **完全不访问 FEL**，直接切速写入。
4. 只有这两种情况才通过 FEL 更新 `bootloader`（此时 app/script/res 零写入）：
   - 握手超时/无应答（设备没有可用 Bootloader）；
   - 握手成功但缺少本次操作必需的能力位。
5. FEL 更新完再复位回 UART、重新握手、**再次确认能力位**，然后才开始分区写入。
6. 每写一个分区（`COMMIT OK` → `COMMITTED`）都要复位、重新打开串口并重新握手，才能写下一个分区；启动验证留在最后一个分区那次会话上。
7. 协议版本为 0 或高于 2 属于兼容性/配置错误，直接返回，不降级去动 FEL。

各操作要求的能力位：

| 操作 | 必需能力 | 说明 |
| --- | --- | --- |
| `flash run` | `PARTITION` + `MAINTENANCE` | app/script/res 与启动验证 |
| `flash script` | `PARTITION` | 只写 script |
| `flash-fs` / `clear-fs` / `clear-kv` | `PARTITION` | littlefs 写；kv/littlefs 擦除 |
| `flash bootloader` | 无（不握手） | 只走 USB FEL |

`DEFLATE`、`NORREAD`、`DEVICE_CONTROL` 都是可选增强：缺少 deflate 只走明文、缺少 `RESET` 就改用控制器 EN 或人工复位，不因此把加载器判成「版本过低」。

`F101CTL HASHFW` 在 SDK 侧已停用，**本工具不发送、也不把它作为任何判定条件**；启动证据只认下一节的 UART 标记。

## 7. 完整时序

### 7.1 人工（没有外接控制器）

`luatos-cli flash run --soc <101.soc> --port COM36`：

1. 校验参数 → 加载并校验 `.soc` → 在内存里读完 bootloader/app/script/res 并核对字节数与 SHA-256（bootloader 还要过 eGON 结构校验）。
2. 打开 COM36（115200 8N1、DTR/RTS 低），提示「无控制器：请保持 FEL 松开，手动 EN 复位或断电重新上电」。**先打开串口再 EN 复位**，复位后的 HELLO 不会漏。
3. 人工复位后工具持续握手（120 秒窗口，每轮 `HELLO` 内部 15 秒重发）。这个窗口默认给足 2 分钟，就是为了人慢一点也不会被误判成「没有 Bootloader」而去擦写 FEL。
4. 能力足够：切速（可选，先做主机侧预检）→ 每次写入前 `PARTINFO` 核对分区几何 → `BEGIN`/`DATA`/`COMMIT` 写 `app`（写 `res` 前先发 `MAINTAIN`）。
5. `app` 的 `COMMIT OK` 之后设备进入 `COMMITTED`：丢弃会话 → 重新打开串口 → 提示再次人工复位 → `HELLO` → 复核能力 → 重新切速 → 写 `script`；再重复一次写 `res`。顺序始终是 app → script → res，只是每个分区都在新会话里写。
6. 能力不足或握手超时：提示「按住 FEL 触点，再手动 EN 复位/重新上电」；检测到 `1F3A:EFE8` 后提示松开 FEL，静置约 800 毫秒后复查设备仍在，再走 FEL 只刷 `bootloader` 并整段读回。
7. FEL 完成后提示「再次手动 EN 复位/断电重新上电，回到 Bootloader UART」，**先重新打开串口再复位**，重新握手、确认能力、再写 app/script/res（每次 COMMIT 后同样重连）。
8. `res` 写完后不再重连：在最后一次会话上优先用设备 `RESET`（有 bit6），否则提示手动复位；在同一条 UART 上等待 `F101_BOOT source=<source_id>` 与 `F101_UART_READY`，超时 35 秒。`RESET` 失败时继续等自动启动，来源记为 `automatic`。

### 7.2 自动（外接光耦控制器）

在 7.1 的基础上把人工步骤换成控制器动作，其余完全相同：

- 进入 UART：先打开串口，再释放 FEL 通道、给 EN 通道 500 毫秒脉冲；随后照常握手。每个分区 `COMMIT` 后的重连也走这一套（先 open、再 EN）。
- 进入 FEL：释放 CH4 → CH3 ON 保持 300 毫秒 → CH4 ON → CH3 OFF → 每 250 毫秒轮询 `1F3A:EFE8`，直到 `fel_timeout`（120 秒）。探测错误分两类：**多设备歧义、`--fel-device` 选择器未命中、chip id 不是 `0x00193700` 立即报错**（轮询不会改变结果，绝不退化成「等满 120 秒也没出现」）；**枚举 USB、打开设备（权限/被占用）、版本握手与传输失败是可重试的**，在窗口内继续轮询，超时时把最后一次错误一起报出来（udev/Windows 的枚举与驱动就绪竞态只是慢一点，不是配置错误）。
- 枚举成功后释放 CH4、静置 100 毫秒再复查设备仍在（只靠 FEL 触点供电会掉设备）。
- 刷完 Bootloader 后立刻释放全部通道，再回 UART 模式。
- 没有 `RESET` 能力时用 CH3 EN 脉冲复位；两者都没有才退回人工提示。

控制器串口是 9600 8N1 的 4 字节帧（详见下一节），与目标 115200 烧录口**必须是两个不同端口**。

### 7.3 只刷 Bootloader

`luatos-cli flash bootloader --soc <101.soc> [--control-port COM15]`：

1. 参数校验（允许省略 `--port`，即使给出也不会被打开）。
2. 加载包、要求存在 bootloader 镜像。
3. 有控制器则自动进入 FEL；没有则提示人工按住 FEL + 复位，并轮询设备。
4. FEL 只写 bootloader：擦除 → 写入 → 回读 SHA-256。
5. 释放通道，输出报告；**不做启动标记验证**（没有打开 UART）。

### 7.4 只写分区

- `flash script`：握手（必要时先 FEL 修 Bootloader）→ 写 script → 结束，不等待启动标记。
- `flash-fs`：本地按 4096 字节块、以包内 `littlefs` 分区容量构建 LittleFS 镜像 → 写 littlefs。
- `clear-fs` / `clear-kv`：发 `ERASE`，要求设备报告的擦除字节数等于分区容量。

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
| UART 分区写 | `COMMIT` 返回 `OK` | 设备完成整区擦除、编程与整区读回核对 |
| UART 独立擦除 | 应答擦除字节数 = 分区容量 | 设备擦到分区末尾，首扇区读回全 `0xFF` |
| 启动 | `F101_BOOT source=<source_id>` + `F101_UART_READY` | 本次写入的构建确实启动到应用就绪 |

### 9.4 启动证据

- 只认 `F101_BOOT source=<source_id>` 与 `F101_UART_READY` 两个标记；`source=` 与包内 `source_id` 不一致立即报错。
- 等待前先清空控制台缓存，避免把上一轮启动的标记当成本次证据。
- 报告记录复位来源：`device`（设备 RESET）、`controller`（CH3 EN 脉冲）、`manual`（人工复位）、`automatic`（`RESET` 失败/不可用，标记来自 `COMMIT` 后的自动启动）。
- `RESET` 失败不直接判失败：设备在 `COMMIT` 后约 2 秒自动启动，工具继续等标记，但报告写 `automatic` 并明确提示「RESET 未成功」，不会虚称复位成功。
- 不能当作启动证据的东西：控制器 ACK、FEL 枚举成功、`RESET` 应答、`COMMIT OK`、`F101CTL HASHFW`（已停用）。

## 10. 默认超时与节奏

| 参数 | 默认值 |
| --- | --- |
| 普通命令应答 | 500 毫秒 |
| `HELLO` 重发窗口 / 间隔 | 15 秒 / 50 毫秒 |
| `COMMIT`、`ERASE` 单次等待 | 25 秒（`BUSY` 后重新计时） |
| 握手总窗口 | 120 秒（轮次间隔 50 毫秒；无控制器时纯靠人工复位，窗口给足） |
| FEL 等待窗口 | 120 秒（轮询 250 毫秒；人工进入同样 250 毫秒） |
| 启动标记窗口 | 35 秒 |
| 控制器 EN 脉冲 / FEL 保持 / 释放静置 | 500 毫秒 / 300 毫秒 / 100 毫秒 |

## 11. 限制

- **不支持 F101S4**：型号识别只有 `f101` / `f101s3`；S4 的 32 MiB PSRAM 初始化在 SDK 的 `fel_psram.py` 里，本工具没有对应路径，也不做地址适配。
- **不支持任意地址写/读**：`flash raw`、`flash dump` 对 F101 明确拒绝；FEL 也不提供任意地址写 NOR 的入口。
- **不支持 `flash flash-res`**：`res` 只随 `flash run` 走单次维护写（内容由固件包决定）。
- **不支持 `flash test`**：闭环测试路径未接入，刷完请用 `log view` 单独抓日志。
- **不支持 FOTA**：`fota build` 对 F101 直接报错。
- **不使用 `HASHFW`**：`F101CTL` 已停用，它既不是启动证据也不是失败原因。
- **禁止 PD5**：PD5/DOWN 既不是 EN 也不是 FEL，任何流程都不得操作。
- 单应用槽，没有断电自动回滚；写应用过程掉电需重新执行 UART 更新，Bootloader 损坏只能再用 USB FEL 首装。

## 附：实现索引

| 主题 | 位置 |
| --- | --- |
| 包格式与硬件前校验 | `crates/luatos-soc/src/f101.rs` |
| Bootloader 计划、FEL 烧录入口 | `crates/luatos-flash/src/f101/mod.rs` |
| 顶层编排、报告、能力门槛 | `crates/luatos-flash/src/f101/workflow.rs` |
| COBS/CRC32 帧、命令、分区写 | `crates/luatos-flash/src/f101/uart.rs` |
| AWUC/AWUS 与 FEL 命令 | `crates/luatos-flash/src/f101/fel.rs` |
| SPI helper 与 NOR 擦写 | `crates/luatos-flash/src/f101/spinor.rs`、`payload.rs` |
| 光耦控制器 | `crates/luatos-flash/src/f101/controller.rs` |
| CLI 参数与入口 | `crates/luatos-cli/src/{main.rs,cmd_flash.rs,reset_args.rs}` |
