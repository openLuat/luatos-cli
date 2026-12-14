//! F101 OTA2 包格式（小端）。
//!
//! 包头 64 字节：magic "OTA2"、version=2、header_size=64、entry_count、flags、
//! package_len、header_crc32、package_md5、28 字节保留。
//! 每个条目 64 字节：16 字节目标名、codec、payload 相对偏移与长度、raw 长度、
//! block_len、raw MD5、12 字节保留。payload 为完整分区镜像，codec 0 为 raw，
//! codec 2 为 RFC 1950 zlib 流。
//!
//! header_crc32 在 header_crc 置零后覆盖整个 64 字节包头（含 package_md5），
//! package_md5 在 header_crc 与 package_md5 均置零后覆盖整包；bootloader 与
//! upgrade 不是合法 OTA 目标，这些约束必须与设备端保持同步。

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use anyhow::{bail, ensure, Context, Result};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use md5::{Digest, Md5};

use crate::f101::F101Package;
use crate::SocArchive;

/// 包头魔数 `"OTA2"`（小端读出的值）。
pub const F101_OTA_MAGIC: u32 = 0x3241_544F;
pub const F101_OTA_VERSION: u16 = 2;
pub const F101_OTA_HEADER_SIZE: usize = 64;
pub const F101_OTA_ENTRY_SIZE: usize = 64;
pub const F101_OTA_MAX_ENTRIES: usize = 64;
pub const F101_OTA_NAME_SIZE: usize = 16;
pub const F101_OTA_CODEC_RAW: u8 = 0;
/// codec 1 保留给 LZMA，设备只解码 raw 与 zlib。
pub const F101_OTA_CODEC_ZLIB: u8 = 2;

/// Bootloader 可写入的 OTA 目标；bootloader 与 upgrade 会被设备拒绝。
pub const F101_OTA_TARGETS: [&str; 4] = ["app", "script", "kv", "littlefs"];

const FARD_MAGIC: u32 = 0x4452_4146;
const FARD_VERSION: u32 = 2;
const FARD_LOAD: u32 = 0x4000_0000;
const FARD_HEADER_SIZE: usize = 0x1000;
const FARD_RECORD: usize = 0x100;
const FARD_COMMIT_RECORD: usize = 0x200;
const UFW1_MAGIC: &[u8; 4] = b"UFW1";
const UOK1_MAGIC: &[u8; 4] = b"UOK1";
/// FARD 头的 `psram_required`：S3 编码为 0，S4 为 32 MiB。
const FARD_PSRAM_FIELDS: [u32; 2] = [0, 0x0200_0000];

#[derive(Debug, Clone)]
pub struct F101OtaEntry {
    pub name: String,
    pub data: Vec<u8>,
}

impl F101OtaEntry {
    pub fn new(name: impl Into<String>, data: Vec<u8>) -> Self {
        Self { name: name.into(), data }
    }
}

#[derive(Debug, Clone)]
pub struct F101OtaLimits {
    pub stage_max: u32,
    pub partitions: BTreeMap<String, u32>,
}

impl F101OtaLimits {
    pub fn from_package(package: &F101Package) -> Result<Self> {
        let upgrade = package.partition("upgrade").context("F101 固件包缺少 upgrade 分区，无法生成 OTA 包")?;
        let stage_max = upgrade.size.checked_sub(package.erase_size()).context("F101 upgrade 分区小于 FOM2 元数据扇区")?;
        ensure!(stage_max > 0, "F101 upgrade 分区没有可用的暂存空间");
        let partitions = package.partitions().iter().map(|partition| (partition.name.clone(), partition.size)).collect();
        Ok(Self { stage_max, partitions })
    }

    fn target_size(&self, name: &str) -> Option<u32> {
        self.partitions.get(name).copied()
    }
}

#[derive(Debug, Clone)]
pub struct F101OtaPackage {
    pub bytes: Vec<u8>,
    pub package_md5: String,
    pub entries: Vec<F101OtaEntryInfo>,
}

#[derive(Debug, Clone)]
pub struct F101OtaEntryInfo {
    pub name: String,
    pub codec: u8,
    pub raw_len: u32,
    pub stored_len: u32,
    pub raw_md5: String,
}

