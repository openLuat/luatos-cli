use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use luatos_soc::{ChipFamily, SocArchive};
use serde::Deserialize;

use super::SECTOR_SIZE;

const BOOTLOADER: &str = "bootloader";
const PARTITION_TABLE: &str = "partition_table";
const APP: &str = "app";
const SCRIPT: &str = "script";

#[derive(Deserialize)]
struct Manifest {
    rom: ManifestRom,
    download: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct ManifestRom {
    fs: BTreeMap<String, ManifestRegion>,
}

#[derive(Deserialize)]
struct ManifestRegion {
    name: Option<String>,
    offset: String,
    size: usize,
}

struct Partition {
    label: String,
    kind: u8,
    subtype: u8,
    offset: u32,
    size: u32,
    flags: u32,
}

pub(super) struct Region {
    pub(super) name: String,
    pub(super) offset: u32,
    pub(super) data: Vec<u8>,
}

pub(super) struct Layout {
    pub(super) family: ChipFamily,
    manifest: Manifest,
    table: Region,
    partitions: Vec<Partition>,
}

impl Layout {
    pub(super) fn read(archive: &mut SocArchive) -> Result<Self> {
        let info = archive.info();
        let family = info.family();
        ensure!(family.is_esp32(), "SOC 芯片 {} 不支持 ESP32 ROM 烧录", info.chip.chip_type);
        let app_file = info.rom.file.clone();
        let script_file = info.script.file.clone();
        let manifest: Manifest = serde_json::from_slice(&archive.read("info.json")?).context("解析 ESP32 下载清单失败")?;
        let table = manifest.read_region(archive, PARTITION_TABLE)?;
        ensure!(
            table.offset >= SECTOR_SIZE && table.offset.is_multiple_of(SECTOR_SIZE),
            "ESP32 分区表偏移无效：0x{:x}",
            table.offset
        );
        let partitions = parse_partitions(&table.data, table.offset)?;
        let layout = Self {
            family,
            manifest,
            table,
            partitions,
        };
        ensure!(layout.manifest.filename(APP)? == app_file, "ESP32 应用镜像名称与 rom.app_file 不一致");
        ensure!(layout.manifest.filename(SCRIPT)? == script_file, "ESP32 脚本镜像名称与 script.file 不一致");
        layout.script_partition()?;
        Ok(layout)
    }

    pub(super) fn script_partition(&self) -> Result<(u32, usize)> {
        let offset = self.manifest.offset(SCRIPT)?;
        let partition = self
            .partitions
            .iter()
            .find(|p| p.label == SCRIPT && p.kind == 0x5a && p.subtype == 0x5a)
            .context("ESP32 分区表缺少 LuatDB 脚本分区")?;
        ensure!(partition.offset == offset, "ESP32 脚本偏移与分区表不一致");
        ensure!(partition.flags & 1 == 0, "ESP32 不支持下载到加密脚本分区");
        Ok((offset, partition.size as usize))
    }

    pub(super) fn script_region(&self, data: &[u8]) -> Result<Region> {
        let (offset, capacity) = self.script_partition()?;
        ensure!(!data.is_empty(), "ESP32 脚本镜像为空");
        crate::ensure_image_fits(data.len(), capacity as u64, SECTOR_SIZE as usize)?;
        Ok(Region {
            name: SCRIPT.to_owned(),
            offset,
            data: data.to_vec(),
        })
    }

    pub(super) fn full_regions(self, archive: &mut SocArchive, overlay: Option<&[u8]>) -> Result<(u32, Vec<Region>)> {
        let bootloader = self.manifest.read_region(archive, BOOTLOADER)?;
        ensure!(bootloader.offset == 0, "ESP32 bootloader 偏移必须是 0x0");
        let flash_size = bootloader_flash_size(&bootloader.data, self.family)?;
        ensure!(bootloader.data.len() <= self.table.offset as usize, "ESP32 bootloader 与分区表重叠");
        ensure!(
            self.partitions.iter().all(|p| p.offset + p.size <= flash_size),
            "ESP32 分区表超出 bootloader 声明的 Flash 容量"
        );

        let mut regions = vec![bootloader];
        for (role, region) in &self.manifest.rom.fs {
            if region.name.is_none() || role == BOOTLOADER || role == PARTITION_TABLE {
                continue;
            }
            if let (SCRIPT, Some(data)) = (role.as_str(), overlay) {
                regions.push(self.script_region(data)?);
                continue;
            }
            let region = self.manifest.read_region(archive, role)?;
            let partition = self
                .partitions
                .iter()
                .find(|p| p.offset == region.offset)
                .with_context(|| format!("ESP32 镜像 {role} 未从任一分区首地址开始"))?;
            ensure!(partition.flags & 1 == 0, "ESP32 不支持下载到加密分区 {}", partition.label);
            if role == APP {
                ensure!(partition.kind == 0, "ESP32 应用镜像偏移与应用分区不一致");
                check_image_header(&region.data, APP, self.family)?;
            }
            crate::ensure_image_fits(region.data.len(), partition.size.into(), SECTOR_SIZE as usize).with_context(|| format!("ESP32 镜像 {role} 超出分区容量"))?;
            regions.push(region);
        }
        regions.push(self.table);
        regions.sort_by_key(|r| r.offset);
        for pair in regions.windows(2) {
            let write_len = pair[0].data.len().div_ceil(SECTOR_SIZE as usize) * SECTOR_SIZE as usize;
            ensure!(
                pair[0].offset as usize + write_len <= pair[1].offset as usize,
                "ESP32 镜像 {} 与 {} 重叠",
                pair[0].name,
                pair[1].name
            );
        }
        Ok((flash_size, regions))
    }

