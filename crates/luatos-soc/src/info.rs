// info.json schema for SOC files.

use crate::f101::F101Info;
use crate::ChipFamily;
use serde::{Deserialize, Serialize};

/// Top-level SOC metadata from info.json.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocInfo {
    pub version: Option<u32>,
    pub chip: SocChip,
    pub rom: SocRom,
    pub script: SocScript,
    pub download: SocDownload,
    pub user: Option<SocUser>,
    /// Top-level fs info (EC718: total_len, format_len).
    pub fs: Option<serde_json::Value>,
    /// FOTA info (EC718: full_addr, fota_len, etc.).
    pub fota: Option<serde_json::Value>,
    /// F101 分区化 SOC 的扩展元数据；legacy SOC 为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub f101: Option<F101Info>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocChip {
    #[serde(rename = "type")]
    pub chip_type: String,
    pub ram: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocRom {
    #[serde(alias = "app_file")]
    pub file: String,
    pub fs: Option<SocFs>,
    #[serde(rename = "version-bsp")]
    pub version_bsp: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocFs {
    pub script: Option<SocScriptFs>,
    /// D126 / A/B scripts B slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_r: Option<SocScriptFs>,
    pub filesystem: Option<SocPartition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub res: Option<SocResourcePartition>,
    pub kv: Option<SocPartition>,
    pub ap: Option<SocPartition>,
    pub fota: Option<SocPartition>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocScriptFs {
    pub offset: Option<String>,
    #[serde(default, deserialize_with = "deserialize_size_flex")]
    pub size: Option<u64>,
    #[serde(rename = "type")]
    pub fs_type: Option<String>,
    pub bkcrc: Option<bool>,
    pub location: Option<String>,
}

/// 资源分区描述(romfs 只读资源, 挂载 `/res/`)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocResourcePartition {
    pub offset: Option<String>,
    #[serde(default, deserialize_with = "deserialize_size_flex")]
    pub size: Option<u64>,
    #[serde(rename = "type")]
    pub fs_type: Option<String>,
    pub bkcrc: Option<bool>,
}

/// 校验后的资源分区: 地址、大小与是否 BK CRC 帧化
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourcePartition {
    pub addr: u32,
    /// 分区字节数
    pub size: usize,
    /// 镜像是否按 BK CRC(每 32 字节数据 + 2 字节 CRC)帧化
    pub framed: bool,
}

impl ResourcePartition {
    /// 净载荷上限: 帧化后每 34 字节只承载 32 字节数据
    pub fn payload_limit(&self) -> usize {
        if self.framed {
            self.size / 34 * 32
        } else {
            self.size
        }
    }
}

/// Generic flash partition descriptor (filesystem, kv, fota, etc.)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocPartition {
    pub offset: Option<String>,
    /// Size in KB — may be a JSON number or a hex string (e.g. "160000").
    #[serde(default, deserialize_with = "deserialize_size_flex")]
    pub size: Option<u64>,
    #[serde(rename = "type")]
    pub fs_type: Option<String>,
}

/// Deserialize `size` from either a JSON number or a hex/decimal string.
pub(crate) fn deserialize_size_flex<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de;

    struct SizeVisitor;
    impl<'de> de::Visitor<'de> for SizeVisitor {
        type Value = Option<u64>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a number or numeric string")
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v as u64))
        }

        fn visit_str<E: de::Error>(self, s: &str) -> Result<Self::Value, E> {
            let s = s.trim();
            // Try decimal first, then hex
            if let Ok(v) = s.parse::<u64>() {
                return Ok(Some(v));
            }
            let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
            u64::from_str_radix(hex, 16).map(Some).map_err(de::Error::custom)
        }
    }

    deserializer.deserialize_any(SizeVisitor)
}