pub fn build_f101_ota_from_package(package: &F101Package, archive: &mut SocArchive, script_only: bool, compress: bool) -> Result<F101OtaPackage> {
    let limits = F101OtaLimits::from_package(package)?;
    let mut entries = Vec::new();
    if !script_only {
        let app = package.image_bytes("app", archive).context("读取 F101 app 镜像失败")?;
        entries.push(F101OtaEntry::new("app", app));
    }
    if package.image("script").is_some() {
        let script = package.image_bytes("script", archive).context("读取 F101 script 镜像失败")?;
        entries.push(F101OtaEntry::new("script", script));
    } else if script_only {
        bail!("F101 固件包不含 script.bin：101 新固件包不打包脚本，请改用带脚本镜像的固件包");
    }
    build_f101_ota(&entries, &limits, compress)
}

pub fn build_f101_ota(entries: &[F101OtaEntry], limits: &F101OtaLimits, compress: bool) -> Result<F101OtaPackage> {
    ensure!(!entries.is_empty(), "F101 OTA 包至少需要一个分区条目");
    ensure!(entries.len() <= F101_OTA_MAX_ENTRIES, "F101 OTA 条目数 {} 超过上限 {F101_OTA_MAX_ENTRIES}", entries.len());

    let mut seen = BTreeSet::new();
    let mut table = Vec::with_capacity(entries.len() * F101_OTA_ENTRY_SIZE);
    let mut payload = Vec::new();
    let mut entries_info = Vec::with_capacity(entries.len());

    for entry in entries {
        ensure!(
            F101_OTA_TARGETS.contains(&entry.name.as_str()),
            "F101 OTA 不支持目标分区 {:?}：只接受 {}",
            entry.name,
            F101_OTA_TARGETS.join("/")
        );
        ensure!(seen.insert(entry.name.clone()), "F101 OTA 条目重复: {}", entry.name);
        ensure!(!entry.data.is_empty(), "F101 OTA 条目 {} 的数据为空", entry.name);

        let target_size = limits
            .target_size(&entry.name)
            .with_context(|| format!("F101 固件包缺少 {} 分区，无法写入该条目", entry.name))?;
        ensure!(
            entry.data.len() <= target_size as usize,
            "F101 OTA 条目 {} 的 {} 字节超出分区容量 {} 字节",
            entry.name,
            entry.data.len(),
            target_size
        );
        if entry.name == "app" {
            validate_app_image(&entry.data, target_size)?;
        }

        let raw_md5 = md5_bytes(&entry.data);
        let body = if compress {
            zlib_compress(&entry.data).with_context(|| format!("压缩 F101 OTA 条目 {} 失败", entry.name))?
        } else {
            entry.data.clone()
        };
        let offset = u32::try_from(payload.len()).context("F101 OTA payload 偏移超出 32 位")?;
        let stored_len = u32::try_from(body.len()).context("F101 OTA 条目长度超出 32 位")?;
        let raw_len = u32::try_from(entry.data.len()).context("F101 OTA 原始长度超出 32 位")?;

        let mut record = [0u8; F101_OTA_ENTRY_SIZE];
        let name = entry.name.as_bytes();
        ensure!(!name.is_empty() && name.len() < F101_OTA_NAME_SIZE, "F101 OTA 目标名长度非法: {:?}", entry.name);
        ensure!(name.iter().all(|byte| byte.is_ascii() && *byte != 0), "F101 OTA 目标名必须是 ASCII: {:?}", entry.name);
        record[..name.len()].copy_from_slice(name);
        record[16] = if compress { F101_OTA_CODEC_ZLIB } else { F101_OTA_CODEC_RAW };
        put_u32(&mut record[20..24], offset);
        put_u32(&mut record[24..28], stored_len);
        put_u32(&mut record[28..32], raw_len);
        // block_len 保留为 0：设备端不使用该字段。
        record[36..52].copy_from_slice(&raw_md5);
        table.extend_from_slice(&record);
        payload.extend_from_slice(&body);

        entries_info.push(F101OtaEntryInfo {
            name: entry.name.clone(),
            codec: record[16],
            raw_len,
            stored_len,
            raw_md5: hex(&raw_md5),
        });
    }

    let package_len = F101_OTA_HEADER_SIZE + table.len() + payload.len();
    ensure!(
        package_len <= limits.stage_max as usize,
        "F101 OTA 包 {} 字节超出 upgrade 暂存区 {} 字节",
        package_len,
        limits.stage_max
    );

    let mut header = [0u8; F101_OTA_HEADER_SIZE];
    put_u32(&mut header[0..4], F101_OTA_MAGIC);
    put_u16(&mut header[4..6], F101_OTA_VERSION);
    put_u16(&mut header[6..8], F101_OTA_HEADER_SIZE as u16);
    put_u16(&mut header[8..10], entries.len() as u16);
    put_u16(&mut header[10..12], 0);
    put_u32(&mut header[12..16], u32::try_from(package_len).context("F101 OTA 包长度超出 32 位")?);

    let mut package = Vec::with_capacity(package_len);
    package.extend_from_slice(&header);
    package.extend_from_slice(&table);
    package.extend_from_slice(&payload);

    // package_md5 覆盖除 header_crc 与 package_md5 之外的整包字节。
    let mut hasher = Md5::new();
    hasher.update(&package[..16]);
    hasher.update([0u8; 20]);
    hasher.update(&package[36..]);
    let package_md5: [u8; 16] = hasher.finalize().into();
    package[20..36].copy_from_slice(&package_md5);

    // header_crc 覆盖 header_crc 置零后的 64 字节包头（包含刚写入的 package_md5）。
    let mut header_for_crc = package[..F101_OTA_HEADER_SIZE].to_vec();
    header_for_crc[16..20].fill(0);
    let header_crc = crc32fast::hash(&header_for_crc);
    package[16..20].copy_from_slice(&header_crc.to_le_bytes());

    Ok(F101OtaPackage {
        bytes: package,
        package_md5: hex(&package_md5),
        entries: entries_info,
    })
}

