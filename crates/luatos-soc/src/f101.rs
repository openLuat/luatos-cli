// F101 分区化 SOC（format = f101s3-partitioned-soc-v1 / f101s4-partitioned-soc-v1）的强类型元数据与硬件前校验。
//
// 该格式没有 legacy 的 rom/script/download 字段，固件与地址都由 partitions/images 描述；
// 所有偏移都以 info.json 为准，本模块不硬编码任何分区地址。

use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::info::{deserialize_size_flex, deserialize_size_flex_required, SocChip};
use crate::{ChipFamily, SocArchive};

/// F101S3 分区化 SOC 的 format 标识。
pub const F101S3_FORMAT: &str = "f101s3-partitioned-soc-v1";
/// F101S4 分区化 SOC 的 format 标识。
pub const F101S4_FORMAT: &str = "f101s4-partitioned-soc-v1";
/// 兼容别名，等价于 [`F101S3_FORMAT`] 这个 S3 显式常量。
pub const F101_FORMAT: &str = F101S3_FORMAT;
/// F101 的 firmware_type（101 固件包）。
pub const F101_FIRMWARE_TYPE: u64 = 101;
/// F101 完整 run 依赖的镜像分区角色：S3/S4 共用同一份 Bootloader，都只要求 bootloader/app/script。
pub const F101_RUN_PARTITIONS: [&str; 3] = ["bootloader", "app", "script"];
/// info.json 未给出 erase_size 时的缺省擦除块大小（字节）。
pub const F101_DEFAULT_ERASE_SIZE: u64 = 4096;

/// info.json 中的 F101 扩展元数据（强类型，字段必填项由 serde 保证）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct F101Info {
    pub format: String,
    #[serde(deserialize_with = "deserialize_size_flex_required")]
    pub firmware_type: u64,
    pub chip: SocChip,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(deserialize_with = "deserialize_size_flex_required")]
    pub flash_size: u64,
    #[serde(default, deserialize_with = "deserialize_size_flex", skip_serializing_if = "Option::is_none")]
    pub erase_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub psram: Option<serde_json::Value>,
    pub partitions: BTreeMap<String, F101PartitionSpec>,
    pub images: Vec<F101ImageSpec>,
}

impl F101Info {
    /// 是否为 F101S4 包（chip.type 为 f101s4，大小写不敏感）。
    pub fn is_s4(&self) -> bool {
        self.chip.chip_type.eq_ignore_ascii_case("f101s4")
    }

    /// 元数据头部校验：chip 族、format 与型号配套、firmware_type、flash_size；不访问归档内容。
    pub fn validate_header(&self) -> Result<()> {
        // 先判芯片族：非 F101 芯片的问题与 format 版本无关，报 chip.type 才不误导。
        ensure!(
            ChipFamily::from_chip_type(&self.chip.chip_type) == ChipFamily::F101,
            "F101 SOC 的 chip.type 不受支持: {}（期望 f101/f101s3/f101s4）",
            self.chip.chip_type
        );
        ensure!(
            (self.format == F101S3_FORMAT && !self.is_s4()) || (self.format == F101S4_FORMAT && self.is_s4()),
            "不支持的 F101 SOC 格式/型号组合: format={} chip={}",
            self.format,
            self.chip.chip_type
        );
        ensure!(
            self.firmware_type == F101_FIRMWARE_TYPE,
            "F101 SOC 的 firmware_type 必须为 {F101_FIRMWARE_TYPE}，实际 {}",
            self.firmware_type
        );
        ensure!(self.flash_size > 0, "F101 SOC 的 flash_size 必须大于 0");
        ensure!(self.flash_size <= u32::MAX as u64, "F101 SOC 的 flash_size {} 超出 32 位地址空间", self.flash_size);
        let erase_size = self.erase_size();
        ensure!(erase_size > 0, "F101 SOC 的 erase_size 必须大于 0");
        ensure!(erase_size <= u32::MAX as u64, "F101 SOC 的 erase_size {erase_size} 超出 32 位地址空间");
        Ok(())
    }

    /// 擦除块大小（字节），缺省按 4 KiB。
    pub fn erase_size(&self) -> u64 {
        self.erase_size.unwrap_or(F101_DEFAULT_ERASE_SIZE)
    }

    /// 按名字取原始分区描述。
    pub fn partition(&self, name: &str) -> Option<&F101PartitionSpec> {
        self.partitions.get(name)
    }

    /// 按分区名取镜像文件名。
    pub fn image_file(&self, partition: &str) -> Option<&str> {
        self.images.iter().find(|image| image.partition == partition).map(|image| image.file.as_str())
    }
}

