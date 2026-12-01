# ESP32-C3 / ESP32-S3 烧录

在 `luatos-soc-esp32` 仓库执行 `./build.ps1 -Action soc -Target esp32c3` 或 `./build.ps1 -Action soc -Target esp32s3`。固件包分别生成在 `build/esp32c3/` 和 `build/esp32s3/`。默认的 ESP32-S3 固件针对 N16R8 类模组（16 MiB Flash、8 MiB Octal PSRAM）。

使用实际下载串口，例如 Windows 的 `COM6`、Linux 上 USB 转串口的 `/dev/ttyUSB0` 或内置 USB Serial/JTAG 的 `/dev/ttyACM0`。可用 `luatos-cli serial list` 查看端口。

```bash
# ESP32-C3，烧录整包并使用包内脚本
luatos-cli flash run --soc LuatOS-SoC_V1001_ESP32C3.soc --port COM6

# 烧录整包，使用自己的脚本；UART 连接不稳定时可降至 115200
luatos-cli flash run --soc LuatOS-SoC_V1001_ESP32C3.soc --port COM6 --script ./lua --baud 115200

# 仅更新已安装同分区布局固件的脚本区
luatos-cli flash script --soc LuatOS-SoC_V1001_ESP32C3.soc --port COM6 --script ./lua
luatos-cli flash script --soc LuatOS-SoC_V1001_ESP32C3.soc --port COM6 --bin ./script.bin

# 烧录后检查同一端口上的应用启动日志
luatos-cli flash test --soc LuatOS-SoC_V1001_ESP32C3.soc --port COM6 --keyword LuatOS@ESP32C3

# ESP32-S3，烧录整包或仅更新脚本
luatos-cli flash run --soc LuatOS-SoC_V1001_ESP32S3.soc --port COM6
luatos-cli flash script --soc LuatOS-SoC_V1001_ESP32S3.soc --port COM6 --script ./lua
luatos-cli flash test --soc LuatOS-SoC_V1001_ESP32S3.soc --port COM6 --keyword LuatOS@ESP32S3
```

`flash script` 也能直接使用 `.soc` 内的脚本镜像。传入 `--script` 时，CLI 用目录内容生成 LuaDB，并根据包内的 `script.use-luac` 和 `script.bitw` 决定是否编译 Lua。当前 BSP 使用 Lua 5.3 的 32 位整数和浮点 ABI。传入 `--bin` 时应提供完整 LuaDB 镜像。

## 进入下载模式

支持接到芯片 UART0 的 USB 转串口和芯片内置 USB Serial/JTAG（`303a:1001`）。CLI 会尝试自动进入 ROM 下载模式。自动进入失败时，按住板上的 BOOT，按一下 EN／RESET，松开 BOOT，然后重新执行烧录命令。ESP32-C3 的 BOOT 对应 GPIO9，ESP32-S3 对应 GPIO0，S3 在进入下载模式时还要求 GPIO46 悬空或为低电平。 [ESP32-C3 下载模式](https://docs.espressif.com/projects/esptool/en/latest/esp32c3/advanced-topics/boot-mode-selection.html) [ESP32-S3 下载模式](https://docs.espressif.com/projects/esptool/en/latest/esp32s3/advanced-topics/boot-mode-selection.html)

UART 以 115200 同步，默认以 460800 传输数据。内置 USB Serial/JTAG 由 USB 传输，串口波特率设置无实际作用。

三线 UART 通过 TX、RX 和 GND 连接，烧录完成后按一下 EN／RESET 启动固件。

当前 BSP 的 UART0 应用日志和 REPL 使用 921600，早期 ROM 日志使用 115200。默认 UART0 引脚为 C3 的 GPIO21（TX）／GPIO20（RX），S3 的 GPIO43（TX）／GPIO44（RX）。`flash test` 和 `--tail-log-secs` 从下载用的同一端口接收固件日志。通过内置 USB Serial/JTAG 烧录时，日志能否从该口读到取决于固件的控制台配置。

## 镜像和分区

BSP 用 `tools/make_soc.py` 将 ESP-IDF 烧录产物打成 ZIP 格式的 `.soc`。`info.json` 的 `chip.type` 为 `esp32c3` 或 `esp32s3`，`rom.fs` 的镜像条目提供文件名、偏移与大小。带文件名的条目从包中读取，地址和覆盖范围在连接前按包内 ESP-IDF 分区表检查。下表列出两款芯片的默认布局。 [ESP32-C3 烧录说明](https://docs.espressif.com/projects/esptool/en/latest/esp32c3/esptool/flashing-firmware.html) [ESP32-S3 烧录说明](https://docs.espressif.com/projects/esptool/en/latest/esp32s3/esptool/flashing-firmware.html)

| 镜像 | ESP32-C3（4 MiB） | ESP32-S3（16 MiB） |
| --- | --- | --- |
| Bootloader | `0x000000` 至分区表 | `0x000000` 至分区表 |
| 分区表 | `0x008000`，4 KiB | `0x008000`，4 KiB |
| 应用程序 | `0x010000`，`0x1F0000` 字节 | `0x010000`，10 MiB |
| LuaDB 脚本 | `0x200000`，1 MiB | `0xA10000`，2 MiB |

`rom.fs.script.size` 是包内脚本文件的字节数。CLI 从分区表中 `script` 记录（类型与子类型均为 `0x5A`）读取实际容量。全量烧录写入包内镜像，只有偏移和容量的 SPIFFS、FDB 等条目无需写入。单刷脚本先比对板上分区表与固件包的分区表，再擦写新脚本覆盖的扇区。分区布局有变更时，先烧录整包。

## ROM 串口协议

CLI 通过 SLIP 帧与 ROM 下载器通信。擦除前检查芯片标识、修订版和安全配置，并读取 SPI Flash 的 JEDEC ID。识别出的 Flash 容量小于包的要求时停止烧录。每块数据为 1024 字节并附带 ROM 校验和，末块补齐 `0xFF`。每个镜像写入后，CLI 读取设备端 MD5 与本地比对，校验成功后复位。 [Espressif ROM 串口协议](https://docs.espressif.com/projects/esptool/en/latest/esp32c3/advanced-topics/serial-protocol.html)