/// 校验 FARD v2 app 镜像头、UFW1/UOK1 提交记录与负载 CRC。
///
/// Bootloader 在擦除 app 分区前会做同样的检查；这里提前拒绝 `--partition app=`
/// 这类把与自身记录不符的负载打进来的包。
pub fn validate_app_image(data: &[u8], partition_size: u32) -> Result<()> {
    ensure!(data.len() > FARD_HEADER_SIZE, "app.img 长度 {} 小于 FARD 头 + 1 字节", data.len());
    let magic = get_u32(&data[0..4]);
    let version = get_u32(&data[4..8]);
    let load = get_u32(&data[8..12]);
    let size = get_u32(&data[12..16]);
    let ident = get_u32(&data[16..20]);
    let psram = get_u32(&data[20..24]);
    let zero1 = get_u32(&data[24..28]);
    let zero2 = get_u32(&data[28..32]);
    ensure!(magic == FARD_MAGIC, "app.img 不是 FARD 镜像 (magic=0x{magic:08X})");
    ensure!(version == FARD_VERSION, "app.img 的 FARD 版本 {version} 不受支持 (期望 {FARD_VERSION})");
    ensure!(load == FARD_LOAD, "app.img 的装载地址 0x{load:08X} != 0x{FARD_LOAD:08X}");
    ensure!(ident == 0 && zero1 == 0 && zero2 == 0, "app.img 的 FARD 头保留字段非 0");
    ensure!(FARD_PSRAM_FIELDS.contains(&psram), "app.img 的 PSRAM 字段 0x{psram:08X} 不是 F101S3/F101S4 的有效值");
    ensure!(
        data.len() == FARD_HEADER_SIZE + size as usize,
        "app.img 长度 {} 与 FARD 头的载荷 {} 不一致",
        data.len(),
        size
    );
    let payload_max = partition_size.checked_sub(FARD_HEADER_SIZE as u32).context("F101 app 分区容量小于 FARD 头")?;
    ensure!(size <= payload_max, "app.img 载荷 {size} 字节超出 app 分区可用容量 {payload_max} 字节");

    ensure!(data.len() >= FARD_COMMIT_RECORD + 4, "app.img 缺少 UFW1/UOK1 提交记录区域");
    ensure!(&data[FARD_RECORD..FARD_RECORD + 4] == UFW1_MAGIC, "app.img 缺少 UFW1 提交记录，请重新构建 app.img");
    let record_size = get_u32(&data[FARD_RECORD + 4..FARD_RECORD + 8]);
    let record_crc = get_u32(&data[FARD_RECORD + 8..FARD_RECORD + 12]);
    ensure!(record_size == size, "app.img 的 UFW1 记录长度 {record_size} 与 FARD 载荷 {size} 不一致");
    ensure!(
        &data[FARD_COMMIT_RECORD..FARD_COMMIT_RECORD + 4] == UOK1_MAGIC,
        "app.img 缺少 UOK1 提交标记，请重新构建 app.img"
    );
    let payload_crc = crc32fast::hash(&data[FARD_HEADER_SIZE..]);
    ensure!(
        record_crc == payload_crc,
        "app.img 的 UFW1 负载 CRC 与记录不符 (记录 0x{record_crc:08X}, 实际 0x{payload_crc:08X})"
    );

    let mut header_crc_input = Vec::with_capacity(32 + 12);
    header_crc_input.extend_from_slice(&data[..32]);
    header_crc_input.extend_from_slice(&data[FARD_RECORD..FARD_RECORD + 12]);
    let header_crc = crc32fast::hash(&header_crc_input);
    let record_header_crc = get_u32(&data[FARD_RECORD + 12..FARD_RECORD + 16]);
    ensure!(
        record_header_crc == header_crc,
        "app.img 的 UFW1 头 CRC 与记录不符 (记录 0x{record_header_crc:08X}, 实际 0x{header_crc:08X})"
    );
    Ok(())
}