    pub(super) fn flash_size(&self, archive: &mut SocArchive) -> Result<u32> {
        let bootloader = self.manifest.read_region(archive, BOOTLOADER)?;
        let size = bootloader_flash_size(&bootloader.data, self.family)?;
        ensure!(self.partitions.iter().all(|p| p.offset + p.size <= size), "ESP32 分区表超出 bootloader 声明的 Flash 容量");
        Ok(size)
    }

    pub(super) fn table(&self) -> &Region {
        &self.table
    }
}

impl Manifest {
    fn filename(&self, role: &str) -> Result<&str> {
        self.rom
            .fs
            .get(role)
            .and_then(|r| r.name.as_deref())
            .filter(|name| !name.is_empty())
            .with_context(|| format!("ESP32 SOC 缺少 rom.fs.{role}.name"))
    }

    fn offset(&self, role: &str) -> Result<u32> {
        let region = self.rom.fs.get(role).with_context(|| format!("ESP32 SOC 缺少 rom.fs.{role}"))?;
        let offset = parse_offset(&region.offset)?;
        let key = format!("{role}_offset");
        if let Some(value) = self.download.get(&key) {
            let value = value.as_str().with_context(|| format!("ESP32 download.{key} 必须是十六进制字符串"))?;
            ensure!(parse_offset(value)? == offset, "ESP32 download.{key} 与 rom.fs.{role}.offset 不一致");
        }
        Ok(offset)
    }