/// 必填的灵活数值：JSON 数字或十进制/十六进制字符串。
pub(crate) fn deserialize_size_flex_required<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de;
    deserialize_size_flex(deserializer)?.ok_or_else(|| de::Error::custom("expected a number or numeric string"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocScript {
    pub file: String,
    pub lua: Option<String>,
    pub bitw: Option<u32>,
    #[serde(rename = "use-luac", default, deserialize_with = "deserialize_bool_flex")]
    pub use_luac: Option<bool>,
    #[serde(rename = "use-debug", default, deserialize_with = "deserialize_bool_flex")]
    pub use_debug: Option<bool>,
}

// ESP32 BSP manifests encode these flags as strings.
fn deserialize_bool_flex<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum BoolValue {
        Bool(bool),
        Text(String),
    }

    match Option::<BoolValue>::deserialize(deserializer)? {
        None => Ok(None),
        Some(BoolValue::Bool(value)) => Ok(Some(value)),
        Some(BoolValue::Text(value)) => value.parse().map(Some).map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocDownload {
    #[serde(alias = "bootloader_offset")]
    pub bl_addr: Option<String>,
    #[serde(alias = "script_offset")]
    pub script_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub res_addr: Option<String>,
    pub force_br: Option<String>,
    pub cp_addr: Option<String>,
    pub ap_addr: Option<String>,
    // D126 / A/B application and scripts slots.
    pub app1_addr: Option<String>,
    pub script1_addr: Option<String>,
    // XT804 (Air6208) specific fields
    pub core_addr: Option<String>,
    #[serde(alias = "app_offset")]
    pub app_addr: Option<String>,
    pub ota_addr: Option<String>,
    pub run_addr: Option<String>,
    pub user_addr: Option<String>,
    // CCM4211 (Air1601) specific fields
    pub fs_addr: Option<String>,
    pub fskv_addr: Option<String>,
    pub nvm_addr: Option<String>,
    // EC718 specific fields
    #[serde(alias = "partition_table_offset")]
    pub partition_addr: Option<String>,
    pub extra_param: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocUser {
    pub log_br: Option<String>,
    pub project: Option<String>,
    pub version: Option<String>,
}

impl SocInfo {
    /// Get the log baud rate, defaulting to 921600.
    pub fn log_baud_rate(&self) -> u32 {
        self.user.as_ref().and_then(|u| u.log_br.as_deref()).and_then(|s| s.parse().ok()).unwrap_or(921_600)
    }

    /// Get the flash baud rate from download.force_br.
    /// Air6208 uses "2M" shorthand; Air8101 uses "2000000".
    pub fn flash_baud_rate(&self) -> u32 {
        let default = if self.family() == ChipFamily::Esp32c3 { 460_800 } else { 2_000_000 };
        self.download.force_br.as_deref().and_then(parse_baud_rate).unwrap_or(default)
    }

    /// Whether script partition uses BK CRC16 framing.
    pub fn use_bkcrc(&self) -> bool {
        self.rom.fs.as_ref().and_then(|fs| fs.script.as_ref()).and_then(|s| s.bkcrc).unwrap_or(false)
    }

    /// Get the script download address (ISP protocol address).
    pub fn script_addr(&self) -> u32 {
        parse_addr(self.download.script_addr.as_deref().unwrap_or("0x200000")).unwrap_or(0x200000) as u32
    }

    /// Get the script partition size in bytes, or zero if it requires the ESP-IDF partition table.
    pub fn script_size(&self) -> usize {
        if self.family() == ChipFamily::Esp32c3 {
            return 0;
        }
        self.rom.fs.as_ref().and_then(|fs| fs.script.as_ref()).and_then(|s| s.size).unwrap_or(512) as usize * 1024
    }

    /// Get the filesystem partition address and size (bytes).
    pub fn filesystem_partition(&self) -> Option<(u32, usize)> {
        let fs = self.rom.fs.as_ref()?.filesystem.as_ref()?;
        let offset = parse_addr(fs.offset.as_deref()?)? as u32;
        let size = usize::try_from(fs.size?).ok()?;
        let size = if self.family() == ChipFamily::Esp32c3 { size } else { size.checked_mul(1024)? };
        Some((offset, size))
    }

    /// Validate the resource partition before any hardware access.
    ///
    /// 资源分区为 romfs, 是否按 BK CRC(每 32 字节数据 + 2 字节 CRC)帧化由 `bkcrc` 决定,
    /// 需与设备端读取方式一致: 帧化镜像经 CPU 窗口虚拟地址指针直读(零拷贝)。
    pub fn resource_partition(&self) -> anyhow::Result<ResourcePartition> {
        use anyhow::{ensure, Context};
        let res = self
            .rom
            .fs
            .as_ref()
            .and_then(|fs| fs.res.as_ref())
            .context("Resource partition rom.fs.res missing in info.json")?;
        ensure!(
            res.fs_type.as_deref() == Some("romfs"),
            "Resource partition type must be romfs (got {:?}); reflash a romfs firmware or update the SOC",
            res.fs_type.as_deref().unwrap_or("<missing>")
        );
        let framed = res.bkcrc.context("Resource partition bkcrc missing")?;
        let addr = res.offset.as_deref().and_then(parse_addr).context("Invalid resource offset")?;
        let size = res.size.context("Resource partition size missing")?.checked_mul(1024).context("Resource size overflow")?;
        ensure!(size > 0, "Resource partition size must be nonzero");
        ensure!(addr % 4096 == 0 && size % 4096 == 0, "Resource address and size must be 4KiB aligned");
        let addr32 = u32::try_from(addr).context("Resource address overflow")?;
        let size_usize = usize::try_from(size).context("Resource size overflow")?;
        ensure!(addr.checked_add(size).is_some_and(|end| end <= u32::MAX as u64 + 1), "Resource end address overflow");
        if let Some(ref download_addr) = self.download.res_addr {
            ensure!(parse_addr(download_addr) == Some(addr), "download.res_addr conflicts with rom.fs.res.offset");
        }
        Ok(ResourcePartition {
            addr: addr32,
            size: size_usize,
            framed,
        })
    }

    /// Get the FSKV (key-value) partition address and size (bytes).
    pub fn kv_partition(&self) -> Option<(u32, usize)> {
        let fs = self.rom.fs.as_ref()?.kv.as_ref()?;
        let offset = parse_addr(fs.offset.as_deref()?)? as u32;
        let size = fs.size? as usize * 1024;
        Some((offset, size))
    }

    /// Get the Lua bit width from the SOC, with chip-based defaults.
    /// BK72xx/Air8101 default to 32, XT804/Air6208/CCM4211/F101S3 default to 64.
    pub fn script_bitw(&self) -> u32 {
        if let Some(bitw) = self.script.bitw {
            return bitw;
        }
        // 芯片族归一化的单一来源是 ChipFamily；64 位 luac 由 XT804、CCM4211 与 F101S3 使用。
        match self.family() {
            ChipFamily::Xt804 | ChipFamily::Ccm4211 | ChipFamily::F101 => 64,
            _ => 32,
        }
    }

    /// Get the bootloader address (CCM4211/Air1601).
    pub fn bl_addr(&self) -> Option<u32> {
        parse_addr(self.download.bl_addr.as_deref()?).map(|v| v as u32)
    }

    /// Get the application/core address.
    pub fn app_addr(&self) -> Option<u32> {
        parse_addr(self.download.app_addr.as_deref()?).map(|v| v as u32)
    }

    /// Get the second application slot address (D126 A/B).
    pub fn app1_addr(&self) -> Option<u32> {
        parse_addr(self.download.app1_addr.as_deref()?).map(|v| v as u32)
    }

    /// Get the second scripts slot address (D126 A/B).
    pub fn script1_addr(&self) -> Option<u32> {
        parse_addr(self.download.script1_addr.as_deref()?).map(|v| v as u32)
    }

    /// Get the scripts B partition address and size (bytes).
    pub fn script_r_partition(&self) -> Option<(u32, usize)> {
        let fs = self.rom.fs.as_ref()?.script_r.as_ref()?;
        let offset = parse_addr(fs.offset.as_deref()?)? as u32;
        let size = fs.size? as usize * 1024;
        Some((offset, size))
    }

    /// Get the filesystem partition address (CCM4211/Air1601).
    pub fn fs_addr(&self) -> Option<u32> {
        parse_addr(self.download.fs_addr.as_deref()?).map(|v| v as u32)
    }

    /// Get the NVM/FSKV partition address (CCM4211/Air1601).
    pub fn nvm_addr(&self) -> Option<u32> {
        parse_addr(self.download.nvm_addr.as_deref()?).map(|v| v as u32)
    }

    /// Whether Lua compilation is enabled (defaults to true).
    pub fn script_use_luac(&self) -> bool {
        self.script.use_luac.unwrap_or(true)
    }

    /// Whether to strip debug info (inverse of use-debug, defaults to false).
    pub fn script_strip_debug(&self) -> bool {
        self.script.use_debug.map(|d| !d).unwrap_or(false)
    }

    /// luac 调试信息保留级别：use-debug true→99（全部），false→0（无）。
    /// 缺省维持现状语义 0（SOC 包默认 strip 不变）。
    pub fn script_debug_mode(&self) -> u8 {
        if self.script.use_debug.unwrap_or(false) {
            99
        } else {
            0
        }
    }

    /// 归一化的芯片族（基于 chip.chip_type）。
    pub fn family(&self) -> ChipFamily {
        ChipFamily::from_chip_type(&self.chip.chip_type)
    }

    /// F101 扩展元数据（legacy SOC 为 None）。
    pub fn f101_meta(&self) -> Option<&F101Info> {
        self.f101.as_ref()
    }

    /// 由 F101 分区化元数据构造兼容视图。
    ///
    /// F101 包没有 legacy 的 rom/script/download 字段，这里用 partitions/images 推导只读视图，
    /// 让 `family()`、日志参数和元数据展示继续可用；烧录必须使用 [`crate::F101Package`]。
    pub fn from_f101(f101: F101Info) -> anyhow::Result<Self> {
        f101.validate_header()?;
        let addr = |name: &str| f101.partition(name).map(|p| format!("0x{:X}", p.offset));
        let image_file = |partition: &str| f101.image_file(partition).unwrap_or_default().to_string();
        let rom_file = match f101.image_file("app") {
            Some(file) => file.to_string(),
            None => f101.images.first().map(|image| image.file.clone()).unwrap_or_default(),
        };
        let script_file = image_file("script");
        let download = SocDownload {
            bl_addr: addr("bootloader"),
            script_addr: addr("script"),
            res_addr: addr("res"),
            force_br: None,
            cp_addr: None,
            ap_addr: None,
            app1_addr: None,
            script1_addr: None,
            core_addr: None,
            app_addr: addr("app"),
            ota_addr: addr("upgrade"),
            run_addr: None,
            user_addr: None,
            fs_addr: addr("littlefs"),
            fskv_addr: addr("kv"),
            nvm_addr: None,
            partition_addr: None,
            extra_param: None,
        };
        Ok(Self {
            version: None,
            chip: SocChip {
                chip_type: f101.chip.chip_type.clone(),
                ram: None,
            },
            rom: SocRom {
                file: rom_file,
                fs: None,
                version_bsp: None,
            },
            script: SocScript {
                file: script_file,
                lua: None,
                bitw: None,
                use_luac: None,
                use_debug: None,
            },
            download,
            user: None,
            fs: None,
            fota: None,
            f101: Some(f101),
        })
    }
}

/// 解析 info.json 内容：F101 分区化包按 F101 方案校验并转换为兼容视图，其余保持 legacy 严格校验。
///
/// legacy SOC 仍必须提供 rom/script/download，缺一即报错，不会因 F101 支持而放宽。
pub fn parse_soc_info(bytes: &[u8]) -> anyhow::Result<SocInfo> {
    use anyhow::Context;
    let value: serde_json::Value = serde_json::from_slice(bytes).context("Parse info.json")?;
    if crate::f101::is_f101_info(&value) {
        let f101: F101Info = serde_json::from_value(value).context("Parse F101 info.json")?;
        return SocInfo::from_f101(f101);
    }
    serde_json::from_value(value).context("Parse info.json")
}

/// Parse a flash address from info.json ("0x…" hex or bare hex digits).
pub fn parse_addr(s: &str) -> Option<u64> {
    let s = s.trim();
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    u64::from_str_radix(hex, 16).ok()
}

/// Parse baud rate string, supporting shorthand like "2M", "1M", "115200".
pub fn parse_baud_rate(s: &str) -> Option<u32> {
    let s = s.trim();
    if let Some(m) = s.strip_suffix('M').or_else(|| s.strip_suffix('m')) {
        m.parse::<u32>().ok().map(|v| v * 1_000_000)
    } else if let Some(k) = s.strip_suffix('K').or_else(|| s.strip_suffix('k')) {
        k.parse::<u32>().ok().map(|v| v * 1_000)
    } else {
        s.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_esp32c3_bsp_manifest() {
        let info: SocInfo = serde_json::from_str(
            r#"{
                "chip": {"type": "esp32c3"},
                "rom": {
                    "app_file": "LuatOS.bin",
                    "fs": {
                        "script": {"name": "script.bin", "offset": "0x200000", "size": 243, "type": "luadb"},
                        "filesystem": {"offset": "0x300000", "size": 983040, "type": "spiffs"}
                    }
                },
                "script": {"file": "script.bin", "lua": "5.3", "bitw": 32, "use-luac": "true", "use-debug": "false"},
                "download": {"bootloader_offset": "0x0", "partition_table_offset": "0x8000", "app_offset": "0x10000", "script_offset": "0x200000"}
            }"#,
        )
        .unwrap();

        assert_eq!(info.family(), ChipFamily::Esp32c3);
        assert_eq!(info.rom.file, "LuatOS.bin");
        assert_eq!(info.bl_addr(), Some(0));
        assert_eq!(info.app_addr(), Some(0x10000));
        assert_eq!(info.script_addr(), 0x200000);
        assert_eq!(info.script_size(), 0);
        assert_eq!(info.filesystem_partition(), Some((0x300000, 0xf0000)));
        assert_eq!(info.flash_baud_rate(), 460_800);
        assert_eq!(info.log_baud_rate(), 921_600);
        assert_eq!(info.script_bitw(), 32);
        assert!(info.script_use_luac());
        assert!(info.script_strip_debug());
    }

    #[test]
    fn parse_hex_addr() {
        assert_eq!(parse_addr("0x200000"), Some(0x200000));
        assert_eq!(parse_addr("0X0"), Some(0));
        assert_eq!(parse_addr("200000"), Some(0x200000));
    }

    #[test]
    fn parse_info_json() {
        let json = r#"{
            "version": 2013,
            "chip": {"type": "bk72xx"},
            "rom": {"file": "luatos.bin"},
            "script": {"file": "script.bin", "bitw": 64},
            "download": {"bl_addr": "0x0", "script_addr": "0x200000", "force_br": "2000000"},
            "user": {"log_br": "921600"}
        }"#;
        let info: SocInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.chip.chip_type, "bk72xx");
        assert_eq!(info.flash_baud_rate(), 2_000_000);
        assert_eq!(info.log_baud_rate(), 921_600);
    }

    #[test]
    fn script_bitw_defaults_for_ccm4211_family() {
        let json = r#"{
            "version": 1,
            "chip": {"type": "air1602"},
            "rom": {"file": "AIR1602.fls"},
            "script": {"file": "script.img"},
            "download": {}
        }"#;
        let info: SocInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.script_bitw(), 64);
    }

    /// Air1603/Air1604 与 Air1601/1602 同族，未显式给 bitw 时同样是 64 位。
    #[test]
    fn script_bitw_defaults_for_air1603_air1604() {
        for chip in ["air1603", "air1604"] {
            let json = format!(
                r#"{{
                    "version": 1,
                    "chip": {{"type": "{chip}"}},
                    "rom": {{"file": "luatos.bin"}},
                    "script": {{"file": "script.bin"}},
                    "download": {{}}
                }}"#
            );
            let info: SocInfo = serde_json::from_str(&json).unwrap();
            assert_eq!(info.script_bitw(), 64, "chip {chip} 应当默认 64 位");
        }
    }

    /// 验证 Air6208 SOC info.json 中 fs/kv 分区的解析（size 单位为 KB）
    #[test]
    fn parse_filesystem_and_kv_partition() {
        let json = r#"{
            "version": 1,
            "chip": {"type": "air6208"},
            "rom": {
                "file": "AIR6208.fls",
                "fs": {
                    "filesystem": {"offset": "0x084B0000", "size": 3328, "type": "lfs"},
                    "kv": {"offset": "0x08420000", "size": 64, "type": "fskv"}
                }
            },
            "script": {"file": "script.img"},
            "download": {}
        }"#;
        let info: SocInfo = serde_json::from_str(json).unwrap();

        let (fs_addr, fs_size) = info.filesystem_partition().unwrap();
        assert_eq!(fs_addr, 0x084B0000);
        assert_eq!(fs_size, 3328 * 1024);

        let (kv_addr, kv_size) = info.kv_partition().unwrap();
        assert_eq!(kv_addr, 0x08420000);
        assert_eq!(kv_size, 64 * 1024);
    }

    /// 无 fs 字段时，filesystem_partition 和 kv_partition 应返回 None
    #[test]
    fn partition_absent_when_no_fs_field() {
        let json = r#"{
            "version": 1,
            "chip": {"type": "air6208"},
            "rom": {"file": "AIR6208.fls"},
            "script": {"file": "script.img"},
            "download": {}
        }"#;
        let info: SocInfo = serde_json::from_str(json).unwrap();
        assert!(info.filesystem_partition().is_none());
        assert!(info.kv_partition().is_none());
    }

    /// D126 的 A/B 脚本槽、应用槽和运行期分区（与 SDK build.py 生成的 info.json 对齐）。
    #[test]
    fn parse_d126_ab_partitions() {
        let json = r#"{
            "version": 1,
            "chip": {"type": "d126", "ram": {"total": 16384, "sys": 2048, "lua": 2048}},
            "rom": {
                "file": "d126-demo124-nor_v1.0.0.img",
                "fs": {
                    "filesystem": {"offset": "c00000", "size": 1024, "type": "lfs"},
                    "script": {"offset": "d00000", "size": 1024, "type": "luadb"},
                    "script_r": {"offset": "e00000", "size": 1024, "type": "luadb"},
                    "kv": {"offset": "f00000", "size": 64, "type": "fskv"}
                },
                "version-core": "V1001",
                "version-bsp": "V1001",
                "mark": "default",
                "build": {"build_at": "2026-11-15 11:00:08"}
            },
            "script": {"file": "script.bin", "lua": "5.3", "bitw": 64, "use-luac": true, "use-debug": true},
            "fs": {"total_len": 1024, "format_len": "1000"},
            "download": {
                "bl_addr": "0",
                "app_addr": "100000",
                "app1_addr": "500000",
                "script_addr": "d00000",
                "script1_addr": "e00000",
                "fs_addr": "c00000",
                "fskv_addr": "f00000",
                "force_br": "115200"
            }
        }"#;
        let info: SocInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.family(), crate::ChipFamily::D126);
        assert_eq!(info.app_addr(), Some(0x100000));
        assert_eq!(info.app1_addr(), Some(0x500000));
        assert_eq!(info.script_addr(), 0xD00000);
        assert_eq!(info.script1_addr(), Some(0xE00000));
        assert_eq!(info.script_size(), 1024 * 1024);
        assert_eq!(info.script_r_partition(), Some((0xE00000, 1024 * 1024)));
        assert_eq!(info.filesystem_partition(), Some((0xC00000, 1024 * 1024)));
        assert_eq!(info.kv_partition(), Some((0xF00000, 64 * 1024)));
        assert_eq!(info.script_bitw(), 64);
        assert!(info.script_use_luac());
        assert!(!info.script_strip_debug());
    }
}