fn zlib_compress(data: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(9));
    encoder.write_all(data)?;
    Ok(encoder.finish()?)
}

fn md5_bytes(data: &[u8]) -> [u8; 16] {
    Md5::digest(data).into()
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn get_u32(data: &[u8]) -> u32 {
    u32::from_le_bytes(data[..4].try_into().expect("4 bytes"))
}

fn put_u32(target: &mut [u8], value: u32) {
    target[..4].copy_from_slice(&value.to_le_bytes());
}

fn put_u16(target: &mut [u8], value: u16) {
    target[..2].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> F101OtaLimits {
        let mut partitions = BTreeMap::new();
        partitions.insert("app".to_string(), 0x38_0000);
        partitions.insert("script".to_string(), 0x38_0000);
        F101OtaLimits { stage_max: 0x4F_F000, partitions }
    }

    fn app_image(payload_len: usize) -> Vec<u8> {
        let payload: Vec<u8> = (0..payload_len).map(|index| (index * 37 + 11) as u8).collect();
        let mut image = vec![0xFFu8; FARD_HEADER_SIZE];
        put_u32(&mut image[0..4], FARD_MAGIC);
        put_u32(&mut image[4..8], FARD_VERSION);
        put_u32(&mut image[8..12], FARD_LOAD);
        put_u32(&mut image[12..16], payload.len() as u32);
        put_u32(&mut image[16..20], 0);
        put_u32(&mut image[20..24], 0);
        put_u32(&mut image[24..28], 0);
        put_u32(&mut image[28..32], 0);
        image.extend_from_slice(&payload);
        let record = [UFW1_MAGIC.as_slice(), &(payload.len() as u32).to_le_bytes(), &crc32fast::hash(&payload).to_le_bytes()].concat();
        image[FARD_RECORD..FARD_RECORD + 12].copy_from_slice(&record);
        let mut header_crc_input = Vec::new();
        header_crc_input.extend_from_slice(&image[..32]);
        header_crc_input.extend_from_slice(&record);
        image[FARD_RECORD + 12..FARD_RECORD + 16].copy_from_slice(&crc32fast::hash(&header_crc_input).to_le_bytes());
        image[FARD_COMMIT_RECORD..FARD_COMMIT_RECORD + 4].copy_from_slice(UOK1_MAGIC);
        image
    }

    fn verify_package(package: &[u8]) -> (u32, u16, usize, u32, u32, [u8; 16]) {
        let magic = get_u32(&package[0..4]);
        let version = u16::from_le_bytes(package[4..6].try_into().unwrap());
        let header_size = u16::from_le_bytes(package[6..8].try_into().unwrap());
        let count = u16::from_le_bytes(package[8..10].try_into().unwrap()) as usize;
        let package_len = get_u32(&package[12..16]);
        let header_crc = get_u32(&package[16..20]);
        let mut md5 = [0u8; 16];
        md5.copy_from_slice(&package[20..36]);
        assert_eq!(header_size, F101_OTA_HEADER_SIZE as u16);
        assert_eq!(package_len as usize, package.len());
        let mut crc_input = package[..F101_OTA_HEADER_SIZE].to_vec();
        crc_input[16..20].fill(0);
        assert_eq!(crc32fast::hash(&crc_input), header_crc, "header crc");
        let mut hasher = Md5::new();
        hasher.update(&package[..16]);
        hasher.update([0u8; 20]);
        hasher.update(&package[36..]);
        let digest: [u8; 16] = hasher.finalize().into();
        assert_eq!(digest, md5, "package md5");
        (magic, version, count, package_len, header_crc, md5)
    }

    #[test]
    fn builds_compressed_package_with_expected_layout() {
        let app = app_image(0x2000);
        let script = b"script-luadb".to_vec();
        let result = build_f101_ota(&[F101OtaEntry::new("app", app.clone()), F101OtaEntry::new("script", script.clone())], &limits(), true).unwrap();
        let (magic, version, count, package_len, _, md5) = verify_package(&result.bytes);
        assert_eq!(magic, F101_OTA_MAGIC);
        assert_eq!(version, F101_OTA_VERSION);
        assert_eq!(count, 2);
        assert_eq!(package_len as usize, result.bytes.len());
        assert_eq!(hex(&md5), result.package_md5);

        let payload_base = F101_OTA_HEADER_SIZE + count * F101_OTA_ENTRY_SIZE;
        for (index, (name, raw)) in [("app", &app), ("script", &script)].iter().enumerate() {
            let entry = &result.bytes[F101_OTA_HEADER_SIZE + index * F101_OTA_ENTRY_SIZE..F101_OTA_HEADER_SIZE + (index + 1) * F101_OTA_ENTRY_SIZE];
            assert_eq!(&entry[..name.len()], name.as_bytes());
            assert_eq!(entry[16], F101_OTA_CODEC_ZLIB);
            let offset = get_u32(&entry[20..24]) as usize;
            let stored_len = get_u32(&entry[24..28]) as usize;
            let raw_len = get_u32(&entry[28..32]) as usize;
            assert_eq!(raw_len, raw.len());
            let body = &result.bytes[payload_base + offset..payload_base + offset + stored_len];
            let mut out = Vec::new();
            std::io::Read::read_to_end(&mut flate2::read::ZlibDecoder::new(body), &mut out).unwrap();
            assert_eq!(out.as_slice(), raw.as_slice());
            assert_eq!(entry[36..52], md5_bytes(raw));
        }
        assert_eq!(result.entries.len(), 2);
    }

    #[test]
    fn raw_mode_keeps_bytes_and_marks_codec_raw() {
        let script = b"raw-script".to_vec();
        let result = build_f101_ota(&[F101OtaEntry::new("script", script.clone())], &limits(), false).unwrap();
        let entry = &result.bytes[F101_OTA_HEADER_SIZE..F101_OTA_HEADER_SIZE + F101_OTA_ENTRY_SIZE];
        assert_eq!(entry[16], F101_OTA_CODEC_RAW);
        let payload_base = F101_OTA_HEADER_SIZE + F101_OTA_ENTRY_SIZE;
        assert_eq!(&result.bytes[payload_base..], &script[..]);
    }

    #[test]
    fn rejects_invalid_app_record() {
        let mut app = app_image(0x1000);
        app[FARD_RECORD + 8] ^= 0xFF;
        let err = build_f101_ota(&[F101OtaEntry::new("app", app)], &limits(), true).unwrap_err().to_string();
        assert!(err.contains("UFW1 负载 CRC"), "{err}");
    }

    #[test]
    fn rejects_bootloader_target() {
        let err = build_f101_ota(&[F101OtaEntry::new("bootloader", vec![1, 2, 3])], &limits(), true).unwrap_err().to_string();
        assert!(err.contains("不支持目标分区"), "{err}");
    }

    #[test]
    fn rejects_package_over_stage_limit() {
        let mut limits = limits();
        limits.stage_max = 100;
        let script = vec![0u8; 256];
        let err = build_f101_ota(&[F101OtaEntry::new("script", script)], &limits, false).unwrap_err().to_string();
        assert!(err.contains("暂存区"), "{err}");
    }

    #[test]
    fn rejects_duplicate_and_empty_entries() {
        let app = app_image(0x100);
        let err = build_f101_ota(&[F101OtaEntry::new("app", app.clone()), F101OtaEntry::new("app", app)], &limits(), true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("重复"), "{err}");
        let err = build_f101_ota(&[F101OtaEntry::new("script", Vec::new())], &limits(), true).unwrap_err().to_string();
        assert!(err.contains("为空"), "{err}");
    }

    fn refresh_header_crc(image: &mut [u8]) {
        let mut input = Vec::with_capacity(44);
        input.extend_from_slice(&image[..32]);
        input.extend_from_slice(&image[FARD_RECORD..FARD_RECORD + 12]);
        let crc = crc32fast::hash(&input);
        image[FARD_RECORD + 12..FARD_RECORD + 16].copy_from_slice(&crc.to_le_bytes());
    }

    fn all_target_limits() -> F101OtaLimits {
        let mut partitions = BTreeMap::new();
        for (name, size) in [("app", 0x38_0000u32), ("script", 0x1000), ("kv", 0x100), ("littlefs", 0x100)] {
            partitions.insert(name.to_string(), size);
        }
        F101OtaLimits { stage_max: 0x4F_F000, partitions }
    }

    #[test]
    fn rejects_empty_entries_and_invalid_target_names() {
        let err = build_f101_ota(&[], &all_target_limits(), true).unwrap_err().to_string();
        assert!(err.contains("至少需要一个分区条目"), "{err}");
        for name in ["res", "upgrade", "bootloader", "abcdefghijklmnop", "a/b", "a b"] {
            let err = build_f101_ota(&[F101OtaEntry::new(name, vec![1])], &all_target_limits(), true).unwrap_err().to_string();
            assert!(err.contains("不支持目标分区"), "{name}: {err}");
        }
    }

    #[test]
    fn accepts_all_targets() {
        let entries = vec![
            F101OtaEntry::new("app", app_image(0x100)),
            F101OtaEntry::new("script", b"script".to_vec()),
            F101OtaEntry::new("kv", b"kv".to_vec()),
            F101OtaEntry::new("littlefs", b"fs".to_vec()),
        ];
        let result = build_f101_ota(&entries, &all_target_limits(), true).unwrap();
        assert_eq!(result.entries.len(), 4);
        verify_package(&result.bytes);
    }

    #[test]
    fn enforces_partition_and_stage_boundaries() {
        let mut partitions = BTreeMap::new();
        partitions.insert("script".to_string(), 64u32);
        let mut limits = F101OtaLimits { stage_max: 4096, partitions };
        let ok = build_f101_ota(&[F101OtaEntry::new("script", vec![0u8; 64])], &limits, false).unwrap();
        assert_eq!(ok.entries[0].raw_len, 64);
        let err = build_f101_ota(&[F101OtaEntry::new("script", vec![0u8; 65])], &limits, false).unwrap_err().to_string();
        assert!(err.contains("超出分区容量"), "{err}");
        let err = build_f101_ota(&[F101OtaEntry::new("kv", vec![1])], &limits, false).unwrap_err().to_string();
        assert!(err.contains("缺少 kv 分区"), "{err}");

        let script = vec![0u8; 100];
        let exact = F101_OTA_HEADER_SIZE + F101_OTA_ENTRY_SIZE + script.len();
        limits.partitions.insert("script".to_string(), 0x1000);
        limits.stage_max = exact as u32;
        let result = build_f101_ota(&[F101OtaEntry::new("script", script.clone())], &limits, false).unwrap();
        assert_eq!(result.bytes.len(), exact);
        limits.stage_max = (exact - 1) as u32;
        let err = build_f101_ota(&[F101OtaEntry::new("script", script)], &limits, false).unwrap_err().to_string();
        assert!(err.contains("暂存区"), "{err}");
    }

    #[test]
    fn app_validation_rejects_invalid_header_fields() {
        let cases: [(usize, u32, &str); 7] = [
            (0, 0, "不是 FARD 镜像"),
            (4, 3, "FARD 版本"),
            (8, 0x4000_0001, "装载地址"),
            (16, 1, "保留字段"),
            (24, 1, "保留字段"),
            (28, 1, "保留字段"),
            (20, 0x0100_0000, "PSRAM 字段"),
        ];
        for (offset, value, expected) in cases {
            let mut image = app_image(0x100);
            put_u32(&mut image[offset..offset + 4], value);
            refresh_header_crc(&mut image);
            let err = validate_app_image(&image, 0x38_0000).unwrap_err().to_string();
            assert!(err.contains(expected), "offset {offset}: {err}");
        }
        let mut s4 = app_image(0x100);
        put_u32(&mut s4[20..24], 0x0200_0000);
        refresh_header_crc(&mut s4);
        validate_app_image(&s4, 0x38_0000).unwrap();
    }

    #[test]
    fn app_validation_rejects_length_and_record_errors() {
        let base = app_image(0x100);
        let err = validate_app_image(&base[..FARD_HEADER_SIZE], 0x38_0000).unwrap_err().to_string();
        assert!(err.contains("小于 FARD 头 + 1 字节"), "{err}");
        let err = validate_app_image(&base[..0x100], 0x38_0000).unwrap_err().to_string();
        assert!(err.contains("小于 FARD 头 + 1 字节"), "{err}");
        let mut short = base.clone();
        short.pop();
        let err = validate_app_image(&short, 0x38_0000).unwrap_err().to_string();
        assert!(err.contains("长度"), "{err}");
        let mut long = base.clone();
        long.push(0);
        let err = validate_app_image(&long, 0x38_0000).unwrap_err().to_string();
        assert!(err.contains("长度"), "{err}");
        let mut no_ufw = base.clone();
        no_ufw[FARD_RECORD] = b'X';
        let err = validate_app_image(&no_ufw, 0x38_0000).unwrap_err().to_string();
        assert!(err.contains("UFW1"), "{err}");
        let mut no_uok = base.clone();
        no_uok[FARD_COMMIT_RECORD] = b'X';
        let err = validate_app_image(&no_uok, 0x38_0000).unwrap_err().to_string();
        assert!(err.contains("UOK1"), "{err}");
        let mut size = base.clone();
        put_u32(&mut size[FARD_RECORD + 4..FARD_RECORD + 8], 0x101);
        let err = validate_app_image(&size, 0x38_0000).unwrap_err().to_string();
        assert!(err.contains("UFW1 记录长度"), "{err}");
        let mut header = base.clone();
        header[FARD_RECORD + 12] ^= 0xFF;
        let err = validate_app_image(&header, 0x38_0000).unwrap_err().to_string();
        assert!(err.contains("UFW1 头 CRC"), "{err}");
        let mut payload = base.clone();
        payload[FARD_HEADER_SIZE] ^= 0xFF;
        let err = validate_app_image(&payload, 0x38_0000).unwrap_err().to_string();
        assert!(err.contains("UFW1 负载 CRC"), "{err}");
        let mut crc = base;
        crc[FARD_RECORD + 8] ^= 0xFF;
        let err = validate_app_image(&crc, 0x38_0000).unwrap_err().to_string();
        assert!(err.contains("UFW1 负载 CRC"), "{err}");
    }

    #[test]
    fn app_validation_enforces_partition_boundaries() {
        let max_payload = 0x38_0000usize - FARD_HEADER_SIZE;
        let at_limit = app_image(max_payload);
        validate_app_image(&at_limit, 0x38_0000).unwrap();
        let over = app_image(max_payload + 1);
        let err = validate_app_image(&over, 0x38_0000).unwrap_err().to_string();
        assert!(err.contains("超出 app 分区可用容量"), "{err}");
        let empty = app_image(0);
        let err = validate_app_image(&empty, 0x38_0000).unwrap_err().to_string();
        assert!(err.contains("小于 FARD 头 + 1 字节"), "{err}");
        let err = validate_app_image(&app_image(0x10), FARD_HEADER_SIZE as u32 - 1).unwrap_err().to_string();
        assert!(err.contains("小于 FARD 头"), "{err}");
    }
}
