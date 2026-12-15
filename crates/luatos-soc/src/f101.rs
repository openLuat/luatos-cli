// F101（F101S3/F101S4）101 号固件包：标准 info.json + partitions.json 的强类型视图与硬件前校验。
//
// 固件包使用 SDK 的统一打包格式：`info.json` 是各型号共用的标准元数据（chip/rom/script/
// download/fs/fota/user），F101 的 NOR 布局单独放在 `partitions.json`（firmware_type/
// flash_size/erase_size/psram/partitions）。因此归档里没有镜像清单，也不声明镜像字节数与
// SHA-256：镜像文件由 `info.json` 的角色字段决定（bootloader.bin / rom.file；旧包另有
// script.file），字节数与 SHA-256 在加载时按归档内容现算。本模块不硬编码任何分区地址。
//
// 101 固件包不再打包 Lua 脚本：`info.json` 的 `script` 段只声明脚本镜像名与 VM 参数
// （`file`/`lua`/`bitw`/`use-luac`/`use-debug`），归档里没有 `script.bin`，脚本分区
// （`rom.fs.script` 与 `download.script_addr` 描述）由刷机工具用用户 Lua 文件合成 LuaDB 后写入。
// 旧包里带 `script.bin` 时仍然作为 `script` 镜像暴露出来。
//
// 启动身份（`F101_CSDK_BOOT ... source=<id>`）不写在元数据里：SDK 把整行作为字面量编进
// `app.img` 的只读段，因此从 app 镜像里提取，供刷机后的启动核对使用。

use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::info::{deserialize_size_flex, deserialize_size_flex_required, SocInfo};
use crate::{ChipFamily, SocArchive};

/// 分区表文件名（SDK 打包固定使用该名字）。
pub const F101_PARTITIONS_FILE: &str = "partitions.json";
/// Bootloader 镜像文件名（`info.json` 没有 Bootloader 角色字段，SDK 打包固定用该名字）。
pub const F101_BOOTLOADER_FILE: &str = "bootloader.bin";
/// F101 的 firmware_type（101 号固件包）。
pub const F101_FIRMWARE_TYPE: u64 = 101;
/// F101 完整 run 必需的包内镜像：S3/S4 共用同一份 Bootloader，固件包只装 Bootloader 与 App。
/// 脚本分区由刷机工具现场合成 LuaDB 写入（新 SDK 的 101 固件包不含 script.bin）。
pub const F101_RUN_IMAGES: [&str; 2] = ["bootloader", "app"];
/// partitions.json 未给出 erase_size 时的缺省擦除块大小（字节）。
pub const F101_DEFAULT_ERASE_SIZE: u64 = 4096;
/// 固件包没有声明 `info.json` 的 `user.log_br` 时，应用控制台的日志波特率。
///
/// 这是 **F101** 的口径；[`SocInfo::log_baud_rate`] 的 921600 缺省属于别的芯片族。
pub const F101_DEFAULT_LOG_BAUD: u32 = 115_200;
/// 固件包没有声明 `info.json` 的 `download.bootloader_br` 时，Bootloader 的握手/日志波特率。
///
/// 旧 Bootloader（2026-12-04 之前）固定 115200；新 SDK 在 `info.json` 里显式写 6000000。
/// 这个值描述的是「包内 Bootloader 装好之后」的握手速率，不是当前设备上已经安装的 Bootloader。
pub const F101_DEFAULT_LOADER_BAUD: u32 = 115_200;
/// 固件包没有声明 `info.json` 的 `download.force_br` 时，握手后的传输速率。
pub const F101_DEFAULT_TRANSFER_BAUD: u32 = 115_200;

/// 启动行标记：SDK 把 `F101_CSDK_BOOT board=… model=… source=<id>` 编进 app 镜像的只读段。
const BOOT_BANNERS: [&[u8]; 2] = [b"F101_CSDK_BOOT", b"F101_BOOT"];

/// `partitions.json`：F101 的 NOR 布局（偏移与长度都是字节）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct F101Layout {
    #[serde(deserialize_with = "deserialize_size_flex_required")]
    pub firmware_type: u64,
    #[serde(deserialize_with = "deserialize_size_flex_required")]
    pub flash_size: u64,
    #[serde(default, deserialize_with = "deserialize_size_flex", skip_serializing_if = "Option::is_none")]
    pub erase_size: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_size_flex", skip_serializing_if = "Option::is_none")]
    pub psram_base: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_size_flex", skip_serializing_if = "Option::is_none")]
    pub psram_size: Option<u64>,
    pub partitions: BTreeMap<String, F101PartitionSpec>,
}

impl F101Layout {
    /// 解析 `partitions.json`。
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice(bytes).context("Parse partitions.json")
    }

    /// 擦除块大小（字节），缺省按 4 KiB。
    pub fn erase_size(&self) -> u64 {
        self.erase_size.unwrap_or(F101_DEFAULT_ERASE_SIZE)
    }

    /// PSRAM 参数：`psram_base` 与 `psram_size` 都给全才算声明。
    pub fn psram(&self) -> Option<F101Psram> {
        Some(F101Psram {
            base: self.psram_base?,
            size: self.psram_size?,
        })
        .filter(|psram| psram.size > 0)
    }

    /// 头部校验：芯片族、firmware_type、flash 容量与擦除块；不访问归档内容。
    pub fn validate(&self, chip_type: &str) -> Result<()> {
        // 先判芯片族：非 F101 芯片的问题与 firmware_type 无关，报 chip.type 才不误导。
        ensure!(
            ChipFamily::from_chip_type(chip_type) == ChipFamily::F101,
            "F101 固件包的 chip.type 不受支持: {chip_type}（期望 f101/f101s3/f101s4）"
        );
        ensure!(
            self.firmware_type == F101_FIRMWARE_TYPE,
            "F101 固件包的 firmware_type 必须为 {F101_FIRMWARE_TYPE}，实际 {}",
            self.firmware_type
        );
        ensure!(self.flash_size > 0, "F101 固件包的 flash_size 必须大于 0");
        ensure!(self.flash_size <= u32::MAX as u64, "F101 固件包的 flash_size {} 超出 32 位地址空间", self.flash_size);
        let erase_size = self.erase_size();
        ensure!(erase_size > 0, "F101 固件包的 erase_size 必须大于 0");
        ensure!(erase_size <= u32::MAX as u64, "F101 固件包的 erase_size {erase_size} 超出 32 位地址空间");
        Ok(())
    }
}