#[cfg(test)]
mod resource_tests {
    use super::*;
    use serde_json::json;
    fn metadata() -> serde_json::Value {
        json!({"chip":{"type":"bk72xx"},"rom":{"file":"rom.bin","fs":{"res":{"offset":"0xcc0000","size":3008,"type":"romfs","bkcrc":true}}},"script":{"file":"script.bin"},"download":{"res_addr":"0xcc0000"}})
    }
    fn validate(v: serde_json::Value) -> anyhow::Result<ResourcePartition> {
        serde_json::from_value::<SocInfo>(v)?.resource_partition()
    }
    #[test]
    fn valid_optional_address_and_legacy() {
        let mut v = metadata();
        assert_eq!(
            validate(v.clone()).unwrap(),
            ResourcePartition {
                addr: 0xcc0000,
                size: 3_080_192,
                framed: true
            }
        );
        assert_eq!(validate(v.clone()).unwrap().payload_limit(), 2_898_976);
        // 未帧化(裸 romfs)也是合法组合, 净载荷等于分区容量
        v["rom"]["fs"]["res"]["bkcrc"] = json!(false);
        assert_eq!(validate(v.clone()).unwrap().payload_limit(), 3_080_192);
        v["rom"]["fs"]["res"]["bkcrc"] = json!(true);
        v["download"].as_object_mut().unwrap().remove("res_addr");
        assert!(validate(v.clone()).is_ok());
        v["rom"]["fs"].as_object_mut().unwrap().remove("res");
        let info: SocInfo = serde_json::from_value(v).unwrap();
        assert!(info.resource_partition().is_err());
        assert!(serde_json::to_value(info).unwrap()["rom"]["fs"].get("res").is_none());
    }
    #[test]
    fn rejects_bad_resource_metadata() {
        for (field, value) in [
            ("offset", json!("bad address")),
            ("offset", json!("0xcb0001")),
            ("offset", json!("0x100000000")),
            ("offset", json!("0xfffff000")),
            ("size", json!(0)),
            ("size", json!(1)),
            ("size", json!(u64::MAX)),
            ("size", json!(-1)),
            ("type", json!("lfs")),
            ("type", json!("luadb")),
            ("bkcrc", json!(null)),
        ] {
            let mut v = metadata();
            v["rom"]["fs"]["res"][field] = value;
            assert!(validate(v).is_err(), "accepted {field}");
        }
        let mut v = metadata();
        v["download"]["res_addr"] = json!("0xbb0000");
        assert!(validate(v).is_err());
        for field in ["offset", "size", "type", "bkcrc"] {
            let mut v = metadata();
            v["rom"]["fs"]["res"].as_object_mut().unwrap().remove(field);
            assert!(validate(v).is_err());
        }
    }
}