/// info.json 中的原始分区描述（字节偏移与字节长度）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct F101PartitionSpec {
    #[serde(deserialize_with = "deserialize_size_flex_required")]
    pub offset: u64,
    #[serde(deserialize_with = "deserialize_size_flex_required")]
    pub size: u64,
}

/// info.json 中的原始镜像描述（关联分区、归档内文件与完整性信息）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct F101ImageSpec {
    pub partition: String,
    pub file: String,
    #[serde(deserialize_with = "deserialize_size_flex_required")]
    pub offset: u64,
    #[serde(deserialize_with = "deserialize_size_flex_required")]
    pub size: u64,
    #[serde(deserialize_with = "deserialize_size_flex_required")]
    pub bytes: u64,
    pub sha256: String,
}

/// 校验后的分区：偏移与长度均为字节，且已确认落在 flash 容量内、互不重叠。
#[derive(Debug, Clone, PartialEq, Eq)]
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

/// 校验后的镜像：已确认与分区一致、文件名安全、字节数与 SHA-256 与归档内容相符。
#[derive(Debug, Clone, PartialEq, Eq)]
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
#[derive(Debug, Clone)]
pub struct F101Package {
    info: F101Info,
    flash_size: u32,
    erase_size: u32,
    partitions: Vec<F101Partition>,
    images: Vec<F101Image>,
}

impl F101Package {
    /// 从已打开的归档加载并校验 F101 包；legacy SOC 会明确报错。
    pub fn load(archive: &mut SocArchive) -> Result<Self> {
        let info = archive.info().f101_meta().cloned().context("不是 F101 分区化 SOC（info.json 缺少 F101 分区化元数据）")?;
        info.validate_header()?;
        let flash_size = u32::try_from(info.flash_size).context("F101 flash_size 超出 32 位地址空间")?;
        let erase_size = u32::try_from(info.erase_size()).context("F101 erase_size 超出 32 位地址空间")?;
        let partitions = validate_partitions(&info, flash_size)?;
        let images = validate_images(&info, &partitions, archive)?;
        Ok(Self {
            info,
            flash_size,
            erase_size,
            partitions,
            images,
        })
    }

    /// 打开 .soc 并加载校验 F101 包（仍为纯内存读取）。
    pub fn load_from_soc(soc_path: &str) -> Result<Self> {
        let mut archive = SocArchive::open(soc_path)?;
        Self::load(&mut archive)
    }

    /// 原始 F101 元数据（含 psram、source_id 等未校验字段）。
    pub fn info(&self) -> &F101Info {
        &self.info
    }

    /// 是否为 F101S4 包（委托元数据的型号判断）。
    pub fn is_s4(&self) -> bool {
        self.info.is_s4()
    }

    /// flash 容量（字节）。
    pub fn flash_size(&self) -> u32 {
        self.flash_size
    }

    /// 擦除块大小（字节）。
    pub fn erase_size(&self) -> u32 {
        self.erase_size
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
        self.image(partition).with_context(|| format!("F101 SOC 缺少分区 {partition} 的镜像"))
    }

    /// 完整 run 所需的镜像：S3/S4 统一为 bootloader/app/script；res 不参与 run。
    pub fn require_run_images(&self) -> Result<()> {
        for partition in F101_RUN_PARTITIONS {
            self.require_image(partition)?;
        }
        Ok(())
    }

    /// 读取指定分区的镜像内容，并再次按声明的字节数与 SHA-256 校验。
    pub fn image_bytes(&self, partition: &str, archive: &mut SocArchive) -> Result<Vec<u8>> {
        let image = self.require_image(partition)?;
        let data = archive.read(&image.file)?;
        verify_image(image, &data)?;
        Ok(data)
    }
}

/// info.json 是否声明为 F101 分区化 SOC（S3/S4 format 标记或 f101/f101s3/f101s4 芯片名）。
pub fn is_f101_info(value: &serde_json::Value) -> bool {
    let format_matches = value
        .get("format")
        .and_then(|format| format.as_str())
        .is_some_and(|format| format == F101S3_FORMAT || format == F101S4_FORMAT);
    let chip_matches = value
        .get("chip")
        .and_then(|chip| chip.get("type"))
        .and_then(|chip_type| chip_type.as_str())
        .is_some_and(|chip_type| ChipFamily::from_chip_type(chip_type) == ChipFamily::F101);
    format_matches || chip_matches
}