/// `partitions.json` 中的原始分区描述（字节偏移与字节长度）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct F101PartitionSpec {
    #[serde(deserialize_with = "deserialize_size_flex_required")]
    pub offset: u64,
    #[serde(deserialize_with = "deserialize_size_flex_required")]
    pub size: u64,
}

/// PSRAM 参数（字节）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct F101Psram {
    pub base: u64,
    pub size: u64,
}

/// `info.json` 的 `script` 段：现场合成脚本镜像时使用的镜像名与 VM 参数。
///
/// 101 固件包不含 `script.bin`，这段声明的是「刷机工具按这些参数编译并写进脚本分区」，
/// 所以 `file` 不一定出现在归档里。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct F101ScriptVm {
    pub file: String,
    pub bitw: u32,
    pub use_luac: bool,
    pub use_debug: bool,
}

/// 校验后的分区：偏移与长度均为字节，且已确认落在 flash 容量内、互不重叠。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct F101Partition {
    pub name: String,
    pub offset: u32,
    pub size: u32,
}

impl F101Partition {
    /// 分区结束地址（不含），构造时已确认不溢出。
    pub fn end(&self) -> u32 {
        self.offset.saturating_add(self.size)
    }

    /// 长度为 `size`、起点为 `offset` 的区域是否完全落在本分区内。
    pub fn contains(&self, offset: u32, size: u32) -> bool {
        offset >= self.offset && size <= self.size && offset - self.offset <= self.size - size
    }
}

/// 归档内的分区镜像：文件、所在分区与加载时现算的字节数、SHA-256。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct F101Image {
    pub partition: String,
    pub file: String,
    pub offset: u32,
    pub size: u32,
    pub bytes: u32,
    pub sha256: String,
}

impl F101Image {
    /// 镜像在 flash 中的结束地址（不含）。
    pub fn end(&self) -> u32 {
        self.offset.saturating_add(self.size)
    }
}

/// 已通过硬件前校验的 F101 固件包视图（纯内存，不解包到临时目录）。
#[derive(Debug, Clone, Serialize)]
pub struct F101Package {
    /// `info.json` 的 `chip.type`（`f101s3` / `f101s4`）。
    chip: String,
    firmware_type: u64,
    flash_size: u32,
    erase_size: u32,
    /// `info.json` 的 `user.log_br`：应用控制台输出启动日志的波特率（缺省 115200）。
    log_baud: u32,
    /// `info.json` 的 `download.bootloader_br`：包内 Bootloader 的握手/日志波特率（缺省 115200）。
    bootloader_baud: u32,
    /// `info.json` 的 `download.force_br`：握手后的传输速率（缺省 115200）。
    transfer_baud: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    psram: Option<F101Psram>,
    /// `info.json` 的 `script` 段：现场合成 LuaDB 时的镜像名与 VM 参数。
    script: F101ScriptVm,
    /// app 镜像里的启动标记 source（缺省表示镜像没有 `F101_CSDK_BOOT` 启动行）。
    #[serde(skip_serializing_if = "Option::is_none")]
    source_id: Option<String>,
    partitions: Vec<F101Partition>,
    images: Vec<F101Image>,
}

impl F101Package {
    /// 从已打开的归档加载并校验 F101 固件包；非 F101 包会明确报错。
    pub fn load(archive: &mut SocArchive) -> Result<Self> {
        let info = archive.info().clone();
        ensure!(
            info.family() == ChipFamily::F101,
            "不是 F101 固件包：chip.type={}（期望 f101/f101s3/f101s4）",
            info.chip.chip_type
        );
        ensure!(
            archive.exists(F101_PARTITIONS_FILE),
            "F101 固件包缺少 {F101_PARTITIONS_FILE}：当前 SDK 把 NOR 布局放在该文件里，请用新版 SDK 重新打包 .soc"
        );
        let layout = F101Layout::parse(&archive.read(F101_PARTITIONS_FILE)?)?;
        layout.validate(&info.chip.chip_type)?;
        let flash_size = u32::try_from(layout.flash_size).context("F101 flash_size 超出 32 位地址空间")?;
        let erase_size = u32::try_from(layout.erase_size()).context("F101 erase_size 超出 32 位地址空间")?;
        let partitions = validate_partitions(&layout, flash_size)?;
        validate_script_partition(&info, &partitions)?;
        let (images, source_id) = load_images(&info, &partitions, archive)?;
        let log_baud = log_baud(&info);
        let bootloader_baud = declared_baud(&info, |download| download.bootloader_br.as_deref(), F101_DEFAULT_LOADER_BAUD);
        let transfer_baud = declared_baud(&info, |download| download.force_br.as_deref(), F101_DEFAULT_TRANSFER_BAUD);
        let script = F101ScriptVm {
            file: info.script.file.clone(),
            bitw: info.script_bitw(),
            use_luac: info.script_use_luac(),
            use_debug: info.script_debug_mode() == 99,
        };
        Ok(Self {
            chip: info.chip.chip_type,
            firmware_type: layout.firmware_type,
            flash_size,
            erase_size,
            log_baud,
            bootloader_baud,
            transfer_baud,
            psram: layout.psram(),
            script,
            source_id,
            partitions,
            images,
        })
    }

    /// 打开 .soc 并加载校验 F101 固件包（仍为纯内存读取）。
    pub fn load_from_soc(soc_path: &str) -> Result<Self> {
        let mut archive = SocArchive::open(soc_path)?;
        Self::load(&mut archive)
    }

    /// `info.json` 的 `chip.type`。
    pub fn chip_type(&self) -> &str {
        &self.chip
    }

    /// 是否为 F101S4 包（chip.type 为 f101s4，大小写不敏感）。
    pub fn is_s4(&self) -> bool {
        self.chip.eq_ignore_ascii_case("f101s4")
    }

    /// 固件号（F101 固定为 101）。
    pub fn firmware_type(&self) -> u64 {
        self.firmware_type
    }

    /// flash 容量（字节）。
    pub fn flash_size(&self) -> u32 {
        self.flash_size
    }

    /// 擦除块大小（字节）。
    pub fn erase_size(&self) -> u32 {
        self.erase_size
    }