    fn read_region(&self, archive: &mut SocArchive, role: &str) -> Result<Region> {
        let filename = self.filename(role)?;
        let offset = self.offset(role)?;
        let data = archive.read(filename)?;
        ensure!(!data.is_empty() && data.len() == self.rom.fs[role].size, "ESP32 镜像 {filename} 长度与 SOC 元数据不一致");
        Ok(Region {
            name: role.to_owned(),
            offset,
            data,
        })
    }
}

fn parse_offset(text: &str) -> Result<u32> {
    let text = text.trim();
    let hex = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")).unwrap_or(text);
    u32::from_str_radix(hex, 16).with_context(|| format!("ESP32 偏移无效：{text}"))
}

pub(super) fn verify_chip_revision(family: ChipFamily, regions: &[Region], major: u32, minor: u32) -> Result<()> {
    let revision = 100 * major + minor;
    let legacy_revision = if family == ChipFamily::Esp32c3 { minor } else { major };
    for region in regions.iter().filter(|region| matches!(region.name.as_str(), BOOTLOADER | APP)) {
        let legacy_min = u32::from(region.data[14]);
        let min = u32::from(u16::from_le_bytes(region.data[15..17].try_into().unwrap()));
        let max = u32::from(u16::from_le_bytes(region.data[17..19].try_into().unwrap()));
        // Legacy IDF headers use the minimum minor revision on C3 and major revision on S3.
        let matches_revision = if max == 0 || (max == u32::from(u16::MAX) && min == 0 && legacy_min != 0) {
            legacy_revision >= legacy_min
        } else {
            (min..=max).contains(&revision)
        };
        ensure!(matches_revision, "ESP32 芯片修订版 v{major}.{minor} 与 {} 镜像不兼容", region.name);
    }
    Ok(())
}

fn check_image_header(data: &[u8], role: &str, family: ChipFamily) -> Result<()> {
    let chip_id: u16 = match family {
        ChipFamily::Esp32c3 => 5,
        ChipFamily::Esp32s3 => 9,
        _ => anyhow::bail!("不支持 ESP32 ROM 烧录的芯片 {family}"),
    };
    ensure!(
        data.len() >= 24 && data[0] == 0xe9 && data[12..14] == chip_id.to_le_bytes(),
        "{family} {role} 镜像头或芯片 ID 无效"
    );
    Ok(())
}

fn bootloader_flash_size(data: &[u8], family: ChipFamily) -> Result<u32> {
    check_image_header(data, BOOTLOADER, family)?;
    let size_code = data[3] >> 4;
    ensure!(size_code <= 4, "ESP32 bootloader 声明的 Flash 容量不受支持");
    Ok((1024 * 1024) << size_code)
}

fn parse_partitions(data: &[u8], table_offset: u32) -> Result<Vec<Partition>> {
    const ENTRY_SIZE: usize = 32;
    ensure!(
        (ENTRY_SIZE..=SECTOR_SIZE as usize).contains(&data.len()) && data.len().is_multiple_of(ENTRY_SIZE),
        "ESP32 分区表长度无效"
    );
    let first_partition = table_offset.checked_add(SECTOR_SIZE).context("ESP32 分区表偏移溢出")?;
    let mut partitions = Vec::<Partition>::new();
    let mut checked_md5 = false;
    for (index, raw) in data.as_chunks::<ENTRY_SIZE>().0.iter().enumerate() {
        if *raw == [0xff; ENTRY_SIZE] {
            ensure!(!partitions.is_empty(), "ESP32 分区表为空");
            return Ok(partitions);
        }
        ensure!(!checked_md5, "ESP32 分区表 MD5 后缺少结束标记");
        if raw[..2] == [0xeb, 0xeb] {
            ensure!(raw[16..] == crate::md5_bytes(&data[..index * ENTRY_SIZE]), "ESP32 分区表 MD5 校验失败");
            checked_md5 = true;
            continue;
        }
        ensure!(raw[..2] == [0xaa, 0x50], "ESP32 分区表记录标记无效");
        let read_word = |start| u32::from_le_bytes(raw[start..start + 4].try_into().unwrap());
        let offset = read_word(4);
        let size = read_word(8);
        let end = offset.checked_add(size).context("ESP32 分区地址溢出")?;
        ensure!(
            offset >= first_partition && size > 0 && offset.is_multiple_of(SECTOR_SIZE) && size.is_multiple_of(SECTOR_SIZE),
            "ESP32 分区地址或大小无效"
        );
        let label = raw[12..28].split(|&byte| byte == 0).next().unwrap();
        let label = std::str::from_utf8(label).context("ESP32 分区名无效")?.to_owned();
        ensure!(
            !label.is_empty() && partitions.iter().all(|p| label != p.label && (end <= p.offset || offset >= p.offset + p.size)),
            "ESP32 分区名重复或地址重叠：{label}"
        );
        partitions.push(Partition {
            label,
            kind: raw[2],
            subtype: raw[3],
            offset,
            size,
            flags: read_word(28),
        });
    }
    anyhow::bail!("ESP32 分区表缺少结束标记")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_revision_ranges_and_legacy_minor_are_checked() {
        let mut region = Region {
            name: APP.into(),
            offset: 0x10000,
            data: vec![0; 24],
        };
        region.data[15..17].copy_from_slice(&3u16.to_le_bytes());
        region.data[17..19].copy_from_slice(&99u16.to_le_bytes());
        let mut regions = [region];
        assert!(verify_chip_revision(ChipFamily::Esp32c3, &regions, 0, 2).is_err());
        assert!(verify_chip_revision(ChipFamily::Esp32c3, &regions, 0, 3).is_ok());
        assert!(verify_chip_revision(ChipFamily::Esp32c3, &regions, 1, 0).is_err());

        regions[0].data[14] = 3;
        regions[0].data[15..19].fill(0);
        assert!(verify_chip_revision(ChipFamily::Esp32c3, &regions, 1, 2).is_err());
        assert!(verify_chip_revision(ChipFamily::Esp32c3, &regions, 1, 3).is_ok());
        assert!(verify_chip_revision(ChipFamily::Esp32s3, &regions, 2, 3).is_err());
        assert!(verify_chip_revision(ChipFamily::Esp32s3, &regions, 3, 0).is_ok());
    }
    use std::io::Write;

    fn partition(kind: u8, subtype: u8, name: &str, offset: u32, size: u32) -> [u8; 32] {
        let mut entry = [0; 32];
        entry[..4].copy_from_slice(&[0xaa, 0x50, kind, subtype]);
        entry[4..8].copy_from_slice(&offset.to_le_bytes());
        entry[8..12].copy_from_slice(&size.to_le_bytes());
        entry[12..12 + name.len()].copy_from_slice(name.as_bytes());
        entry
    }

    fn raw_table(script_offset: u32, script_size: u32) -> Vec<u8> {
        let app = partition(0, 0, "factory", 0x10000, script_offset - 0x10000);
        let script = partition(0x5a, 0x5a, "script", script_offset, script_size);
        let mut table = [app, script].concat();
        let digest = crate::md5_bytes(&table);
        table.extend([0xeb, 0xeb]);
        table.extend([0xff; 14]);
        table.extend(digest);
        table.resize(0xc00, 0xff);
        table
    }

    fn sample_soc(directory: &std::path::Path, family: ChipFamily, chip_id: u8, script_offset: u32, table_script_offset: u32) -> String {
        let path = directory.join(format!("{family}.soc"));
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        let mut image = [0; 24];
        image[0] = 0xe9;
        let is_s3 = family == ChipFamily::Esp32s3;
        image[3] = if is_s3 { 0x40 } else { 0x20 };
        image[12] = chip_id;
        let script = b"sample script bytes";
        let table = raw_table(table_script_offset, if is_s3 { 0x200000 } else { 0x100000 });
        let script_addr = format!("0x{script_offset:x}");
        let info = serde_json::json!({
            "chip": {"type": family.name()},
            "rom": {"app_file": "luatos.bin", "fs": {
                "bootloader": {"name": "bootloader.bin", "offset": "0x0", "size": image.len()},
                "partition_table": {"name": "partition-table.bin", "offset": "0x8000", "size": table.len()},
                "app": {"name": "luatos.bin", "offset": "0x10000", "size": image.len()},
                "script": {"name": "script.bin", "offset": script_addr, "size": script.len(), "type": "luadb"},
                "filesystem": {"offset": if is_s3 { "0xc10000" } else { "0x300000" }, "size": if is_s3 { 0x3e0000 } else { 0xf0000 }, "type": "spiffs"}
            }},
            "script": {"file": "script.bin", "lua": "5.3", "bitw": 32, "use-luac": "true", "use-debug": "true"},
            "download": {"bootloader_offset": "0x0", "partition_table_offset": "0x8000", "app_offset": "0x10000", "script_offset": script_addr}
        });
        for (name, data) in [
            ("info.json", serde_json::to_vec(&info).unwrap().as_slice()),
            ("bootloader.bin", &image),
            ("partition-table.bin", &table),
            ("luatos.bin", &image),
            ("script.bin", script),
        ] {
            archive.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            archive.write_all(data).unwrap();
        }
        archive.finish().unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn collects_only_packaged_images_and_validates_overlay_against_real_partition_size() {
        let directory = tempfile::tempdir().unwrap();
        let mut archive = SocArchive::open(&sample_soc(directory.path(), ChipFamily::Esp32c3, 5, 0x200000, 0x200000)).unwrap();
        let layout = Layout::read(&mut archive).unwrap();
        assert_eq!(layout.script_partition().unwrap(), (0x200000, 0x100000));
        assert!(layout.script_region(&vec![0u8; 0x100001]).is_err());
        let overlay = vec![0x5a; 0x1000];
        let (flash_size, regions) = layout.full_regions(&mut archive, Some(&overlay)).unwrap();
        assert_eq!(flash_size, 4 * 1024 * 1024);
        assert_eq!(regions.iter().map(|r| r.offset).collect::<Vec<_>>(), [0, 0x8000, 0x10000, 0x200000]);
        assert_eq!(regions[3].data, overlay);
    }

    #[test]
    fn s3_manifest_uses_its_partition_table_and_rejects_c3_images() {
        let directory = tempfile::tempdir().unwrap();
        let soc = sample_soc(directory.path(), ChipFamily::Esp32s3, 9, 0xa10000, 0xa10000);
        let mut archive = SocArchive::open(&soc).unwrap();
        let layout = Layout::read(&mut archive).unwrap();
        assert_eq!(layout.script_partition().unwrap(), (0xa10000, 0x200000));
        let (flash_size, regions) = layout.full_regions(&mut archive, None).unwrap();
        assert_eq!(flash_size, 16 * 1024 * 1024);
        assert_eq!(regions.iter().map(|r| r.offset).collect::<Vec<_>>(), [0, 0x8000, 0x10000, 0xa10000]);

        let soc = sample_soc(directory.path(), ChipFamily::Esp32s3, 5, 0xa10000, 0xa10000);
        let mut archive = SocArchive::open(&soc).unwrap();
        let layout = Layout::read(&mut archive).unwrap();
        assert!(layout.flash_size(&mut archive).unwrap_err().to_string().contains("芯片 ID"));
    }

    #[test]
    fn corrupt_partition_table_or_conflicting_script_address_rejected() {
        let mut table = raw_table(0x200000, 0x100000);
        table[12] ^= 0x01;
        assert!(parse_partitions(&table, 0x8000).err().unwrap().to_string().contains("MD5"));

        let directory = tempfile::tempdir().unwrap();
        let mut archive = SocArchive::open(&sample_soc(directory.path(), ChipFamily::Esp32c3, 5, 0x200000, 0x210000)).unwrap();
        let err = Layout::read(&mut archive).err().unwrap();
        assert!(err.to_string().contains("脚本偏移"), "{err}");
    }
}