fn validate_partitions(info: &F101Info, flash_size: u32) -> Result<Vec<F101Partition>> {
    ensure!(!info.partitions.is_empty(), "F101 SOC 未声明任何分区");
    let mut partitions = Vec::with_capacity(info.partitions.len());
    for (name, spec) in &info.partitions {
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

fn validate_images(info: &F101Info, partitions: &[F101Partition], archive: &mut SocArchive) -> Result<Vec<F101Image>> {
    ensure!(!info.images.is_empty(), "F101 SOC 未声明任何镜像");
    let mut images: Vec<F101Image> = Vec::with_capacity(info.images.len());
    for spec in &info.images {
        let partition = partitions
            .iter()
            .find(|partition| partition.name == spec.partition)
            .with_context(|| format!("F101 镜像 {} 引用了未声明的分区 {}", spec.file, spec.partition))?;
        ensure!(
            spec.offset == partition.offset as u64,
            "F101 镜像 {} 的 offset 0x{:X} 与分区 {} 的 0x{:X} 不一致",
            spec.file,
            spec.offset,
            spec.partition,
            partition.offset
        );
        ensure!(
            spec.size == partition.size as u64,
            "F101 镜像 {} 的 size 0x{:X} 与分区 {} 的 0x{:X} 不一致",
            spec.file,
            spec.size,
            spec.partition,
            partition.size
        );
        ensure!(is_simple_relative_file(&spec.file), "F101 镜像文件名不安全: {:?}（只允许简单相对文件名）", spec.file);
        ensure!(spec.bytes > 0, "F101 镜像 {} 的 bytes 必须大于 0", spec.file);
        ensure!(
            spec.bytes <= spec.size,
            "F101 镜像 {} 的 bytes {} 超出分区 {} 的容量 {}",
            spec.file,
            spec.bytes,
            spec.partition,
            spec.size
        );
        ensure!(is_sha256_hex(&spec.sha256), "F101 镜像 {} 的 sha256 格式无效: {}", spec.file, spec.sha256);
        ensure!(!images.iter().any(|image| image.partition == spec.partition), "F101 分区 {} 存在多个镜像", spec.partition);
        ensure!(archive.exists(&spec.file), "F101 镜像 {} 不存在于 .soc 归档中", spec.file);
        let data = archive.read(&spec.file)?;
        let mut image = F101Image {
            partition: spec.partition.clone(),
            file: spec.file.clone(),
            offset: partition.offset,
            size: partition.size,
            bytes: u32::try_from(spec.bytes).context("F101 镜像 bytes 超出 32 位长度")?,
            sha256: spec.sha256.clone(),
        };
        image.sha256 = verify_image(&image, &data)?;
        images.push(image);
    }
    images.sort_by_key(|image| image.offset);
    Ok(images)
}

/// 校验镜像字节数与 SHA-256，返回归一化的小写摘要。
fn verify_image(image: &F101Image, data: &[u8]) -> Result<String> {
    ensure!(
        data.len() as u64 == image.bytes as u64,
        "F101 镜像 {} 的实际大小 {} 与声明的 bytes {} 不一致",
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

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SocInfo;
    use std::io::Write;

    const REAL_SOC: &str = r"D:\github\luatos-sdk-f101s3\soc_types\F101S3\101\LuatOS-SoC_V1001_F101S3_101.soc";
    const REAL_S4_SOC: &str = r"D:\github\luatos-sdk-f101s3\soc_types\F101S4\101\LuatOS-SoC_V1001_F101S4_101.soc";
    const IMAGE_PARTITIONS: [&str; 4] = ["bootloader", "app", "script", "res"];
    const PARTITIONS: [(&str, u64, u64); 5] = [
        ("bootloader", 0x00000, 0x10000),
        ("app", 0x10000, 0x40000),
        ("script", 0x50000, 0x20000),
        ("res", 0x70000, 0x10000),
        ("kv", 0xF0000, 0x10000),
    ];

    fn image_data(partition: &str) -> Vec<u8> {
        format!("{partition}-payload-for-f101-test").into_bytes()
    }

    fn image_file(partition: &str) -> String {
        match partition {
            "bootloader" => "bootloader.bin".to_string(),
            "app" => "app.img".to_string(),
            "script" => "script.bin".to_string(),
            "res" => "default-regular.ttf".to_string(),
            other => format!("{other}.bin"),
        }
    }

    fn partition_spec(name: &str) -> (u64, u64) {
        let (_, offset, size) = PARTITIONS.iter().find(|(partition, _, _)| *partition == name).unwrap();
        (*offset, *size)
    }

    /// 合法 F101 元数据：5 个分区，4 个角色镜像，kv 无镜像。
    fn test_metadata() -> serde_json::Value {
        let partitions: serde_json::Map<String, serde_json::Value> = PARTITIONS
            .iter()
            .map(|(name, offset, size)| (name.to_string(), serde_json::json!({"offset": offset, "size": size})))
            .collect();
        let images: Vec<serde_json::Value> = IMAGE_PARTITIONS
            .iter()
            .map(|name| {
                let (offset, size) = partition_spec(name);
                let data = image_data(name);
                serde_json::json!({
                    "partition": name,
                    "file": image_file(name),
                    "offset": offset,
                    "size": size,
                    "bytes": data.len(),
                    "sha256": format!("{:x}", sha2::Sha256::digest(&data)),
                })
            })
            .collect();
        serde_json::json!({
            "format": F101_FORMAT,
            "firmware_type": F101_FIRMWARE_TYPE,
            "chip": {"type": "f101s3"},
            "source_id": "f101-test-source",
            "flash_size": 0x100000u64,
            "erase_size": 0x1000u64,
            "psram": {"base": 0x40000000u64, "size": 0x1000000u64, "shared_heap": {"base": "0x401d1000", "size": 14872576u64}},
            "partitions": partitions,
            "images": images,
        })
    }

    fn fixture_files() -> Vec<(String, Vec<u8>)> {
        IMAGE_PARTITIONS.iter().map(|name| (image_file(name), image_data(name))).collect()
    }

    /// 用给定 info.json 与附加文件构造最小 ZIP .soc。
    fn write_soc(metadata: &serde_json::Value, files: &[(String, Vec<u8>)]) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut writer = zip::ZipWriter::new(file.reopen().unwrap());
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("info.json", options).unwrap();
        writer.write_all(&serde_json::to_vec(metadata).unwrap()).unwrap();
        for (name, data) in files {
            writer.start_file(name.as_str(), options).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
        file
    }

    fn load_with(metadata: serde_json::Value) -> (tempfile::NamedTempFile, Result<F101Package>) {
        let file = write_soc(&metadata, &fixture_files());
        let path = file.path().to_str().unwrap().to_string();
        let result = SocArchive::open(&path).and_then(|mut archive| F101Package::load(&mut archive));
        (file, result)
    }

    fn load_error(metadata: serde_json::Value) -> String {
        let (_file, result) = load_with(metadata);
        format!("{:#}", result.expect_err("应当拒绝该元数据"))
    }

    fn legacy_metadata() -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "chip": {"type": "bk72xx"},
            "rom": {"file": "luatos.bin"},
            "script": {"file": "script.bin"},
            "download": {"script_addr": "0x2fd000"}
        })
    }

    /// 真实 SDK 101 包：当前三镜像布局（reserved 无 res），元数据、分区、镜像与哈希全部校验通过。
    #[test]
    fn real_f101s3_soc_loads_and_validates() {
        if !std::path::Path::new(REAL_SOC).exists() {
            eprintln!("Skipping: {REAL_SOC} not found");
            return;
        }
        let info: SocInfo = crate::read_soc_info(REAL_SOC).expect("read_soc_info");
        assert_eq!(info.family(), ChipFamily::F101);
        assert_eq!(info.script_bitw(), 64);
        assert_eq!(info.rom.file, "app.img");
        assert_eq!(info.script.file, "script.bin");
        assert_eq!(info.download.bl_addr.as_deref(), Some("0x0"));
        assert_eq!(info.download.app_addr.as_deref(), Some("0x20000"));
        assert_eq!(info.download.script_addr.as_deref(), Some("0x3A0000"));
        assert_eq!(info.download.fs_addr.as_deref(), Some("0xE80000"));
        assert_eq!(info.download.fskv_addr.as_deref(), Some("0xE70000"));

        let mut archive = SocArchive::open(REAL_SOC).expect("SocArchive::open");
        assert!(archive.info().f101_meta().is_some());
        let package = F101Package::load(&mut archive).expect("F101Package::load");
        assert_eq!(package.flash_size(), 16 * 1024 * 1024);
        assert_eq!(package.erase_size(), 4096);
        assert_eq!(package.partitions().len(), 7);
        assert_eq!(package.images().len(), 3, "当前 SDK 的 S3 包只有 bootloader/app/script 三个镜像");
        assert!(package.image("res").is_none(), "reserved 不是 res，不应有 res 镜像");
        assert_eq!(package.partition("app").unwrap().offset, 0x020000);
        assert_eq!(package.partition("script").unwrap().offset, 0x3A0000);
        assert_eq!(package.partition("kv").unwrap().offset, 0xE70000);
        assert_eq!(package.partition("littlefs").unwrap().offset, 0xE80000);
        assert_eq!(package.partition("littlefs").unwrap().end(), 0x1000000);
        package.require_run_images().expect("S3 完整 run 只要求 bootloader/app/script");
        assert_eq!(package.image("bootloader").unwrap().bytes, 40960);

        let bootloader = package.image_bytes("bootloader", &mut archive).expect("image_bytes");
        assert_eq!(bootloader.len(), 40960);
        assert_eq!(format!("{:x}", sha2::Sha256::digest(&bootloader)), package.image("bootloader").unwrap().sha256);
        assert_eq!(package.image_bytes("script", &mut archive).expect("script bytes").len(), 38480);
        assert!(!package.image_bytes("app", &mut archive).expect("app bytes").is_empty());
        assert_eq!(F101Package::load_from_soc(REAL_SOC).expect("load_from_soc").flash_size(), 16 * 1024 * 1024);
    }

    /// 真实 S4 101 包：3 个角色镜像、无 res，元数据与哈希全部校验通过。
    #[test]
    fn real_f101s4_soc_loads_and_validates() {
        if !std::path::Path::new(REAL_S4_SOC).exists() {
            eprintln!("Skipping: {REAL_S4_SOC} not found");
            return;
        }
        let info: SocInfo = crate::read_soc_info(REAL_S4_SOC).expect("read_soc_info");
        assert_eq!(info.family(), ChipFamily::F101);
        assert_eq!(info.rom.file, "app.img");
        assert_eq!(info.download.app_addr.as_deref(), Some("0x20000"));

        let package = F101Package::load_from_soc(REAL_S4_SOC).expect("load_from_soc");
        assert!(package.is_s4());
        assert_eq!(package.partitions().len(), 7);
        assert_eq!(package.images().len(), 3);
        assert!(package.image("res").is_none());
        package.require_run_images().expect("S3/S4 完整 run 都只需 bootloader/app/script");
    }

    /// S4 元数据使用自己的 format，且完整 run 不再要求 res 镜像。
    #[test]
    fn s4_metadata_uses_its_own_format() {
        let mut metadata = test_metadata();
        metadata["format"] = serde_json::json!(F101S4_FORMAT);
        metadata["chip"] = serde_json::json!({"type": "f101s4"});
        metadata["images"].as_array_mut().unwrap().retain(|image| image["partition"] != "res");
        let (_file, result) = load_with(metadata);
        let package = result.expect("S4 元数据应当通过校验");
        assert!(package.is_s4());
        assert!(package.image("res").is_none());
        package.require_run_images().expect("S4 完整 run 无需 res");
    }

    /// S3/S4 逐个缺 bootloader/app/script 都要报错；res 不在完整 run 的清单里。
    #[test]
    fn missing_run_image_is_reported_for_both_models() {
        for (format, chip) in [(F101S3_FORMAT, "f101s3"), (F101S4_FORMAT, "f101s4")] {
            for partition in F101_RUN_PARTITIONS {
                let mut metadata = test_metadata();
                metadata["format"] = serde_json::json!(format);
                metadata["chip"] = serde_json::json!({"type": chip});
                if chip == "f101s4" {
                    metadata["images"].as_array_mut().unwrap().retain(|image| image["partition"] != "res");
                }
                metadata["images"].as_array_mut().unwrap().retain(|image| image["partition"] != partition);
                let (_file, result) = load_with(metadata);
                let package = result.expect("缺少必需镜像仍可加载");
                assert!(package.image(partition).is_none());
                let err = format!("{:#}", package.require_run_images().unwrap_err());
                assert!(err.contains(partition), "{format} 缺少 {partition} 时应当报出分区名: {err}");
            }
        }
    }

    /// format 与芯片型号必须配套：错误必须同时给出实际 format 与 chip，便于定位。
    #[test]
    fn rejects_format_and_model_mismatch() {
        for (format, chip) in [(F101S3_FORMAT, "f101s4"), (F101S4_FORMAT, "f101"), (F101S4_FORMAT, "f101s3")] {
            let mut metadata = test_metadata();
            metadata["format"] = serde_json::json!(format);
            metadata["chip"] = serde_json::json!({"type": chip});
            let err = load_error(metadata);
            assert!(err.contains("格式/型号组合"), "format={format} chip={chip} 的错误缺少组合诊断: {err}");
            assert!(err.contains(&format!("format={format}")), "format={format} chip={chip} 的错误缺少实际 format: {err}");
            assert!(err.contains(&format!("chip={chip}")), "format={format} chip={chip} 的错误缺少实际 chip: {err}");
        }
    }

    /// 非 F101 芯片即使带 S4 format 也报 chip.type，不产生误导性的格式/型号诊断。
    #[test]
    fn non_f101_chip_is_reported_as_chip_error() {
        for chip in ["air8101", "bk72xx"] {
            let mut metadata = test_metadata();
            metadata["format"] = serde_json::json!(F101S4_FORMAT);
            metadata["chip"] = serde_json::json!({"type": chip});
            let err = load_error(metadata);
            assert!(err.contains(chip), "错误应当包含实际芯片名 {chip}: {err}");
            assert!(err.contains("chip.type"), "错误应当指向 chip.type: {err}");
            assert!(!err.contains("不支持的 F101 SOC 格式"), "不应给出格式/型号诊断: {err}");
        }
    }

    /// 合法包暴露分区、镜像查找与必需镜像检查。
    #[test]
    fn valid_package_exposes_partitions_and_images() {
        let (_file, result) = load_with(test_metadata());
        let package = result.expect("合法包应当通过校验");
        assert_eq!(package.flash_size(), 0x100000);
        assert_eq!(package.erase_size(), 0x1000);
        assert_eq!(package.partitions().len(), PARTITIONS.len());
        assert_eq!(package.partitions().first().unwrap().name, "bootloader");
        let app = package.partition("app").unwrap();
        assert_eq!((app.offset, app.size, app.end()), (0x10000, 0x40000, 0x50000));
        assert!(app.contains(0x10000, 0x40000));
        assert!(!app.contains(0x4FFFF, 0x2));
        assert_eq!(package.image("app").unwrap().file, "app.img");
        assert_eq!(package.image("app").unwrap().end(), 0x50000);
        assert_eq!(package.image_by_file("script.bin").unwrap().partition, "script");
        assert!(package.image("kv").is_none());
        assert!(package.image("missing").is_none());
        package.require_run_images().expect("res 之外的 3 个角色镜像齐全");
        assert!(format!("{:#}", package.require_image("kv").unwrap_err()).contains("kv"));
        assert_eq!(package.info().source_id.as_deref(), Some("f101-test-source"));
    }

    /// F101S3 使用 64 位 luac（SDK 链接 luat_inline_libs_64bit_size32.c）。
    #[test]
    fn f101_defaults_to_64_bit_luac() {
        let info: F101Info = serde_json::from_value(test_metadata()).unwrap();
        let soc = SocInfo::from_f101(info).unwrap();
        assert_eq!(soc.family(), ChipFamily::F101);
        assert_eq!(soc.script_bitw(), 64);
        assert!(soc.f101_meta().is_some());
    }

    #[test]
    fn image_bytes_reads_and_rechecks() {
        let file = write_soc(&test_metadata(), &fixture_files());
        let mut archive = SocArchive::open(file.path().to_str().unwrap()).unwrap();
        let package = F101Package::load(&mut archive).unwrap();
        assert_eq!(package.image_bytes("app", &mut archive).unwrap(), image_data("app"));
        assert!(format!("{:#}", package.image_bytes("kv", &mut archive).unwrap_err()).contains("kv"));
    }

    #[test]
    fn rejects_bad_sha256() {
        let mut metadata = test_metadata();
        metadata["images"][1]["sha256"] = serde_json::json!("0".repeat(64));
        let err = load_error(metadata);
        assert!(err.contains("SHA-256"), "{err}");
    }

    #[test]
    fn rejects_invalid_sha256_format() {
        let mut metadata = test_metadata();
        metadata["images"][1]["sha256"] = serde_json::json!("not-a-hash");
        let err = load_error(metadata);
        assert!(err.contains("sha256"), "{err}");
    }

    #[test]
    fn rejects_bytes_mismatch() {
        let mut metadata = test_metadata();
        let declared = image_data("app").len() as u64;
        metadata["images"][1]["bytes"] = serde_json::json!(declared + 1);
        let err = load_error(metadata);
        assert!(err.contains("不一致"), "{err}");
    }

    #[test]
    fn rejects_image_larger_than_partition() {
        let mut metadata = test_metadata();
        metadata["images"][1]["bytes"] = serde_json::json!(0x40001u64);
        let err = load_error(metadata);
        assert!(err.contains("超出分区"), "{err}");
    }

    #[test]
    fn rejects_partition_out_of_bounds_and_overflow() {
        for (offset, size) in [(0xF0000u64, 0x20000u64), (0x100000u64, 0x1000u64), (u64::MAX - 0xFFF, 0x2000u64)] {
            let mut metadata = test_metadata();
            metadata["partitions"]["kv"] = serde_json::json!({"offset": offset, "size": size});
            let err = load_error(metadata);
            assert!(err.contains("溢出") || err.contains("越界"), "offset {offset:#x} size {size:#x}: {err}");
        }
    }

    #[test]
    fn rejects_overlapping_partitions() {
        let mut metadata = test_metadata();
        metadata["partitions"]["kv"] = serde_json::json!({"offset": 0x78000, "size": 0x10000});
        let err = load_error(metadata);
        assert!(err.contains("重叠"), "{err}");
        let mut metadata = test_metadata();
        metadata["partitions"]["script"] = serde_json::json!({"offset": 0x20000, "size": 0x20000});
        let err = load_error(metadata);
        assert!(err.contains("重叠"), "{err}");
    }

    #[test]
    fn rejects_image_partition_mismatch() {
        let mut metadata = test_metadata();
        metadata["images"][1]["offset"] = serde_json::json!(0x20000);
        assert!(load_error(metadata).contains("offset"));
        let mut metadata = test_metadata();
        metadata["images"][1]["size"] = serde_json::json!(0x30000);
        assert!(load_error(metadata).contains("size"));
        let mut metadata = test_metadata();
        metadata["images"][1]["partition"] = serde_json::json!("missing");
        assert!(load_error(metadata).contains("未声明的分区"));
    }

    #[test]
    fn rejects_unsafe_image_file_names() {
        for name in ["../evil.bin", "/abs.bin", "dir/evil.bin", r"..\evil.bin", "C:/evil.bin", "..", ".", " evil.bin"] {
            let mut metadata = test_metadata();
            metadata["images"][1]["file"] = serde_json::json!(name);
            let err = load_error(metadata);
            assert!(err.contains("文件名不安全"), "accepted {name:?}: {err}");
        }
    }

    #[test]
    fn rejects_missing_image_file() {
        let metadata = test_metadata();
        let files: Vec<(String, Vec<u8>)> = fixture_files().into_iter().filter(|(name, _)| name != "default-regular.ttf").collect();
        let file = write_soc(&metadata, &files);
        let mut archive = SocArchive::open(file.path().to_str().unwrap()).unwrap();
        let err = format!("{:#}", F101Package::load(&mut archive).unwrap_err());
        assert!(err.contains("不存在于 .soc 归档中"), "{err}");
    }

    /// 旧 S3 包里的 res 镜像不参与完整 run：没有 res 也必须能通过必需镜像检查。
    #[test]
    fn s3_run_images_do_not_require_res() {
        let mut metadata = test_metadata();
        metadata["images"].as_array_mut().unwrap().retain(|image| image["partition"] != "res");
        let (_file, result) = load_with(metadata);
        let package = result.expect("缺少 res 镜像仍可加载");
        assert!(package.image("res").is_none());
        package.require_run_images().expect("S3 完整 run 不要求 res");
    }

    #[test]
    fn rejects_duplicate_images_for_one_partition() {
        let mut metadata = test_metadata();
        let duplicate = metadata["images"][1].clone();
        metadata["images"].as_array_mut().unwrap().push(duplicate);
        let err = load_error(metadata);
        assert!(err.contains("多个镜像"), "{err}");
    }

    #[test]
    fn rejects_bad_header() {
        let mut metadata = test_metadata();
        metadata["format"] = serde_json::json!("f101s3-partitioned-soc-v2");
        assert!(load_error(metadata).contains("不支持的 F101 SOC 格式"));
        let mut metadata = test_metadata();
        metadata["chip"] = serde_json::json!({"type": "air8101"});
        assert!(load_error(metadata).contains("chip.type"));
        let mut metadata = test_metadata();
        metadata["firmware_type"] = serde_json::json!(102);
        assert!(load_error(metadata).contains("firmware_type"));
        let mut metadata = test_metadata();
        metadata["flash_size"] = serde_json::json!(0);
        assert!(load_error(metadata).contains("flash_size"));
        let mut metadata = test_metadata();
        metadata["erase_size"] = serde_json::json!(0);
        assert!(load_error(metadata).contains("erase_size"));
    }

    /// 分区偏移写成十六进制字符串也接受（与 partitions.json 风格一致）。
    #[test]
    fn accepts_hex_partition_fields() {
        let mut metadata = test_metadata();
        metadata["partitions"]["app"] = serde_json::json!({"offset": "0x10000", "size": "0x40000"});
        metadata["images"][1]["offset"] = serde_json::json!("0x10000");
        metadata["images"][1]["size"] = serde_json::json!("0x40000");
        let (_file, result) = load_with(metadata);
        let package = result.expect("十六进制字符串偏移应当被接受");
        assert_eq!(package.partition("app").unwrap().size, 0x40000);
    }

    /// 声明为大写 SHA-256 也接受，校验后归一化为小写摘要。
    #[test]
    fn accepts_uppercase_declared_sha256() {
        let mut metadata = test_metadata();
        let declared = metadata["images"][1]["sha256"].as_str().unwrap().to_ascii_uppercase();
        metadata["images"][1]["sha256"] = serde_json::json!(declared);
        let (_file, result) = load_with(metadata);
        let package = result.expect("大写 SHA-256 应当被接受");
        assert_eq!(package.image("app").unwrap().sha256, format!("{:x}", sha2::Sha256::digest(image_data("app"))));
    }

    #[test]
    fn rejects_missing_metadata_fields() {
        for field in ["format", "firmware_type", "flash_size", "partitions", "images"] {
            let mut metadata = test_metadata();
            metadata.as_object_mut().unwrap().remove(field);
            let err = load_error(metadata);
            assert!(err.contains(field), "缺少 {field} 时应当报错: {err}");
        }
    }

    /// 未声明任何分区/镜像时直接报错。
    #[test]
    fn rejects_empty_partitions_and_images() {
        let mut metadata = test_metadata();
        metadata["partitions"] = serde_json::json!({});
        assert!(load_error(metadata).contains("未声明任何分区"));
        let mut metadata = test_metadata();
        metadata["images"] = serde_json::json!([]);
        assert!(load_error(metadata).contains("未声明任何镜像"));
    }

    #[test]
    fn legacy_soc_still_parses_without_f101_metadata() {
        let files = vec![("luatos.bin".to_string(), vec![1u8, 2, 3]), ("script.bin".to_string(), vec![4u8, 5])];
        let file = write_soc(&legacy_metadata(), &files);
        let path = file.path().to_str().unwrap();
        let info = crate::read_soc_info(path).expect("legacy read_soc_info");
        assert_eq!(info.family(), ChipFamily::Bk72xx);
        assert!(info.f101_meta().is_none());
        assert_eq!(info.rom.file, "luatos.bin");
        assert_eq!(info.script_addr(), 0x2FD000);

        let mut archive = SocArchive::open(path).expect("legacy SocArchive::open");
        assert!(archive.info().f101_meta().is_none());
        assert_eq!(archive.read("luatos.bin").unwrap(), vec![1, 2, 3]);
        assert!(F101Package::load(&mut archive).is_err(), "legacy SOC 不能被当作 F101 包");
    }

    /// legacy SOC 缺 rom/script/download 仍然失败，F101 支持不放宽必填校验。
    #[test]
    fn legacy_soc_missing_required_fields_still_fails() {
        for field in ["rom", "script", "download"] {
            let mut metadata = legacy_metadata();
            metadata.as_object_mut().unwrap().remove(field);
            let file = write_soc(&metadata, &[]);
            let path = file.path().to_str().unwrap();
            let err = format!("{:#}", crate::read_soc_info(path).expect_err("缺字段应当失败"));
            assert!(err.contains(field), "缺少 {field} 时应当报错: {err}");
            assert!(SocArchive::open(path).is_err(), "缺少 {field} 时 SocArchive::open 应当失败");
        }
    }

    /// 非 F101 芯片即使带 format 标记也不会走 F101 分支，仍按 header 校验拒绝。
    #[test]
    fn format_marker_does_not_bypass_chip_check() {
        let mut metadata = test_metadata();
        metadata["chip"] = serde_json::json!({"type": "bk72xx"});
        let file = write_soc(&metadata, &fixture_files());
        let err = format!("{:#}", SocArchive::open(file.path().to_str().unwrap()).err().expect("chip 不匹配应当失败"));
        assert!(err.contains("chip.type"), "{err}");
    }

    /// chip 为 f101s3 时优先按 F101 解析，不会当作 legacy SOC 通过。
    #[test]
    fn f101_chip_is_never_parsed_as_legacy() {
        let mut metadata = legacy_metadata();
        metadata["chip"] = serde_json::json!({"type": "f101"});
        let file = write_soc(&metadata, &[]);
        let err = format!("{:#}", crate::read_soc_info(file.path().to_str().unwrap()).expect_err("F101 芯片名应当走 F101 校验"));
        assert!(err.contains("F101"), "{err}");
    }
}