    /// 应用控制台的日志波特率（`info.json` 的 `user.log_br`，缺省 [`F101_DEFAULT_LOG_BAUD`]）。
    ///
    /// loader 复位后回到 115200，但**应用**按这个速率打印启动行与就绪证据。
    pub fn log_baud(&self) -> u32 {
        self.log_baud
    }

    /// 包内 Bootloader 的握手/日志波特率（`info.json` 的 `download.bootloader_br`，缺省 115200）。
    ///
    /// 这是「按本包更新 Bootloader 之后」的速率；当前设备上可能是旧 Bootloader（115200），
    /// 握手速率必须由调用方按实际安装的 Bootloader 决定，不能直接拿这个值去握手。
    pub fn bootloader_baud(&self) -> u32 {
        self.bootloader_baud
    }

    /// 握手后的传输速率（`info.json` 的 `download.force_br`，缺省 115200）。
    pub fn transfer_baud(&self) -> u32 {
        self.transfer_baud
    }

    /// PSRAM 参数（未声明时为 `None`）。
    pub fn psram(&self) -> Option<F101Psram> {
        self.psram
    }

    /// `info.json` 的 `script` 段：现场合成脚本镜像时应使用的镜像名与 VM 参数。
    pub fn script_vm(&self) -> &F101ScriptVm {
        &self.script
    }

    /// app 镜像里的启动标记 source（`F101_CSDK_BOOT`/`F101_BOOT` 行）；没有启动行时为 `None`。
    pub fn source_id(&self) -> Option<&str> {
        self.source_id.as_deref()
    }

    /// 已校验分区，按偏移升序。
    pub fn partitions(&self) -> &[F101Partition] {
        &self.partitions
    }

    /// 已校验镜像，按偏移升序。
    pub fn images(&self) -> &[F101Image] {
        &self.images
    }

    /// 按名字取分区。
    pub fn partition(&self, name: &str) -> Option<&F101Partition> {
        self.partitions.iter().find(|partition| partition.name == name)
    }

    /// 按分区名取镜像（烧录侧的常用入口）。
    pub fn image(&self, partition: &str) -> Option<&F101Image> {
        self.images.iter().find(|image| image.partition == partition)
    }

    /// 按归档内文件名取镜像。
    pub fn image_by_file(&self, file: &str) -> Option<&F101Image> {
        self.images.iter().find(|image| image.file == file)
    }

    /// 要求指定分区存在镜像，否则报错。
    pub fn require_image(&self, partition: &str) -> Result<&F101Image> {
        self.image(partition).with_context(|| {
            if self.partition(partition).is_some() {
                format!("F101 固件包的分区 {partition} 没有镜像文件")
            } else {
                format!("F101 固件包缺少分区 {partition}")
            }
        })
    }

    /// 完整 run 所需的镜像：S3/S4 统一为 bootloader/app。
    ///
    /// 脚本分区不在其中：新 SDK 的 101 固件包不打包 `script.bin`，脚本镜像由刷机时把用户的
    /// Lua 文件合成 LuaDB 得到；旧包里带 `script.bin` 时仍会作为 `script` 镜像出现在
    /// [`Self::images`] 中。
    pub fn require_run_images(&self) -> Result<()> {
        for partition in F101_RUN_IMAGES {
            self.require_image(partition)?;
        }
        Ok(())
    }

    /// 读取指定分区的镜像内容，并再次按加载时缓存的字节数与 SHA-256 校验。
    pub fn image_bytes(&self, partition: &str, archive: &mut SocArchive) -> Result<Vec<u8>> {
        let image = self.require_image(partition)?;
        let data = archive.read(&image.file)?;
        verify_image(image, &data)?;
        Ok(data)
    }
}

/// 应用控制台的日志波特率：取 `info.json` 的 `user.log_br`，缺失或非法时用 [`F101_DEFAULT_LOG_BAUD`]。
///
/// 不用 [`SocInfo::log_baud_rate`]：它的缺省 921600 是别的芯片族的口径，F101 缺省是 115200。
fn log_baud(info: &SocInfo) -> u32 {
    info.user
        .as_ref()
        .and_then(|user| user.log_br.as_deref())
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|baud| *baud > 0)
        .unwrap_or(F101_DEFAULT_LOG_BAUD)
}

/// 取 `info.json` 里某个波特率字段，缺失/非法时回落缺省值。
fn declared_baud(info: &SocInfo, field: impl Fn(&crate::info::SocDownload) -> Option<&str>, default: u32) -> u32 {
    field(&info.download)
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|baud| *baud > 0)
        .unwrap_or(default)
}

