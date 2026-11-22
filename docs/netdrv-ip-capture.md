# 日志口 IP 抓包

luatos-cli 可以接收支持 `netdrv.CTRL_IP_CAPTURE` 的固件从日志口输出的 IPv4/IPv6 包，并自动写成 PCAPNG。当前解析路径覆盖 Air1601/Air1602/Air1603/Air1604 的 SOC A5 日志，以及 Air8101 的文本/A5 混合日志。

## 设备侧启用

网卡初始化后、需要观察的网络业务前，在 Lua 脚本中按网卡设置截取长度：

```lua
-- CH390 以太网；最长保留每包 1500 字节
netdrv.ctrl(socket.LWIP_ETH, netdrv.CTRL_IP_CAPTURE, 1500)

-- Wi-Fi STA；每包只保留前 128 字节，包含 IP 头
netdrv.ctrl(socket.LWIP_STA, netdrv.CTRL_IP_CAPTURE, 128)

-- 关闭对应网卡的抓包
netdrv.ctrl(socket.LWIP_ETH, netdrv.CTRL_IP_CAPTURE, 0)
```

截取长度范围是 0–1500，0 表示关闭。只有包含该功能的固件才提供 `netdrv.CTRL_IP_CAPTURE`。设备输出的是裸 IP 包，不包含 Ethernet/VLAN 头、802.11 管理帧或射频信息。

## 主机侧使用

Air1601/Air1602/Air1603/Air1604：

```bash
luatos-cli log view-binary --port COM10 --baud 6000000 --probe
```

Air8101：

```bash
luatos-cli log view --port COM11 --baud 2000000 --pcap-dir captures
```

录制普通日志并同时抓包：

```bash
luatos-cli log record --port COM11 --baud 2000000 --output logs --pcap-dir captures
```

只查看或录制普通日志，不生成 PCAPNG：

```bash
luatos-cli log view --port COM11 --no-pcap
luatos-cli log record --port COM11 --output logs --no-pcap
```

`--no-pcap` 与 `--pcap-dir` 不能同时使用。`log record --output` 只控制文本/JSONL 日志目录，不改变 PCAPNG 目录。

## 文件生命周期

- 默认输出目录是当前工作目录下的 `./pcap`，可用 `--pcap-dir` 修改。
- 打开串口时不会立即创建文件；收到首条合法 `cmd=21` IP 记录时才创建 `.pcapng`。没有 IP 流量或记录全部非法时不会留下空文件。
- 文件名包含主机时间、串口和轮转编号。文件采用独占创建，不覆盖已有抓包。
- 同次连接的所有网卡写入同一文件。单文件上限 200 MiB，下一条完整记录会越界时自动轮转，不拆分数据包块。
- 文件头和串口读取批次会刷盘；正常停止、Ctrl+C、断连和任务取消会关闭文件。重连后使用新文件，不续写旧文件。
- 写盘失败时只禁用本次会话的抓包写入，普通日志查看和录制继续运行。
- `trun` 和 `flash --tail-log-secs` 会识别并分流抓包帧，但不会自动建立 PCAPNG。

## PCAPNG 内容

- LinkType 为 `LINKTYPE_RAW=101`，SnapLen 为 1500。
- 每个设备网卡对应一个 Interface Description Block，名称为 `netdrv-<adapter>`；数据包通过 `interface_id` 关联网卡。
- Enhanced Packet Block 的 `epb_flags` 方向位区分 RX（inbound）和 TX（outbound）。
- 同时保留原包长和实际截取长。Wireshark 将短截取报文标为截断属于预期。
- 时间戳由设备毫秒 tick 映射到主机 Unix 时间；设备重启后重新映射，文件内时间保持不倒退。
- 停止时输出有效包数、各网卡 RX/TX、非法记录和按序号缺口计算的推定丢失数。

与 LuaTools 当前的普通 PCAP 相比，luatos-cli 选择 PCAPNG 是为了保留网卡和方向元数据；两种文件都使用 raw-IP LinkType。

需要保留完整 A5 原始流时，可在二进制日志命令中同时使用现有参数：

```bash
luatos-cli log view-binary --port COM10 --baud 6000000 --probe --save raw-logs --pcap-dir captures
```

原始流录制与 PCAPNG 相互独立。