/// 从 app 镜像里提取启动标记 source：SDK 把 `F101_CSDK_BOOT … source=<id>` 作为一段 C
/// 字符串字面量编进只读段，因此按「同一个字面量内」找 `source=` 的值（到空白或结尾）。
pub fn extract_source_id(image: &[u8]) -> Option<String> {
    BOOT_BANNERS.iter().find_map(|banner| {
        let mut from = 0;
        while let Some(offset) = find(&image[from..], banner) {
            let start = from + offset + banner.len();
            let end = image[start..].iter().position(|&byte| byte == 0).map_or(image.len(), |len| start + len);
            if let Some(source) = parse_boot_source(&image[start..end]) {
                return Some(source);
            }
            from = start;
        }
        None
    })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// 启动行剩余部分里的 `source=` 值（到空白或结尾），没有则为 `None`。
fn parse_boot_source(rest: &[u8]) -> Option<String> {
    let position = find(rest, b"source=")? + b"source=".len();
    let value = &rest[position..];
    let end = value.iter().position(|byte| !byte.is_ascii_graphic()).unwrap_or(value.len());
    (end > 0).then(|| String::from_utf8_lossy(&value[..end]).into_owned())
}

fn validate_partitions(layout: &F101Layout, flash_size: u32) -> Result<Vec<F101Partition>> {
    ensure!(!layout.partitions.is_empty(), "F101 partitions.json 未声明任何分区");
    let mut partitions = Vec::with_capacity(layout.partitions.len());
    for (name, spec) in &layout.partitions {
        ensure!(!name.is_empty() && name.trim() == name, "F101 分区名无效: {name:?}");
        ensure!(spec.size > 0, "F101 分区 {name} 的 size 必须大于 0");
        let end = spec.offset.checked_add(spec.size).with_context(|| format!("F101 分区 {name} 的 offset+size 溢出"))?;
        ensure!(
            end <= flash_size as u64,
            "F101 分区 {name} 越界: 0x{:X}+0x{:X} 超出 flash_size 0x{flash_size:X}",
            spec.offset,
            spec.size
        );
        partitions.push(F101Partition {
            name: name.clone(),
            offset: u32::try_from(spec.offset).with_context(|| format!("F101 分区 {name} 的 offset 超出 32 位地址空间"))?,
            size: u32::try_from(spec.size).with_context(|| format!("F101 分区 {name} 的 size 超出 32 位地址空间"))?,
        });
    }
    partitions.sort_by_key(|partition| partition.offset);
    for pair in partitions.windows(2) {
        ensure!(
            pair[0].end() <= pair[1].offset,
            "F101 分区重叠: {} [0x{:X},0x{:X}) 与 {} [0x{:X},0x{:X})",
            pair[0].name,
            pair[0].offset,
            pair[0].end(),
            pair[1].name,
            pair[1].offset,
            pair[1].end()
        );
    }
    Ok(partitions)
}

/// 按 `info.json` 的角色字段加载镜像（bootloader.bin / rom.file / script.file）。
///
/// 分区存在而镜像文件缺失、镜像超出分区容量都直接报错：这类包不完整，不能带着残包去写 NOR。
/// 例外是 `script`：`info.json` 的 `script.file` 只是声明现场合成的脚本镜像名与 VM 参数，
/// 新 SDK 的归档里本来就没有 `script.bin`，缺失时脚本分区保持「无镜像」；旧包带这个文件时
/// 仍按角色加载。
/// app 镜像同时用于提取启动标记 source，返回给调用方。
fn load_images(info: &SocInfo, partitions: &[F101Partition], archive: &mut SocArchive) -> Result<(Vec<F101Image>, Option<String>)> {
    let roles = [
        ("bootloader", F101_BOOTLOADER_FILE.to_string()),
        ("app", info.rom.file.clone()),
        ("script", info.script.file.clone()),
    ];
    let mut images = Vec::with_capacity(roles.len());
    let mut source_id = None;
    for (partition_name, file) in roles {
        let Some(partition) = partitions.iter().find(|partition| partition.name == partition_name) else {
            continue;
        };
        ensure!(!file.trim().is_empty(), "F101 分区 {partition_name} 缺少 info.json 的镜像文件名");
        ensure!(is_simple_relative_file(&file), "F101 镜像文件名不安全: {file:?}（只允许简单相对文件名）");
        // 脚本镜像由刷机时合成，归档里没有它是正常形态；其它角色缺文件说明包不完整。
        if partition_name == "script" && !archive.exists(&file) {
            continue;
        }
        ensure!(archive.exists(&file), "F101 分区 {partition_name} 的镜像 {file} 不在 .soc 归档中");
        let data = archive.read(&file)?;
        ensure!(!data.is_empty(), "F101 镜像 {file} 为空");
        let bytes = u32::try_from(data.len()).with_context(|| format!("F101 镜像 {file} 长度超出 32 位"))?;
        ensure!(
            bytes <= partition.size,
            "F101 镜像 {file} 的 {bytes} 字节超出分区 {partition_name} 的容量 {} 字节",
            partition.size
        );
        if partition_name == "app" {
            source_id = extract_source_id(&data);
        }
        images.push(F101Image {
            partition: partition_name.to_string(),
            file,
            offset: partition.offset,
            size: partition.size,
            bytes,
            sha256: format!("{:x}", Sha256::digest(&data)),
        });
    }
    images.sort_by_key(|image| image.offset);
    Ok((images, source_id))
}

/// 脚本分区在 `info.json` 里有第二份描述（`rom.fs.script.offset`、`download.script_addr`）。
///
/// 新包没有 `script.bin` 之后，脚本分区只能靠这两个字段和设备侧的挂载点对齐；两者与
/// `partitions.json` 不一致时，用户脚本会被写到错误位置，因此这里直接拒绝加载。
fn validate_script_partition(info: &SocInfo, partitions: &[F101Partition]) -> Result<()> {
    let Some(partition) = partitions.iter().find(|partition| partition.name == "script") else {
        return Ok(());
    };
    let described = [
        (
            "rom.fs.script.offset",
            info.rom.fs.as_ref().and_then(|fs| fs.script.as_ref()).and_then(|script| script.offset.as_deref()),
        ),
        ("download.script_addr", info.download.script_addr.as_deref()),
    ];
    for (field, value) in described {
        let Some(addr) = value.and_then(crate::parse_addr) else {
            continue;
        };
        ensure!(
            addr == u64::from(partition.offset),
            "F101 固件包的 {field}=0x{addr:X} 与 partitions.json 的 script 分区 0x{:X} 不一致：脚本会被写到错误位置",
            partition.offset
        );
    }
    Ok(())
}

/// 校验镜像字节数与 SHA-256，返回归一化的小写摘要。
fn verify_image(image: &F101Image, data: &[u8]) -> Result<String> {
    ensure!(
        data.len() as u64 == image.bytes as u64,
        "F101 镜像 {} 的实际大小 {} 与加载时记录的 bytes {} 不一致",
        image.file,
        data.len(),
        image.bytes
    );
    let digest = format!("{:x}", Sha256::digest(data));
    ensure!(
        digest.eq_ignore_ascii_case(&image.sha256),
        "F101 镜像 {} 的 SHA-256 校验失败（期望 {}，实际 {digest}）",
        image.file,
        image.sha256
    );
    Ok(digest)
}

/// 只接受简单相对文件名：不含路径分隔符、盘符、`.`/`..` 与首尾空白。
fn is_simple_relative_file(name: &str) -> bool {
    !name.is_empty() && name.trim() == name && name != "." && name != ".." && !name.contains(['/', '\\', ':', '\0'])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const REAL_S3_SOC: &str = r"D:\github\luatos-sdk-f101s3\soc_types\F101S3\101\LuatOS-SoC_V1001_F101S3_101.soc";
    const REAL_S4_SOC: &str = r"D:\github\luatos-sdk-f101s3\soc_types\F101S4\101\LuatOS-SoC_V1001_F101S4_101.soc";
    /// SDK 101 布局（与 `projects/luatos/partitions/101.json` 一致，2026-12-04 起六段）。
    const TEST_PARTITIONS: [(&str, u64, u64); 6] = [
        ("bootloader", 0x000000, 0x020000),
        ("app", 0x020000, 0x380000),
        ("script", 0x3A0000, 0x380000),
        ("upgrade", 0x720000, 0x500000),
        ("littlefs", 0xC20000, 0x3D0000),
        ("kv", 0xFF0000, 0x010000),
    ];
    const TEST_SOURCE_ID: &str = "d456667e940e83a5ac3ee79c1c9767ae3ebc17db61c21525798b203cbd12cdf5";

    fn partitions_json() -> serde_json::Value {
        let mut partitions = serde_json::Map::new();
        for (name, offset, size) in TEST_PARTITIONS {
            partitions.insert(name.to_string(), serde_json::json!({"offset": format!("0x{offset:06X}"), "size": format!("0x{size:06X}")}));
        }
        serde_json::json!({
            "firmware_type": 101,
            "flash_size": "0x1000000",
            "erase_size": "0x1000",
            "psram_base": "0x40000000",
            "psram_size": "0x1000000",
            "partitions": partitions,
        })
    }

    fn info_json(chip: &str) -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "chip": {"type": chip, "ram": {"total": 16384, "sys": 1024, "lua": 512}},
            "rom": {
                "file": "app.img",
                "fs": {
                    "filesystem": {"offset": "c20000", "size": 3904, "type": "lfs"},
                    "script": {"offset": "3a0000", "size": 3584, "type": "luadb"},
                    "kv": {"offset": "ff0000", "size": 64, "type": "fskv"}
                },
                "version-bsp": "V1001"
            },
            "script": {"file": "script.bin", "lua": "5.3", "bitw": 64, "use-luac": true, "use-debug": true},
            "fs": {"total_len": 256, "format_len": "1000"},
            "user": {"log_br": "115200", "type": "soc"},
            "download": {
                "bl_addr": "0", "app_addr": "20000", "script_addr": "3a0000",
                "nvm_addr": "ff0000", "fskv_addr": "ff0000", "fs_addr": "c20000",
                "bootloader_br": "6000000", "force_br": "6000000"
            },
            "fota": {"full_addr": "720000", "fota_len": "500000"}
        })
    }

    /// app 镜像里带启动行（SDK 把整行作为字面量编进只读段）。
    fn app_image(source: Option<&str>) -> Vec<u8> {
        let mut app = b"FARD\x02\x00\x00\x00app-payload-for-f101-test".to_vec();
        if let Some(source) = source {
            app.extend_from_slice(format!("\0F101_CSDK_BOOT board=air8607 model=F101S4 source={source}\n\0I/main LuatOS@F101S4 base 26.04 bsp V1001 64bit\n\0").as_bytes());
        }
        app
    }

    fn script_image() -> Vec<u8> {
        b"script-image-for-f101-test".to_vec()
    }

    fn bootloader_image() -> Vec<u8> {
        b"bootloader-image-for-f101-test".to_vec()
    }

    fn fixture_files(app: &[u8], script: Option<&[u8]>, bootloader: Option<&[u8]>) -> Vec<(String, Vec<u8>)> {
        let mut files = vec![("app.img".to_string(), app.to_vec())];
        if let Some(script) = script {
            files.push(("script.bin".to_string(), script.to_vec()));
        }
        if let Some(bootloader) = bootloader {
            files.push((F101_BOOTLOADER_FILE.to_string(), bootloader.to_vec()));
        }
        files
    }

    /// 默认夹具：S3 标准包，三个角色镜像齐全，app 带启动行。
    fn fixture() -> (tempfile::NamedTempFile, F101Package) {
        load_ok(
            info_json("f101s3"),
            partitions_json(),
            &fixture_files(&app_image(Some(TEST_SOURCE_ID)), Some(&script_image()), Some(&bootloader_image())),
        )
    }

    fn write_soc(info: &serde_json::Value, partitions: Option<&serde_json::Value>, files: &[(String, Vec<u8>)]) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut writer = zip::ZipWriter::new(file.reopen().unwrap());
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("info.json", options).unwrap();
        writer.write_all(&serde_json::to_vec(info).unwrap()).unwrap();
        if let Some(partitions) = partitions {
            writer.start_file(F101_PARTITIONS_FILE, options).unwrap();
            writer.write_all(&serde_json::to_vec(partitions).unwrap()).unwrap();
        }
        for (name, data) in files {
            writer.start_file(name.as_str(), options).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
        file
    }

    fn load(info: serde_json::Value, partitions: serde_json::Value, files: &[(String, Vec<u8>)]) -> Result<F101Package> {
        load_result(info, Some(partitions), files)
    }

    fn load_result(info: serde_json::Value, partitions: Option<serde_json::Value>, files: &[(String, Vec<u8>)]) -> Result<F101Package> {
        let file = write_soc(&info, partitions.as_ref(), files);
        SocArchive::open(file.path().to_str().unwrap()).and_then(|mut archive| F101Package::load(&mut archive))
    }

    fn load_ok(info: serde_json::Value, partitions: serde_json::Value, files: &[(String, Vec<u8>)]) -> (tempfile::NamedTempFile, F101Package) {
        let file = write_soc(&info, Some(&partitions), files);
        let package = SocArchive::open(file.path().to_str().unwrap())
            .and_then(|mut archive| F101Package::load(&mut archive))
            .expect("夹具应当通过校验");
        (file, package)
    }

    fn load_error(info: serde_json::Value, partitions: serde_json::Value, files: &[(String, Vec<u8>)]) -> String {
        format!("{:#}", load(info, partitions, files).expect_err("应当拒绝该固件包"))
    }

    /// 标准 S3 包（旧包带 script.bin）：分区、镜像、source_id 与 PSRAM 都来自 info.json + partitions.json。
    #[test]
    fn standard_package_exposes_layout_and_images() {
        let (_file, package) = fixture();
        assert_eq!(package.chip_type(), "f101s3");
        assert!(!package.is_s4());
        assert_eq!(package.firmware_type(), 101);
        assert_eq!(package.flash_size(), 16 * 1024 * 1024);
        assert_eq!(package.erase_size(), 4096);
        assert_eq!(
            package.psram(),
            Some(F101Psram {
                base: 0x4000_0000,
                size: 0x100_0000
            })
        );
        assert_eq!(package.partitions().len(), 6);
        assert_eq!(package.images().len(), 3);
        assert_eq!(package.source_id(), Some(TEST_SOURCE_ID));
        assert_eq!(package.partition("app").unwrap().offset, 0x020000);
        assert_eq!(package.partition("littlefs").unwrap().end(), 0xFF0000);
        assert_eq!(package.partition("kv").unwrap().end(), 0x1000000, "kv 是 NOR 末尾分区");
        assert_eq!(package.image("app").unwrap().file, "app.img");
        assert_eq!(package.image_by_file("script.bin").unwrap().partition, "script");
        assert_eq!(package.image("bootloader").unwrap().bytes, bootloader_image().len() as u32);
        assert_eq!(package.image("app").unwrap().bytes, app_image(Some(TEST_SOURCE_ID)).len() as u32);
        assert!(package.image("res").is_none(), "角色只有 bootloader/app/script，不应有 res 镜像");
        assert!(package.image("upgrade").is_none());
        package.require_run_images().expect("三镜像齐全");
    }

    /// 归档内容的 SHA-256 与加载时记录一致，重复读取也按记录复核。
    #[test]
    fn image_bytes_reads_and_rechecks() {
        let (file, package) = fixture();
        let mut archive = SocArchive::open(file.path().to_str().unwrap()).unwrap();
        let app = package.image_bytes("app", &mut archive).unwrap();
        assert_eq!(app, app_image(Some(TEST_SOURCE_ID)));
        assert_eq!(format!("{:x}", Sha256::digest(&app)), package.image("app").unwrap().sha256);
        assert!(format!("{:#}", package.image_bytes("kv", &mut archive).unwrap_err()).contains("kv"));
    }

    /// S4 包使用自己的 chip.type，布局仍由 partitions.json 决定。
    #[test]
    fn s4_package_is_recognized_by_chip_type() {
        let files = fixture_files(&app_image(Some(TEST_SOURCE_ID)), Some(&script_image()), Some(&bootloader_image()));
        let (_file, package) = load_ok(info_json("f101s4"), partitions_json(), &files);
        assert!(package.is_s4());
        assert_eq!(package.chip_type(), "f101s4");
    }

    /// 没有启动行的 app 镜像：source_id 为空，由上层（完整 run）报错，不在加载阶段拒绝。
    #[test]
    fn app_without_boot_banner_has_no_source_id() {
        let files = fixture_files(&app_image(None), Some(&script_image()), Some(&bootloader_image()));
        let (_file, package) = load_ok(info_json("f101s3"), partitions_json(), &files);
        assert_eq!(package.source_id(), None);
    }

    #[test]
    fn extracts_source_from_banner() {
        let app = app_image(Some(TEST_SOURCE_ID));
        assert_eq!(extract_source_id(&app).as_deref(), Some(TEST_SOURCE_ID));
        // 旧固件的 `F101_BOOT` 行同样接受。
        assert_eq!(extract_source_id(b"\0F101_BOOT board=x model=y source=abc123\n\0").as_deref(), Some("abc123"));
        // 启动行里没有 source= 时不猜。
        assert_eq!(extract_source_id(b"\0F101_CSDK_BOOT board=x model=y\n\0"), None);
        assert_eq!(extract_source_id(b"no banner at all"), None);
        // 标记之后的另一个字面量里的 source= 不能借用。
        assert_eq!(extract_source_id(b"\0F101_CSDK_BOOT board=x\0source=other\0"), None);
    }

    /// 缺少 partitions.json 时给出可操作的错误，不把它当 legacy SOC。
    #[test]
    fn missing_partitions_file_is_reported() {
        let files = fixture_files(&app_image(Some(TEST_SOURCE_ID)), Some(&script_image()), Some(&bootloader_image()));
        let err = format!("{:#}", load_result(info_json("f101s3"), None, &files).expect_err("缺分区表应当失败"));
        assert!(err.contains(F101_PARTITIONS_FILE), "{err}");
    }

    #[test]
    fn rejects_non_f101_chip() {
        let files = fixture_files(&app_image(None), Some(&script_image()), Some(&bootloader_image()));
        for chip in ["air8101", "bk72xx"] {
            let err = load_error(info_json(chip), partitions_json(), &files);
            assert!(err.contains(chip), "错误应包含实际芯片名 {chip}: {err}");
            assert!(err.contains("chip.type"), "{err}");
        }
    }

    #[test]
    fn rejects_bad_layout_header() {
        let files = fixture_files(&app_image(None), Some(&script_image()), Some(&bootloader_image()));
        let mut partitions = partitions_json();
        partitions["firmware_type"] = serde_json::json!(102);
        assert!(load_error(info_json("f101s3"), partitions, &files).contains("firmware_type"));
        let mut partitions = partitions_json();
        partitions["flash_size"] = serde_json::json!("0x0");
        assert!(load_error(info_json("f101s3"), partitions, &files).contains("flash_size"));
        let mut partitions = partitions_json();
        partitions["erase_size"] = serde_json::json!("0x0");
        assert!(load_error(info_json("f101s3"), partitions, &files).contains("erase_size"));
        let mut partitions = partitions_json();
        partitions.as_object_mut().unwrap().remove("firmware_type");
        assert!(load_error(info_json("f101s3"), partitions, &files).contains("firmware_type"));
    }

    #[test]
    fn rejects_partition_out_of_bounds_and_overflow() {
        let files = fixture_files(&app_image(None), Some(&script_image()), Some(&bootloader_image()));
        for (offset, size) in [("0xF00000", "0x200000"), ("0x1000000", "0x1000"), ("0xFFFFFFFFFFFFF000", "0x2000")] {
            let mut partitions = partitions_json();
            partitions["partitions"]["kv"] = serde_json::json!({"offset": offset, "size": size});
            let err = load_error(info_json("f101s3"), partitions, &files);
            assert!(err.contains("溢出") || err.contains("越界"), "offset {offset} size {size}: {err}");
        }
    }

    #[test]
    fn rejects_overlapping_and_empty_partitions() {
        let files = fixture_files(&app_image(None), Some(&script_image()), Some(&bootloader_image()));
        let mut partitions = partitions_json();
        partitions["partitions"]["kv"] = serde_json::json!({"offset": "0xE80000", "size": "0x10000"});
        assert!(load_error(info_json("f101s3"), partitions, &files).contains("重叠"));
        let mut partitions = partitions_json();
        partitions["partitions"] = serde_json::json!({});
        assert!(load_error(info_json("f101s3"), partitions, &files).contains("未声明任何分区"));
        let mut partitions = partitions_json();
        partitions["partitions"]["kv"] = serde_json::json!({"offset": "0xE70000", "size": "0x0"});
        assert!(load_error(info_json("f101s3"), partitions, &files).contains("size"));
    }

    /// bootloader/app 声明了镜像却缺文件：包不完整，加载阶段就失败。
    #[test]
    fn rejects_missing_role_file() {
        let files = vec![("bootloader.bin".to_string(), bootloader_image())];
        let err = load_error(info_json("f101s3"), partitions_json(), &files);
        assert!(err.contains("app.img"), "{err}");
        assert!(err.contains("不在 .soc 归档中"), "{err}");
    }

    /// 新 SDK 的 101 包不打包脚本：`info.json` 仍声明 `script.file`（现场合成的镜像名与 VM 参数），
    /// 但归档里没有 script.bin。脚本分区「无镜像」，完整 run 只要求 bootloader/app。
    #[test]
    fn package_without_script_image_loads() {
        let files = fixture_files(&app_image(Some(TEST_SOURCE_ID)), None, Some(&bootloader_image()));
        let (_file, package) = load_ok(info_json("f101s4"), partitions_json(), &files);
        assert!(package.is_s4());
        assert_eq!(package.images().len(), 2, "只有 bootloader/app 两个镜像");
        assert!(package.image("script").is_none(), "脚本分区没有包内镜像");
        assert_eq!(package.partition("script").unwrap().offset, 0x3A0000);
        assert_eq!(package.source_id(), Some(TEST_SOURCE_ID));
        package.require_run_images().expect("完整 run 只要求 bootloader/app");
        // 脚本镜像不在包里，但 VM 参数照样来自 info.json 的 script 段，供现场合成镜像。
        assert_eq!(
            *package.script_vm(),
            F101ScriptVm {
                file: "script.bin".to_string(),
                bitw: 64,
                use_luac: true,
                use_debug: true,
            }
        );
    }

    /// 脚本分区在 info.json 里的两份描述必须与 partitions.json 一致，否则用户脚本会写到错误位置。
    #[test]
    fn rejects_script_partition_mismatch() {
        let files = fixture_files(&app_image(Some(TEST_SOURCE_ID)), None, Some(&bootloader_image()));
        let mut info = info_json("f101s4");
        info["download"]["script_addr"] = serde_json::json!("420000");
        let err = load_error(info, partitions_json(), &files);
        assert!(err.contains("download.script_addr"), "{err}");
        assert!(err.contains("script 分区"), "{err}");

        let mut info = info_json("f101s4");
        info["rom"]["fs"]["script"]["offset"] = serde_json::json!("420000");
        let err = load_error(info, partitions_json(), &files);
        assert!(err.contains("rom.fs.script.offset"), "{err}");
    }

    #[test]
    fn rejects_image_larger_than_partition() {
        let big_app = vec![0xA5u8; TEST_PARTITIONS[1].2 as usize + 1];
        let files = fixture_files(&big_app, Some(&script_image()), Some(&bootloader_image()));
        let err = load_error(info_json("f101s3"), partitions_json(), &files);
        assert!(err.contains("超出分区"), "{err}");
    }

    #[test]
    fn rejects_unsafe_app_file_names() {
        for name in ["../evil.bin", "/abs.bin", "dir/evil.bin", r"..\evil.bin", "C:/evil.bin", "..", ".", " evil.bin"] {
            let mut info = info_json("f101s3");
            info["rom"]["file"] = serde_json::json!(name);
            let files = fixture_files(&app_image(None), Some(&script_image()), Some(&bootloader_image()));
            let err = load_error(info, partitions_json(), &files);
            assert!(err.contains("文件名不安全"), "accepted {name:?}: {err}");
        }
    }

    /// 角色分区不存在时没有对应镜像，`require_run_images` 报出缺哪个分区。
    #[test]
    fn require_run_images_reports_missing_partition() {
        let mut partitions = partitions_json();
        partitions["partitions"].as_object_mut().unwrap().remove("app");
        let files = fixture_files(&app_image(None), None, Some(&bootloader_image()));
        let (_file, package) = load_ok(info_json("f101s3"), partitions, &files);
        assert!(package.image("app").is_none());
        let err = format!("{:#}", package.require_run_images().unwrap_err());
        assert!(err.contains("app"), "{err}");
    }

    /// 日志波特率取 `info.json` 的 `user.log_br`；缺失/非法时按 F101 的 115200 缺省（不是 921600）。
    #[test]
    fn log_baud_comes_from_user_log_br_with_f101_default() {
        let files = || fixture_files(&app_image(Some(TEST_SOURCE_ID)), Some(&script_image()), Some(&bootloader_image()));
        let (_file, package) = fixture();
        assert_eq!(package.log_baud(), 115_200, "夹具包的 user.log_br 是 115200");

        let mut info = info_json("f101s3");
        info["user"]["log_br"] = serde_json::json!("6000000");
        let (_file, package) = load_ok(info, partitions_json(), &files());
        assert_eq!(package.log_baud(), 6_000_000, "新 SDK 包把 user.log_br 设成 6000000");

        let mut info = info_json("f101s3");
        info["user"] = serde_json::json!({});
        let (_file, package) = load_ok(info, partitions_json(), &files());
        assert_eq!(package.log_baud(), F101_DEFAULT_LOG_BAUD, "没有 user.log_br 时用 F101 的 115200 缺省，不是 921600");

        let mut info = info_json("f101s3");
        info["user"]["log_br"] = serde_json::json!("not-a-baud");
        let (_file, package) = load_ok(info, partitions_json(), &files());
        assert_eq!(package.log_baud(), F101_DEFAULT_LOG_BAUD, "非法值回落缺省");
    }

    /// Bootloader 握手/传输波特率取 `download.bootloader_br` / `download.force_br`；
    /// 旧包没有这两个字段时都回落 115200。
    #[test]
    fn loader_and_transfer_baud_come_from_download_fields() {
        let files = || fixture_files(&app_image(Some(TEST_SOURCE_ID)), Some(&script_image()), Some(&bootloader_image()));
        let (_file, package) = fixture();
        assert_eq!(package.bootloader_baud(), 6_000_000, "夹具包声明新 Bootloader 6 Mbaud");
        assert_eq!(package.transfer_baud(), 6_000_000, "夹具包声明传输 6 Mbaud");

        let mut info = info_json("f101s3");
        info["download"].as_object_mut().unwrap().remove("bootloader_br");
        info["download"]["force_br"] = serde_json::json!("115200");
        let (_file, package) = load_ok(info, partitions_json(), &files());
        assert_eq!(package.bootloader_baud(), F101_DEFAULT_LOADER_BAUD, "旧包没有 bootloader_br 时用 115200");
        assert_eq!(package.transfer_baud(), 115_200);

        let mut info = info_json("f101s3");
        info["download"]["bootloader_br"] = serde_json::json!("not-a-baud");
        info["download"]["force_br"] = serde_json::json!("0");
        let (_file, package) = load_ok(info, partitions_json(), &files());
        assert_eq!(package.bootloader_baud(), F101_DEFAULT_LOADER_BAUD, "非法 bootloader_br 回落缺省");
        assert_eq!(package.transfer_baud(), F101_DEFAULT_TRANSFER_BAUD, "0 不是合法速率，回落缺省");
    }

    /// 分区里没有镜像的角色（kv/littlefs/upgrade）不会被凭空补一个镜像。
    #[test]
    fn only_role_partitions_carry_images() {
        let (_file, package) = fixture();
        for name in ["kv", "littlefs", "upgrade"] {
            assert!(package.image(name).is_none(), "{name} 不应有镜像");
            assert!(package.partition(name).is_some(), "{name} 分区应当存在");
        }
    }

    /// 真实 SDK S3 包：标准 info.json + partitions.json，三个镜像与启动标记全部可用。
    #[test]
    fn real_f101s3_soc_loads_and_validates() {
        real_soc_loads(REAL_S3_SOC, false);
    }

    /// 真实 SDK S4 包：同一格式另一种型号。
    #[test]
    fn real_f101s4_soc_loads_and_validates() {
        real_soc_loads(REAL_S4_SOC, true);
    }

    fn real_soc_loads(path: &str, s4: bool) {
        if !std::path::Path::new(path).exists() {
            eprintln!("Skipping: {path} not found");
            return;
        }
        let info: SocInfo = crate::read_soc_info(path).expect("read_soc_info");
        assert_eq!(info.family(), ChipFamily::F101);
        assert_eq!(info.rom.file, "app.img");
        assert_eq!(info.script.file, "script.bin", "info.json 仍声明现场合成的脚本镜像名与 VM 参数");
        assert_eq!(info.script_bitw(), 64, "F101 是 64 位 VM");
        assert!(info.script_use_luac());
        assert_eq!(info.download.bl_addr.as_deref(), Some("0"));
        assert_eq!(info.app_addr(), Some(0x020000));
        assert_eq!(info.script_addr(), 0x3A0000);
        assert_eq!(info.fs_addr(), Some(0xC20000));
        assert_eq!(info.nvm_addr(), Some(0xFF0000));

        let mut archive = SocArchive::open(path).expect("SocArchive::open");
        let package = F101Package::load(&mut archive).expect("F101Package::load");
        assert_eq!(package.is_s4(), s4);
        assert_eq!(package.firmware_type(), 101);
        assert_eq!(package.flash_size(), 16 * 1024 * 1024);
        assert_eq!(package.erase_size(), 4096);
        assert_eq!(package.partitions().len(), 6);
        assert_eq!(package.images().len(), 2, "SDK 包只有 bootloader/app 两个镜像");
        assert!(package.image("script").is_none(), "脚本分区由刷机工具合成，包内没有镜像");
        assert!(package.image("res").is_none(), "角色只有 bootloader/app/script，不应有 res 镜像");
        package.require_run_images().expect("完整 run 只要求 bootloader/app");
        assert_eq!(package.partition("app").unwrap().offset, 0x020000);
        assert_eq!(package.partition("script").unwrap().offset, 0x3A0000);
        assert_eq!(package.partition("kv").unwrap().offset, 0xFF0000);
        assert_eq!(package.partition("littlefs").unwrap().offset, 0xC20000);
        assert_eq!(package.partition("littlefs").unwrap().end(), 0xFF0000);
        assert_eq!(package.partition("kv").unwrap().end(), 0x1000000);

        assert_eq!(package.log_baud(), 6_000_000, "新 SDK 的 101 包把 info.json 的 user.log_br 设成 6000000");
        assert_eq!(package.bootloader_baud(), 6_000_000, "新 SDK 的 101 包声明 Bootloader 6 Mbaud 握手");
        assert_eq!(package.transfer_baud(), 6_000_000, "新 SDK 的 101 包声明传输 6 Mbaud");
        let bootloader = package.image_bytes("bootloader", &mut archive).expect("image_bytes");
        assert!(bootloader.len() <= 64 * 1024, "Bootloader 镜像不能超过 64 KiB，实际 {} 字节", bootloader.len());
        assert_eq!(package.image("bootloader").unwrap().bytes, bootloader.len() as u32);
        let app = package.image_bytes("app", &mut archive).expect("app bytes");
        assert!(!app.is_empty());
        // 启动身份来自 app.img 里的启动行，与真机启动日志一致。
        let source = package.source_id().expect("app.img 应当带 F101_CSDK_BOOT 启动行");
        assert_eq!(source.len(), 64, "source 应为 64 位十六进制: {source}");
        assert!(source.chars().all(|c| c.is_ascii_hexdigit()), "{source}");
        assert!(package.image_bytes("script", &mut archive).is_err(), "包内没有脚本镜像");
        let script_partition = package.partition("script").expect("脚本分区");
        assert_eq!(script_partition.offset, 0x3A0000);
        assert_eq!(script_partition.size, 0x380000);
        // PSRAM 容量随型号不同：S3 16 MiB，S4 32 MiB。
        let psram = package.psram().expect("partitions.json 应当带 PSRAM 参数");
        assert_eq!(psram.base, 0x4000_0000);
        assert_eq!(psram.size, if s4 { 0x200_0000 } else { 0x100_0000 });
    }
}
