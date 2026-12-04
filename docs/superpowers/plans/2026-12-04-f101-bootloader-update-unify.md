# F101 S3/S4 统一刷机与 Bootloader 双通道更新 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让 F101S3/S4 走同一份刷机逻辑，握手后全量比对 `PARTINFO`，检测到需要更新 Bootloader 时先走 UART 维护写、失败再探测/进入 FEL 后刷写。

**Architecture:** 新增 `crates/luatos-flash/src/f101/bootloader.rs` 承载「判定（`assess`）/失败分类（`classify`）/更新编排（`update`）」；`uart.rs` 新增 `write_bootloader_maintenance` 与主机侧拒绝错误类型 `HostRejected`；`workflow.rs` 的 `Session` 在握手后调用 `assess`，需要更新时调用 `update`，并删除全部 S4 分支；CLI 增加 `--update-bootloader` 授权开关。

**Tech Stack:** Rust 2021、`anyhow`、`serde`、`clap`、`zip`/`tempfile`（测试夹具）、`cargo test` / `cargo clippy`。

设计规格：`docs/superpowers/specs/2026-12-04-f101-bootloader-update-unify-design.md`。

---

## 前提与约定

- 101 分区表（2026-12-04 起六段）：`bootloader 0x000000/0x020000`、`app 0x020000/0x380000`、`script 0x3A0000/0x380000`、`upgrade 0x720000/0x500000`、`littlefs 0xC20000/0x3D0000`、`kv 0xFF0000/0x010000`。没有 `reserved`/`res`。
- 加载器 `PARTINFO` 顺序固定：app(0)、script(1)、kv(2)、littlefs(3)、bootloader(4)、upgrade(5)。新加载器只有这 6 项。
- 协议常量（`uart.rs`）：`CMD_MAINTAIN = 0x11`、`CAP_MAINTENANCE = 1 << 7`、`PARTITION_FLAG_MAINTENANCE = 1 << 4`、`PARTITION_BOOTLOADER = 4`。
- 每个任务结束都要 `cargo test` 通过并提交。命令统一在仓库根目录 `D:\github\luatos-cli` 执行。

## 文件结构

| 文件 | 职责 | 动作 |
| --- | --- | --- |
| `crates/luatos-soc/src/f101.rs` | 固件包解析；测试夹具与真实 `.soc` 断言 | 修改（对齐新布局） |
| `crates/luatos-flash/src/f101/uart.rs` | 串口协议；新增 Bootloader 维护写 | 修改 |
| `crates/luatos-flash/src/f101/bootloader.rs` | 判定、失败分类、更新编排 | 新建 |
| `crates/luatos-flash/src/f101/workflow.rs` | 会话编排；接入 `assess`/`update`；删 S4 分支 | 修改 |
| `crates/luatos-flash/src/f101/mod.rs` | 声明 `pub mod bootloader;`；删 S4 拒绝 | 修改 |
| `crates/luatos-cli/src/reset_args.rs` | `--update-bootloader` 参数与映射 | 修改 |
| `crates/luatos-cli/src/cmd_flash.rs` | `flash bootloader` 统一；报告文案 | 修改 |
| `crates/luatos-cli/src/main.rs` | `flash bootloader` 帮助文案 | 修改 |
| `docs/f101-flash-protocol.md`、`docs/models/f101s3.md`、`CHANGELOG.md` | 文档 | 修改 |

---

### Task 1: `luatos-soc` 对齐新布局（修掉当前红灯）

**Files:**
- Modify: `crates/luatos-soc/src/f101.rs:501-510`（`TEST_PARTITIONS`）、`:528-551`（`info_json`）、`:645-654`、`:840-848`、`:862-894`（断言）

- [ ] **Step 1: 跑测试确认当前失败**

Run: `cargo test -p luatos-soc --lib f101`
Expected: FAIL —— `real_f101s3_soc_loads_and_validates` 与 `real_f101s4_soc_loads_and_validates` 在 `f101.rs:876` 报 `left: Some(12713984) right: Some(15204352)`。

- [ ] **Step 2: 更新夹具分区表**

把 `crates/luatos-soc/src/f101.rs` 的 `TEST_PARTITIONS` 整个替换为：

```rust
    /// SDK 101 布局（与 `projects/luatos/partitions/101.json` 一致，2026-12-04 起六段）。
    const TEST_PARTITIONS: [(&str, u64, u64); 6] = [
        ("bootloader", 0x000000, 0x020000),
        ("app", 0x020000, 0x380000),
        ("script", 0x3A0000, 0x380000),
        ("upgrade", 0x720000, 0x500000),
        ("littlefs", 0xC20000, 0x3D0000),
        ("kv", 0xFF0000, 0x010000),
    ];
```

- [ ] **Step 3: 更新 `info_json` 夹具里的地址**

把 `info_json` 中 `rom.fs` 与 `download` 的地址改成新布局：

```rust
                "fs": {
                    "filesystem": {"offset": "c20000", "size": 3904, "type": "lfs"},
                    "script": {"offset": "3a0000", "size": 3584, "type": "luadb"},
                    "kv": {"offset": "ff0000", "size": 64, "type": "fskv"}
                },
```

```rust
                "nvm_addr": "ff0000", "fskv_addr": "ff0000", "fs_addr": "c20000",
```

- [ ] **Step 4: 更新断言**

`standard_package_exposes_layout_and_images` 中：

```rust
        assert_eq!(package.partitions().len(), 6);
```

并把

```rust
        assert_eq!(package.partition("littlefs").unwrap().end(), 0x1000000);
```

改为

```rust
        assert_eq!(package.partition("littlefs").unwrap().end(), 0xFF0000);
        assert_eq!(package.partition("kv").unwrap().end(), 0x1000000, "kv 是 NOR 末尾分区");
```

`only_role_partitions_carry_images` 中把

```rust
        for name in ["kv", "littlefs", "upgrade", "reserved"] {
```

改为

```rust
        for name in ["kv", "littlefs", "upgrade"] {
```

`real_soc_loads` 中把这几行：

```rust
        assert_eq!(info.fs_addr(), Some(0xE80000));
        assert_eq!(info.nvm_addr(), Some(0xE70000));
```

改为

```rust
        assert_eq!(info.fs_addr(), Some(0xC20000));
        assert_eq!(info.nvm_addr(), Some(0xFF0000));
```

并把

```rust
        assert_eq!(package.partitions().len(), 7);
```

改为

```rust
        assert_eq!(package.partitions().len(), 6);
```

以及

```rust
        assert_eq!(package.partition("kv").unwrap().offset, 0xE70000);
        assert_eq!(package.partition("littlefs").unwrap().offset, 0xE80000);
        assert_eq!(package.partition("littlefs").unwrap().end(), 0x1000000);
```

改为

```rust
        assert_eq!(package.partition("kv").unwrap().offset, 0xFF0000);
        assert_eq!(package.partition("littlefs").unwrap().offset, 0xC20000);
        assert_eq!(package.partition("littlefs").unwrap().end(), 0xFF0000);
        assert_eq!(package.partition("kv").unwrap().end(), 0x1000000);
```

- [ ] **Step 5: 跑测试**

Run: `cargo test -p luatos-soc --lib f101`
Expected: PASS（20 个测试全绿）。

- [ ] **Step 6: 提交**

```bash
git add crates/luatos-soc/src/f101.rs
git commit -m "test(f101): 夹具与真实包断言对齐 2026-12-04 六段分区表"
```

---

### Task 2: `luatos-flash` 夹具迁移到新布局（去掉 res）

**Files:**
- Modify: `crates/luatos-flash/src/f101/uart.rs:1525-1539`（`TEST_PARTITIONS`）、`:2274-2291`、`:2332-2346`、`:2477-2485`
- Modify: `crates/luatos-flash/src/f101/workflow.rs:1470-1479`（`TEST_PARTITIONS`）、`:1557-1559`、`:2529-2536`

- [ ] **Step 1: 跑测试确认基线**

Run: `cargo test -p luatos-flash --lib f101`
Expected: PASS（193 passed）。

- [ ] **Step 2: 改 `uart.rs` 的 `TEST_PARTITIONS`**

替换为（顺序即协议分区 ID，flags 与真机加载器一致）：

```rust
    /// 测试分区表：顺序即协议分区 ID，几何与 101 布局一致（16 MiB NOR，6 个分区连成整片）。
    const TEST_PARTITIONS: [(&str, u32, u32, u32); 6] = [
        ("app", 0x020000, 0x380000, PARTITION_FLAG_WRITE | PARTITION_FLAG_APP_IMAGE | PARTITION_FLAG_READ),
        ("script", 0x3A0000, 0x380000, PARTITION_FLAG_WRITE | PARTITION_FLAG_READ),
        ("kv", 0xFF0000, 0x010000, PARTITION_FLAG_WRITE | PARTITION_FLAG_ERASE | PARTITION_FLAG_READ),
        ("littlefs", 0xC20000, 0x3D0000, PARTITION_FLAG_WRITE | PARTITION_FLAG_ERASE | PARTITION_FLAG_READ),
        (
            "bootloader",
            0x000000,
            0x020000,
            PARTITION_FLAG_READ | PARTITION_FLAG_MAINTENANCE | PARTITION_FLAG_BOOT_IMAGE,
        ),
        ("upgrade", 0x720000, 0x500000, PARTITION_FLAG_READ),
    ];
```

- [ ] **Step 3: 删除 `uart.rs` 里依赖 res 分区的测试**

删除整个 `write_res_requires_single_maintain` 测试（Task 3 会用 Bootloader 维护写测试替代它）。

在 `write_requires_partition_and_maintenance_capabilities` 中删掉 res 段，只保留前半段与末尾的 script 断言：

```rust
    #[test]
    fn write_requires_partition_capability() {
        let fixture = Fixture::new();
        // 缺少 bit2：普通分区写直接失败，不发任何命令。
        let mut fake = FakeLoader::new();
        fake.capabilities = CAP_RAW | CAP_DEFLATE;
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        let err = format!(
            "{:#}",
            loader.write_partition(&fixture.package, "script", &fixture.script, &on_progress, &no_cancel()).unwrap_err()
        );
        assert!(err.contains("不支持分区写入"), "{err}");
        assert_eq!(loader.link().count(CMD_PARTINFO), 0, "能力不足时不得访问分区表");

        // 有 bit2 但缺 deflate/NORREAD：普通分区写仍可进行。
        let mut fake = FakeLoader::new();
        fake.capabilities = CAP_RAW | CAP_PARTITION | (4096 << CAP_DATA_LIMIT_SHIFT);
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        loader
            .write_partition(&fixture.package, "script", &fixture.script, &on_progress, &no_cancel())
            .expect("缺少 deflate/NORREAD 不应阻止普通分区写");
    }
```

- [ ] **Step 4: 修正 `uart.rs` 里 littlefs 容量相关的断言**

`write_custom_partition_skips_package_hash_but_rejects_other_partitions` 中把

```rust
        // 自定义镜像仍然受分区容量约束（这里 littlefs 只有 0x180000）。
        let oversized = vec![0u8; 0x18_0001];
```

改为

```rust
        // 自定义镜像仍然受分区容量约束（这里 littlefs 是 0x3D0000）。
        let oversized = vec![0u8; 0x3D_0001];
```

- [ ] **Step 5: 改 `workflow.rs` 的 `TEST_PARTITIONS` 与 S4 改名逻辑**

替换为：

```rust
    /// 测试分区表：几何与 101 布局一致（16 MiB NOR，6 个分区连成整片）。
    const TEST_PARTITIONS: [(&str, u32, u32); 6] = [
        ("app", 0x020000, 0x380000),
        ("script", 0x3A0000, 0x380000),
        ("kv", 0xFF0000, 0x010000),
        ("littlefs", 0xC20000, 0x3D0000),
        ("bootloader", 0x000000, 0x020000),
        ("upgrade", 0x720000, 0x500000),
    ];
```

在 `Fixture::build` 中删除这两行：

```rust
                // S4 没有 res 分区：同一段几何改名为 reserved。
                let name = if s4 && name == "res" { "reserved" } else { name };
```

并把插入分区的语句改成直接用 `name`：

```rust
                partitions.insert(name.to_string(), serde_json::json!({"offset": format!("0x{offset:X}"), "size": format!("0x{size:X}")}));
```

（`s4` 变量若因此不再使用，改为 `let _ = s4;` 或删除该绑定。）

- [ ] **Step 6: 更新 `workflow.rs` 的 S4 断言**

`s4_run_writes_app_and_script_without_maintenance_capability` 中把

```rust
        assert!(
            fixture.package.partition("res").is_none() && fixture.package.partition("reserved").is_some(),
            "S4 用 reserved 取代 res，几何保持 7 分区"
        );
        assert_eq!(fixture.package.partitions().len(), 7);
```

改为

```rust
        assert_eq!(fixture.package.partitions().len(), 6, "S3/S4 共用同一份六段布局");
```

- [ ] **Step 7: 跑测试**

Run: `cargo test -p luatos-flash --lib f101`
Expected: PASS。若有测试因 `res` 消失而失败，按报错把断言里的 `"res"` 改成 `"bootloader"` 或删除该条断言（`custom_image_is_rejected_for_app_and_res_before_hardware` 与 `erase_rejects_other_partitions_and_wrong_length` 的 `res` 断言仍会通过，因为它们在查包之前就被 `ensure!` 拦下）。

- [ ] **Step 8: 提交**

```bash
git add crates/luatos-flash/src/f101/uart.rs crates/luatos-flash/src/f101/workflow.rs
git commit -m "test(f101): luatos-flash 夹具迁移到六段分区表并移除 res"
```

---

### Task 3: `uart.rs` 新增 Bootloader 维护写

**Files:**
- Modify: `crates/luatos-flash/src/f101/uart.rs`（新增 `HostRejected`、`host_reject`、`transfer_and_commit`、`write_bootloader_maintenance`；`partinfo` 改为 `pub`）

- [ ] **Step 1: 写失败的测试**

在 `uart.rs` 的 `mod tests` 里（`// ─── 擦除 ───` 之前）加入：

```rust
    // ─── Bootloader 维护写 ───

    /// eGON 引导镜像（8192 字节，`jal x0, 0x40`），能通过主机侧与设备侧校验。
    fn egon_bootloader() -> Vec<u8> {
        const SIZE: usize = 8192;
        let mut image = vec![0u8; SIZE];
        let offset = 0x40u32;
        let instruction = 0x6f | (((offset >> 12) & 0xff) << 12) | (((offset >> 11) & 1) << 20) | (((offset >> 1) & 0x3ff) << 21) | (((offset >> 20) & 1) << 31);
        image[..4].copy_from_slice(&instruction.to_le_bytes());
        image[4..12].copy_from_slice(b"eGON.BT0");
        image[16..20].copy_from_slice(&(SIZE as u32).to_le_bytes());
        let mut sum = 0u32;
        for (index, chunk) in image.as_chunks::<4>().0.iter().enumerate() {
            let word = if index == 3 { 0x5f0a_6c39 } else { u32::from_le_bytes(*chunk) };
            sum = sum.wrapping_add(word);
        }
        image[12..16].copy_from_slice(&sum.to_le_bytes());
        image
    }

    /// 带 eGON bootloader 镜像的夹具（包内 `bootloader.bin` 就是这份镜像）。
    fn bootloader_fixture() -> (Fixture, Vec<u8>) {
        let image = egon_bootloader();
        (Fixture::with_bootloader(image.clone()), image)
    }

    #[test]
    fn write_bootloader_requires_single_maintain_before_begin() {
        let (fixture, image) = bootloader_fixture();
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        let report = loader
            .write_bootloader_maintenance(&fixture.package, &image, &on_progress, &no_cancel())
            .expect("维护写 bootloader 成功");
        assert_eq!(report.partition_id, PARTITION_BOOTLOADER);
        assert!(report.nor_readback_verified);
        assert_eq!(loader.link().maintained, vec![PARTITION_BOOTLOADER]);
        let maintain = loader.link().requests.iter().position(|(command, ..)| *command == CMD_MAINTAIN).unwrap();
        let begin = loader.link().requests.iter().position(|(command, ..)| *command == CMD_BEGIN).unwrap();
        assert!(maintain < begin, "MAINTAIN 必须在 BEGIN 之前");
        assert_eq!(loader.link().count(CMD_MAINTAIN), 1, "一次写入只授权一次");
        assert_eq!(loader.link().begin.unwrap().4, PARTITION_BOOTLOADER, "BEGIN 必须带分区 ID 4");
        assert_eq!(loader.link().transfer, image);
    }

    #[test]
    fn write_bootloader_requires_maintenance_capability() {
        let (fixture, image) = bootloader_fixture();
        let mut fake = FakeLoader::new();
        fake.capabilities = CAP_RAW | CAP_PARTITION | (4096 << CAP_DATA_LIMIT_SHIFT);
        let mut loader = loader_with(fake);
        loader.hello().unwrap();
        let (on_progress, _log) = collect_progress();
        let err = format!(
            "{:#}",
            loader.write_bootloader_maintenance(&fixture.package, &image, &on_progress, &no_cancel()).unwrap_err()
        );
        assert!(err.contains("bootloader 维护写入"), "{err}");
        assert_eq!(loader.link().count(CMD_MAINTAIN), 0);
        assert_eq!(loader.link().count(CMD_BEGIN), 0);
        // 设备侧失败：不得被分类成主机侧拒绝。
        assert!(classify_host_rejected(&err) == false, "缺能力是设备侧问题");
    }

    #[test]
    fn write_bootloader_rejects_host_side_problems_without_any_frame() {
        let (fixture, image) = bootloader_fixture();
        let (on_progress, _log) = collect_progress();

        // eGON 结构非法：主机侧拒绝，一帧都不发。
        let mut broken = image.clone();
        broken[4..12].copy_from_slice(b"NOT-EGON");
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let before = loader.link().requests.len();
        let err = loader
            .write_bootloader_maintenance(&fixture.package, &broken, &on_progress, &no_cancel())
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("eGON"), "{text}");
        assert!(classify_host_rejected(&text), "必须是主机侧拒绝：{text}");
        assert_eq!(loader.link().requests.len(), before, "主机侧拒绝时不得发命令");

        // 包内 SHA-256 不符：同样是主机侧拒绝。
        let mut tampered = image.clone();
        tampered[100] ^= 0xff;
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let before = loader.link().requests.len();
        let err = loader
            .write_bootloader_maintenance(&fixture.package, &tampered, &on_progress, &no_cancel())
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("SHA-256"), "{text}");
        assert!(classify_host_rejected(&text));
        assert_eq!(loader.link().requests.len(), before);

        // 空镜像。
        let mut loader = loader_with(FakeLoader::new());
        loader.hello().unwrap();
        let err = loader
            .write_bootloader_maintenance(&fixture.package, &[], &on_progress, &no_cancel())
            .unwrap_err();
        assert!(classify_host_rejected(&format!("{err:#}")));
    }

    /// 测试用：把错误链里是否有 [`HostRejected`] 判出来（与 `bootloader::classify` 同一判据）。
    fn classify_host_rejected(text: &str) -> bool {
        text.contains("主机侧")
    }
```

同时给 `Fixture` 增加一个带自定义 bootloader 镜像的构造器（在 `impl Fixture` 内、`fn new()` 之前）：

```rust
        fn with_bootloader(bootloader: Vec<u8>) -> Self {
            let app = compressible(8192);
            let script = b"script-image-for-f101-uart-test".to_vec();
            let res = b"res-font-image".to_vec();
            let partitions: serde_json::Map<String, serde_json::Value> = TEST_PARTITIONS
                .iter()
                .map(|(name, offset, size, _)| (name.to_string(), serde_json::json!({"offset": format!("0x{offset:X}"), "size": format!("0x{size:X}")})))
                .collect();
            let layout = serde_json::json!({
                "firmware_type": 101,
                "flash_size": format!("0x{FLASH_SIZE:X}"),
                "erase_size": "0x1000",
                "partitions": partitions,
            });

            let file = tempfile::NamedTempFile::new().unwrap();
            let mut writer = zip::ZipWriter::new(file.reopen().unwrap());
            let options = zip::write::SimpleFileOptions::default();
            for (name, data) in [
                ("info.json", serde_json::to_vec(&standard_info()).unwrap()),
                (luatos_soc::F101_PARTITIONS_FILE, serde_json::to_vec(&layout).unwrap()),
                ("bootloader.bin", bootloader.clone()),
                ("app.img", app.clone()),
                ("script.bin", script.clone()),
            ] {
                writer.start_file(name, options).unwrap();
                writer.write_all(&data).unwrap();
            }
            writer.finish().unwrap();
            let mut archive = SocArchive::open(file.path().to_str().unwrap()).unwrap();
            let package = F101Package::load(&mut archive).unwrap();
            Self {
                _file: file,
                package,
                app,
                script,
                res,
                bootloader,
            }
        }
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p luatos-flash --lib f101::uart`
Expected: FAIL —— `no method named write_bootloader_maintenance` / `no function with_bootloader`。

- [ ] **Step 3: 加主机侧拒绝错误类型**

在 `uart.rs` 的 `// ─── 加载器 ───` 之前加入：

```rust
/// 主机侧前置校验失败：包或镜像本身有问题，调用方不得降级到 FEL 重试。
#[derive(Debug)]
pub struct HostRejected(pub String);

impl std::fmt::Display for HostRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "主机侧校验失败：{}", self.0)
    }
}

impl std::error::Error for HostRejected {}

fn host_reject(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(HostRejected(message.into()))
}
```

- [ ] **Step 4: 把 `partinfo` 改成公开**

把 `fn partinfo(&mut self) -> Result<Vec<PartitionInfo>>` 的签名改为：

```rust
    /// 查询 `PARTINFO`（条目顺序即协议分区 ID）。
    pub fn partinfo(&mut self) -> Result<Vec<PartitionInfo>> {
```

- [ ] **Step 5: 抽出 `transfer_and_commit`**

在 `write_partition_inner` 中，把从 `let (codec, packed) = choose_payload(image, &hello)?;` 起直到函数末尾 `Ok(WriteReport { ... })` 的整段剪切到新的私有方法里：

```rust
    /// 编码选择 → `BEGIN` → `DATA` → `COMMIT`，返回写入证据。
    ///
    /// 调用方负责此前的全部校验与（维护写场景的）`MAINTAIN` 授权。
    fn transfer_and_commit(
        &mut self,
        partition: &str,
        id: u32,
        image: &[u8],
        on_progress: &ProgressCallback,
        cancel: &AtomicBool,
    ) -> Result<WriteReport> {
        check_cancel(cancel)?;
        let hello = self.negotiated()?;
        let (codec, packed) = choose_payload(image, &hello)?;
        let packed_size = u32::try_from(packed.len()).context("F101 传输长度超出 32 位")?;
        let frame_bytes = self.frame_bytes(&hello);
        let image_size = u32::try_from(image.len()).context("F101 镜像长度超出 32 位")?;
        let image_crc32 = crc32fast::hash(image);
        report(
            on_progress,
            partition,
            0.0,
            &format!(
                "串口写入 {partition} {image_size} 字节（{codec}，传输 {packed_size} 字节，{frame_bytes} 字节帧）",
                codec = codec.name()
            ),
        );

        let mut begin = Vec::with_capacity(20);
        begin.extend_from_slice(&image_size.to_le_bytes());
        begin.extend_from_slice(&image_crc32.to_le_bytes());
        if id != PARTITION_APP || codec == Codec::Deflate {
            begin.extend_from_slice(&packed_size.to_le_bytes());
            begin.extend_from_slice(&codec.code().to_le_bytes());
        }
        if id != PARTITION_APP {
            begin.extend_from_slice(&id.to_le_bytes());
        }
        let body = self.exchange(CMD_BEGIN, &begin, self.timing.response, NORMAL_ATTEMPTS, None)?;
        ensure!(body.len() == 4, "BEGIN 应答长度应为 4 字节，实际 {}", body.len());
        ensure!(read_u32(&body, 0) == 0, "BEGIN 应答的已接收字节数不为 0（{:02X?}）", body);

        let mut offset = 0usize;
        while offset < packed.len() {
            check_cancel(cancel)?;
            let end = (offset + frame_bytes).min(packed.len());
            let chunk = &packed[offset..end];
            let mut request = Vec::with_capacity(4 + chunk.len());
            request.extend_from_slice(&(offset as u32).to_le_bytes());
            request.extend_from_slice(chunk);
            let timeout = self.timing.response + Duration::from_secs_f64(10.0 * chunk.len() as f64 / f64::from(self.baud));
            let body = self.exchange(CMD_DATA, &request, timeout, NORMAL_ATTEMPTS, None)?;
            ensure!(body.len() == 4, "DATA 应答长度应为 4 字节，实际 {}", body.len());
            let received = read_u32(&body, 0) as usize;
            ensure!(received == end, "DATA 应答的已接收字节数 {received} 与本机已发送 {end} 不一致");
            offset = end;
            report(
                on_progress,
                partition,
                percent(offset, packed.len()) * 0.9,
                &format!("传输 {partition} {offset}/{} 字节", packed.len()),
            );
        }

        check_cancel(cancel)?;
        let mut commit_progress = |progress: u32| {
            let ratio = if image_size == 0 { 1.0 } else { (f64::from(progress) / f64::from(image_size)).min(1.0) };
            report(
                on_progress,
                partition,
                (90.0 + ratio * 9.5) as f32,
                &format!("设备擦写并读回 {partition} {progress}/{image_size} 字节"),
            );
        };
        // COMMIT 不自动重发：擦写已经开始，重发只会打扰设备的单次提交。
        let _commit = self.exchange(CMD_COMMIT, &[], self.timing.commit, ONCE_ONLY, Some(&mut commit_progress))?;
        report(on_progress, partition, 100.0, &format!("{partition} 已写入并整区读回核对"));
        Ok(WriteReport {
            partition: partition.to_string(),
            partition_id: id,
            image_size,
            image_crc32,
            codec,
            packed_size,
            frame_bytes,
            nor_readback_verified: true,
        })
    }
```

`write_partition_inner` 的对应位置改为：

```rust
        if id == PARTITION_RES {
            self.maintain(id).context("申请 res 维护写授权失败")?;
        }
        self.transfer_and_commit(partition, id, image, on_progress, cancel)
```

- [ ] **Step 6: 新增 `write_bootloader_maintenance`**

在 `write_custom_partition` 之后加入：

```rust
    /// 通过 UART 维护写更新 Bootloader：`MAINTAIN(4)` → 20 字节 `BEGIN` → `DATA` → `COMMIT`。
    ///
    /// 主机侧前置校验（包内字节数/SHA-256、分区容量、eGON 结构）失败时返回 [`HostRejected`]，
    /// 调用方据此判定「不该降级到 FEL」；设备侧与通信失败是普通错误，调用方降级 FEL。
    pub fn write_bootloader_maintenance(
        &mut self,
        package: &F101Package,
        image: &[u8],
        on_progress: &ProgressCallback,
        cancel: &AtomicBool,
    ) -> Result<WriteReport> {
        let meta = package
            .partition("bootloader")
            .ok_or_else(|| host_reject("F101 固件包缺少 bootloader 分区"))?;
        if image.is_empty() {
            return Err(host_reject("F101 bootloader 镜像为空"));
        }
        if let Err(error) = verify_package_image(package, "bootloader", image) {
            return Err(host_reject(format!("{error:#}")));
        }
        let image_size = u32::try_from(image.len()).map_err(|_| host_reject("F101 bootloader 镜像长度超出 32 位"))?;
        if image_size > meta.size {
            return Err(host_reject(format!(
                "F101 bootloader 镜像 {image_size} 字节超出分区容量 {} 字节",
                meta.size
            )));
        }
        if let Err(error) = super::egon_image_valid(image, meta.size) {
            return Err(host_reject(format!("{error:#}")));
        }

        check_cancel(cancel)?;
        let hello = self.negotiated()?;
        hello.require_capability(CAP_MAINTENANCE, "bootloader 维护写入")?;
        let entries = self.partinfo()?;
        let info = entries.get(PARTITION_BOOTLOADER as usize).with_context(|| {
            format!(
                "加载器 PARTINFO 没有 bootloader 分区（第 {} 项，共 {} 项）",
                PARTITION_BOOTLOADER,
                entries.len()
            )
        })?;
        ensure!(
            info.allows(PARTITION_FLAG_MAINTENANCE),
            "加载器不允许维护写 bootloader（PARTINFO flags 0x{:02X} 缺少 0x{:02X}）",
            info.flags,
            PARTITION_FLAG_MAINTENANCE
        );
        self.maintain(PARTITION_BOOTLOADER).context("申请 bootloader 维护写授权失败")?;
        self.transfer_and_commit("bootloader", PARTITION_BOOTLOADER, image, on_progress, cancel)
    }
```

- [ ] **Step 7: 跑测试**

Run: `cargo test -p luatos-flash --lib f101::uart`
Expected: PASS（新测试与原有测试全绿）。若 `write_bootloader_requires_maintenance_capability` 里的 `classify_host_rejected(&err) == false` 触发 clippy 告警，改成 `assert!(!classify_host_rejected(&err))`。

- [ ] **Step 8: 提交**

```bash
git add crates/luatos-flash/src/f101/uart.rs
git commit -m "feat(f101): 新增 UART 维护写 bootloader 与主机侧拒绝错误类型"
```

---

### Task 4: 新模块 `bootloader.rs` 的判定与失败分类

**Files:**
- Create: `crates/luatos-flash/src/f101/bootloader.rs`
- Modify: `crates/luatos-flash/src/f101/mod.rs:16-21`（声明模块）
- Modify: `crates/luatos-flash/src/f101/workflow.rs:1418`（`missing_capabilities` 改为 `pub(crate)`）

- [ ] **Step 1: 写失败的测试**

创建 `crates/luatos-flash/src/f101/bootloader.rs`，先只放测试与空骨架：

```rust
//! F101 Bootloader 更新：判定、失败分类与 UART→FEL 编排。

use anyhow::Result;
use luatos_soc::F101Package;

use crate::f101::uart::{partition_id, HelloInfo, HostRejected, PartitionInfo};
use crate::f101::workflow::missing_capabilities;

/// 需要更新 Bootloader 的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateReason {
    /// 握手窗口内没有任何加载器应答。
    NoLoader,
    /// 加载器缺少本次操作所需的能力位。
    MissingCapabilities(Vec<String>),
    /// 加载器 `PARTINFO` 与包内 `partitions.json` 不一致。
    LayoutMismatch(Vec<LayoutDiff>),
    /// `flash bootloader` 显式更新。
    Explicit,
}

/// 一个分区的几何差异。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutDiff {
    /// 分区名。
    pub name: String,
    /// 包内期望的 (offset, size)。
    pub expected: (u32, u32),
    /// 设备上报的 (offset, size)；`None` 表示 `PARTINFO` 里没有这一项。
    pub actual: Option<(u32, u32)>,
}

/// 握手后的加载器状态（注意与 `uart::LoaderState`——STATUS 查询结果——不是同一个类型）。
pub enum HandshakeState<'a> {
    /// 没有加载器应答。
    Missing,
    /// 握手成功并已读到 `PARTINFO`。
    Ready { hello: &'a HelloInfo, partinfo: &'a [PartitionInfo] },
}

/// UART 维护写失败后的处理方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    /// 主机侧问题：直接报错，不碰硬件。
    Abort,
    /// 设备侧或通信问题：降级到 FEL。
    Fel,
}

/// 实际完成更新的通道。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BootloaderChannel {
    /// UART 维护写。
    Uart,
    /// USB FEL。
    Fel,
}

/// 一次更新的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOutcome {
    /// 实际生效的通道。
    pub channel: BootloaderChannel,
    /// 设备是否读回校验通过。
    pub readback_verified: bool,
}

/// 逐个比对包内分区与 `PARTINFO`；设备多出的条目不算差异。
pub fn diff_layout(package: &F101Package, entries: &[PartitionInfo]) -> Vec<LayoutDiff> {
    package
        .partitions()
        .iter()
        .filter_map(|partition| {
            let expected = (partition.offset, partition.size);
            let actual = partition_id(&partition.name)
                .and_then(|id| entries.get(id as usize))
                .map(|entry| (entry.offset, entry.size));
            (actual != Some(expected)).then(|| LayoutDiff {
                name: partition.name.clone(),
                expected,
                actual,
            })
        })
        .collect()
}

/// 判定是否需要更新 Bootloader；`None` 表示不需要。
pub fn assess(package: &F101Package, state: HandshakeState<'_>, required: u32) -> Option<UpdateReason> {
    match state {
        HandshakeState::Missing => Some(UpdateReason::NoLoader),
        HandshakeState::Ready { hello, partinfo } => {
            if !hello.supports(required) {
                return Some(UpdateReason::MissingCapabilities(
                    missing_capabilities(hello, required).into_iter().map(str::to_string).collect(),
                ));
            }
            let diffs = diff_layout(package, partinfo);
            (!diffs.is_empty()).then_some(UpdateReason::LayoutMismatch(diffs))
        }
    }
}

/// 区分主机侧与设备侧失败。
pub fn classify(error: &anyhow::Error) -> Fallback {
    if error.chain().any(|cause| cause.downcast_ref::<HostRejected>().is_some()) {
        Fallback::Abort
    } else {
        Fallback::Fel
    }
}

/// 触发原因的可读描述（报告与错误信息共用）。
pub fn describe(reason: &UpdateReason) -> String {
    match reason {
        UpdateReason::NoLoader => "设备没有应答串口加载器握手".to_string(),
        UpdateReason::MissingCapabilities(missing) => format!("加载器缺少能力：{}", missing.join("、")),
        UpdateReason::LayoutMismatch(diffs) => format!(
            "加载器分区布局与固件包不一致：{}",
            diffs
                .iter()
                .map(|diff| match diff.actual {
                    Some((offset, size)) => format!(
                        "{} 设备 0x{offset:X}+0x{size:X} / 包 0x{:X}+0x{:X}",
                        diff.name, diff.expected.0, diff.expected.1
                    ),
                    None => format!("{} 设备缺失 / 包 0x{:X}+0x{:X}", diff.name, diff.expected.0, diff.expected.1),
                })
                .collect::<Vec<_>>()
                .join("；")
        ),
        UpdateReason::Explicit => "flash bootloader 显式更新".to_string(),
    }
}

/// 需要更新但未授权时的错误信息。
pub fn unauthorized_message(reason: &UpdateReason) -> String {
    format!(
        "F101 需要更新 Bootloader（{}）：加 --update-bootloader 授权更新（先 UART 维护写，失败自动降级 FEL），或改用 `flash bootloader`",
        describe(reason)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::f101::uart::{CAP_PARTITION, PARTITION_FLAG_READ};

    fn entry(offset: u32, size: u32) -> PartitionInfo {
        PartitionInfo {
            id: 0,
            offset,
            size,
            flags: PARTITION_FLAG_READ,
        }
    }

    fn hello(capabilities: u32) -> HelloInfo {
        HelloInfo {
            protocol_version: 2,
            app_limit: 0x38_0000,
            installed_size: 0,
            capabilities,
        }
    }

    /// 用真实 SDK 包做几何比对（不存在则跳过）。
    fn package_or_skip() -> Option<F101Package> {
        const REAL_SOC: &str = r"D:\github\luatos-sdk-f101s3\soc_types\F101S3\101\LuatOS-SoC_V1001_F101S3_101.soc";
        if !std::path::Path::new(REAL_SOC).exists() {
            eprintln!("Skipping: {REAL_SOC} not found");
            return None;
        }
        Some(F101Package::load_from_soc(REAL_SOC).expect("加载真实 F101 包"))
    }

    fn entries_from(package: &F101Package) -> Vec<PartitionInfo> {
        let mut entries = vec![entry(0, 0); 6];
        for partition in package.partitions() {
            if let Some(id) = partition_id(&partition.name) {
                entries[id as usize] = entry(partition.offset, partition.size);
            }
        }
        entries
    }

    #[test]
    fn matching_layout_needs_no_update() {
        let Some(package) = package_or_skip() else { return };
        let entries = entries_from(&package);
        let info = hello(CAP_PARTITION);
        assert_eq!(assess(&package, HandshakeState::Ready { hello: &info, partinfo: &entries }, CAP_PARTITION), None);
    }

    #[test]
    fn offset_mismatch_is_reported_per_partition() {
        let Some(package) = package_or_skip() else { return };
        let mut entries = entries_from(&package);
        let kv = partition_id("kv").unwrap() as usize;
        entries[kv] = entry(0xE7_0000, 0x1_0000);
        let info = hello(CAP_PARTITION);
        let reason = assess(&package, HandshakeState::Ready { hello: &info, partinfo: &entries }, CAP_PARTITION).expect("应当需要更新");
        match reason {
            UpdateReason::LayoutMismatch(diffs) => {
                assert_eq!(diffs.len(), 1);
                assert_eq!(diffs[0].name, "kv");
                assert_eq!(diffs[0].expected, (0xFF_0000, 0x1_0000));
                assert_eq!(diffs[0].actual, Some((0xE7_0000, 0x1_0000)));
            }
            other => panic!("期望 LayoutMismatch，实际 {other:?}"),
        }
    }

    #[test]
    fn missing_entry_and_short_partinfo_are_mismatches() {
        let Some(package) = package_or_skip() else { return };
        let info = hello(CAP_PARTITION);
        // PARTINFO 只有 3 项：包内后续分区全部缺项。
        let short = vec![entry(0, 0); 3];
        let reason = assess(&package, HandshakeState::Ready { hello: &info, partinfo: &short }, CAP_PARTITION).expect("应当需要更新");
        assert!(matches!(reason, UpdateReason::LayoutMismatch(ref diffs) if diffs.iter().any(|diff| diff.actual.is_none())));
    }

    #[test]
    fn extra_device_entries_are_not_mismatches() {
        let Some(package) = package_or_skip() else { return };
        let mut entries = entries_from(&package);
        entries.push(entry(0xDEAD_0000, 0x1000)); // 设备多出、包内没有的分区
        let info = hello(CAP_PARTITION);
        assert_eq!(assess(&package, HandshakeState::Ready { hello: &info, partinfo: &entries }, CAP_PARTITION), None);
    }

    #[test]
    fn missing_capabilities_take_priority_over_layout() {
        let Some(package) = package_or_skip() else { return };
        let entries = entries_from(&package);
        let info = hello(0);
        let reason = assess(&package, HandshakeState::Ready { hello: &info, partinfo: &entries }, CAP_PARTITION).expect("应当需要更新");
        assert!(matches!(reason, UpdateReason::MissingCapabilities(_)), "实际 {reason:?}");
    }

    #[test]
    fn missing_loader_is_no_loader() {
        let Some(package) = package_or_skip() else { return };
        assert_eq!(assess(&package, HandshakeState::Missing, CAP_PARTITION), Some(UpdateReason::NoLoader));
    }

    #[test]
    fn classify_separates_host_and_device_failures() {
        let host: anyhow::Error = anyhow::Error::new(HostRejected("镜像不是 eGON".to_string()));
        assert_eq!(classify(&host), Fallback::Abort);
        let device = anyhow::anyhow!("加载器拒绝命令 MAINTAIN（0x11）：UNSUPPORTED(7)");
        assert_eq!(classify(&device), Fallback::Fel);
        let wrapped = anyhow::anyhow!("外层上下文").context(format!("{host:#}"));
        assert_eq!(classify(&wrapped), Fallback::Fel, "只有错误链里带 HostRejected 才算主机侧");
    }

    #[test]
    fn unauthorized_message_names_the_flag() {
        let message = unauthorized_message(&UpdateReason::NoLoader);
        assert!(message.contains("--update-bootloader"), "{message}");
    }
}
```

- [ ] **Step 2: 声明模块**

`crates/luatos-flash/src/f101/mod.rs` 的模块声明区改为：

```rust
pub mod bootloader;
pub mod controller;
pub mod fel;
pub(crate) mod payload;
pub(crate) mod spinor;
pub mod uart;
pub mod workflow;
```

- [ ] **Step 3: 放开 `missing_capabilities`**

`crates/luatos-flash/src/f101/workflow.rs:1418`：

```rust
pub(crate) fn missing_capabilities(info: &HelloInfo, required: u32) -> Vec<&'static str> {
```

- [ ] **Step 4: 跑测试**

Run: `cargo test -p luatos-flash --lib f101::bootloader`
Expected: PASS（8 个测试）。测试构造器用到的字段已与现有定义核对：`HelloInfo { protocol_version, app_limit, installed_size, capabilities }`（`uart.rs:533`）、`PartitionInfo { id, offset, size, flags }`（`uart.rs:573`）。

- [ ] **Step 5: 提交**

```bash
git add crates/luatos-flash/src/f101/bootloader.rs crates/luatos-flash/src/f101/mod.rs crates/luatos-flash/src/f101/workflow.rs
git commit -m "feat(f101): 新增 bootloader 更新判定与失败分类模块"
```

---

### Task 5: 接入 Session：`assess` + `update` + 选项与报告

**Files:**
- Modify: `crates/luatos-flash/src/f101/bootloader.rs`（新增 `update`）
- Modify: `crates/luatos-flash/src/f101/workflow.rs`（`F101Options`/`F101Config`/`F101Report`/`Plan`/`LoaderSession`/`Session`/`execute`/测试夹具）

- [ ] **Step 1: 写失败的测试**

在 `workflow.rs` 的 `mod tests` 里加入（放在 `// ─── 能力足够：零 FEL ───` 之后）：

```rust
    // ─── Bootloader 更新：UART 优先，失败降级 FEL ───

    fn authorized_options(control: Option<&str>) -> F101Options {
        F101Options {
            update_bootloader: true,
            ..options(control)
        }
    }

    /// 设备上报的 PARTINFO：默认与包内布局一致。
    fn loader_partitions() -> Vec<(u32, u32, u32)> {
        TEST_PARTITIONS
            .iter()
            .map(|(_, offset, size)| (*offset, *size, PARTITION_FLAG_READ))
            .collect()
    }

    #[test]
    fn layout_mismatch_updates_bootloader_over_uart_first() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        // 设备报旧布局：kv 在 0xE70000。
        let mut stale = loader_partitions();
        stale[2] = (0xE7_0000, 0x1_0000, PARTITION_FLAG_READ);
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES).with_partitions(stale)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("授权后应当先走 UART 维护写");

        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1, "必须先尝试 UART 维护写");
        assert!(state.bootloader_flashes.is_empty(), "UART 成功时不得碰 FEL");
        let update = report.bootloader_update.expect("报告必须记录更新通道");
        assert_eq!(update.channel, BootloaderChannel::Uart);
        assert!(update.readback_verified);
        assert!(update.reason.contains("布局"), "{}", update.reason);
    }

    #[test]
    fn unauthorized_update_fails_before_hardware() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut stale = loader_partitions();
        stale[2] = (0xE7_0000, 0x1_0000, PARTITION_FLAG_READ);
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES).with_partitions(stale)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("未授权必须报错");
        let text = format!("{error:#}");
        assert!(text.contains("--update-bootloader"), "{text}");
        let state = backend.log.borrow();
        assert!(state.bootloader_maintenance.is_empty(), "未授权不得写 Bootloader");
        assert!(state.bootloader_flashes.is_empty());
        assert!(state.writes.is_empty(), "未授权不得写任何分区");
    }

    #[test]
    fn uart_failure_falls_back_to_fel_when_device_present() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES).fail_bootloader_maintenance()]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("UART 失败后应当降级 FEL");
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1);
        assert_eq!(state.bootloader_flashes.len(), 1, "必须降级到 FEL 写 Bootloader");
        assert_eq!(report.bootloader_update.unwrap().channel, BootloaderChannel::Fel);
    }

    #[test]
    fn uart_failure_enters_fel_mode_when_no_device_present() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES).fail_bootloader_maintenance()]);
        // 第一次探测没有设备 → 必须进入 FEL 模式；之后控制器轮询与复查都能枚举到。
        backend.log.borrow_mut().probe_default = ProbeOutcome::Present;
        backend.log.borrow_mut().probes = VecDeque::from([
            ProbeOutcome::Missing,
            ProbeOutcome::Present,
            ProbeOutcome::Present,
            ProbeOutcome::Present,
        ]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("没有 FEL 设备时应当进入 FEL 模式");
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_flashes.len(), 1);
        assert!(state.events.iter().any(|event| event == "ctl:4:on"), "必须走控制器进入 FEL：{:?}", state.events);
        assert_eq!(report.bootloader_update.unwrap().channel, BootloaderChannel::Fel);
    }

    #[test]
    fn bootloader_only_prefers_uart_and_skips_fel() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::BootloaderOnly,
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("显式更新应当成功");
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1);
        assert!(state.bootloader_flashes.is_empty(), "UART 成功时不得碰 FEL");
        assert_eq!(report.bootloader_update.unwrap().channel, BootloaderChannel::Uart);
    }

    #[test]
    fn reassess_after_update_still_mismatched_stops_without_second_write() {
        let fixture = Fixture::new();
        let mut archive = fixture.archive();
        // 两个会话都报旧布局：UART 更新后回连仍然不一致。
        let mut stale = loader_partitions();
        stale[2] = (0xE7_0000, 0x1_0000, PARTITION_FLAG_READ);
        let mut backend = FakeBackend::new(vec![
            LoaderScript::uart(FULL_CAPABILITIES).with_partitions(stale.clone()),
            LoaderScript::uart(FULL_CAPABILITIES).with_partitions(stale),
        ]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let error = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect_err("回连后仍不一致必须停下");
        let text = format!("{error:#}");
        assert!(text.contains("不再二次写入"), "{text}");
        let state = backend.log.borrow();
        assert_eq!(state.bootloader_maintenance.len(), 1, "只允许写一次");
        assert!(state.bootloader_flashes.is_empty());
    }

    #[test]
    fn s4_uses_the_same_update_path_as_s3() {
        let fixture = Fixture::s4();
        let mut archive = fixture.archive();
        let mut stale = loader_partitions();
        stale[2] = (0xE7_0000, 0x1_0000, PARTITION_FLAG_READ);
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES).with_partitions(stale)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("S4 与 S3 走同一条更新路径");
        assert_eq!(report.bootloader_update.unwrap().channel, BootloaderChannel::Uart);
    }
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p luatos-flash --lib f101::workflow`
Expected: FAIL —— `no field update_bootloader`、`no method with_partitions`、`bootloader_update` 字段不存在。

- [ ] **Step 3: 扩展选项与配置**

`F101Options` 增加字段（放在 `timing` 之前）：

```rust
    /// 是否授权在检测到需要时更新 Bootloader（先 UART 维护写，失败降级 FEL）。
    pub update_bootloader: bool,
```

`impl Default for F101Options` 增加：

```rust
            update_bootloader: false,
```

`validate_with_port` 构造 `F101Config` 时增加：

```rust
            update_bootloader: self.update_bootloader,
```

`F101Config` 增加字段：

```rust
    /// 是否授权更新 Bootloader。
    pub update_bootloader: bool,
```

- [ ] **Step 4: 扩展报告**

在 `F101Report` 之前加入：

```rust
/// 一次 Bootloader 更新的证据。
#[derive(Debug, Clone, Serialize)]
pub struct BootloaderUpdateRecord {
    /// 触发原因的可读描述。
    pub reason: String,
    /// 实际生效的通道。
    pub channel: BootloaderChannel,
    /// 设备是否读回校验通过。
    pub readback_verified: bool,
}
```

`F101Report` 增加字段：

```rust
    /// Bootloader 更新记录（未更新时为 `null`）。
    pub bootloader_update: Option<BootloaderUpdateRecord>,
```

`F101Report::new` 的初始化里加：

```rust
            bootloader_update: None,
```

在 `workflow.rs` 顶部 `use crate::f101::uart::{...}` 那一行加入 `PartitionInfo`、`PARTITION_BOOTLOADER`，并新增：

```rust
use crate::f101::bootloader::{self, BootloaderChannel, HandshakeState, UpdateReason};
```

- [ ] **Step 5: 扩展 `LoaderSession` trait 与实现**

trait 增加两个方法：

```rust
    /// 查询 `PARTINFO`。
    fn partinfo(&mut self) -> Result<Vec<PartitionInfo>>;
    /// 通过 UART 维护写更新 Bootloader。
    fn write_bootloader_maintenance(&mut self, package: &F101Package, image: &[u8], on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<WriteReport>;
```

`impl LoaderSession for UartLoader<SerialLink>` 增加：

```rust
    fn partinfo(&mut self) -> Result<Vec<PartitionInfo>> {
        UartLoader::partinfo(self)
    }

    fn write_bootloader_maintenance(&mut self, package: &F101Package, image: &[u8], on_progress: &ProgressCallback, cancel: &AtomicBool) -> Result<WriteReport> {
        UartLoader::write_bootloader_maintenance(self, package, image, on_progress, cancel)
    }
```

- [ ] **Step 6: `Plan` 增加 `explicit_bootloader`**

`struct Plan` 增加字段：

```rust
    /// `flash bootloader`：无条件更新 Bootloader，不看 `assess` 结果。
    explicit_bootloader: bool,
```

`Plan::prepare` 的每个分支补上该字段；`F101Request::BootloaderOnly` 分支改为：

```rust
            F101Request::BootloaderOnly => {
                Ok(Self {
                    bootloader: Some(package.image_bytes("bootloader", archive).context("F101 固件包缺少 bootloader 镜像")?),
                    writes: Vec::new(),
                    erases: Vec::new(),
                    needs_uart: false,
                    verify_boot: false,
                    explicit_bootloader: true,
                })
            }
```

其余分支一律 `explicit_bootloader: false`。

- [ ] **Step 7: `Session` 字段与方法的可见性**

把 `struct Session<'a> {` 改成 `pub(crate) struct Session<'a> {`，把它的全部字段改成 `pub(crate)`，并把 `open_loader`、`enter_uart_mode`、`handshake`、`reenter_loader`、`adopt_loader`、`release_controller`、`bootloader_image`、`emit`、`wait_manual_fel`、`probe_fel` 改成 `pub(crate)`（`bootloader.rs` 是 `workflow` 的兄弟模块，私有项不可见）。

- [ ] **Step 8: 改造 FEL 写入方法**

把现有 `update_bootloader_via_fel` 改名为 `flash_bootloader_via_fel(&mut self, image: &[u8]) -> Result<()>`，删掉开头的 `let image = self.bootloader_image()?;` 与 `ensure!(!self.package.is_s4(), ...)`，并把「进入 FEL」部分改成先探测：

```rust
    /// 探测 →（必要时）进入 FEL 模式 → 写 Bootloader → 松开 FEL。
    pub(crate) fn flash_bootloader_via_fel(&mut self, image: &[u8]) -> Result<()> {
        let selector = self.config.fel_device.clone();
        let channels = self.config.channels;
        let manual = self.controller.is_none();

        match self.probe_fel(selector.as_deref())? {
            FelProbe::Present => self.emit(0.0, "已枚举到 F101 FEL 设备：直接写入 Bootloader"),
            FelProbe::Missing | FelProbe::NotReady(_) => {
                if manual {
                    self.emit(0.0, PROMPT_FEL_MANUAL_ENTER);
                    self.wait_manual_fel(selector.as_deref())?;
                } else {
                    self.emit(
                        0.0,
                        &format!(
                            "控制器进入 FEL：释放 CH{} FEL → CH{} EN ON {} ms → CH{} FEL ON → CH{} EN OFF → 轮询 1F3A:EFE8",
                            channels.fel,
                            channels.en,
                            EN_FEL_HOLD.as_millis(),
                            channels.fel,
                            channels.en
                        ),
                    );
                    let backend = &mut *self.backend;
                    let mut detect = || backend.fel_present(selector.as_deref());
                    let controller = self.controller.as_deref_mut().expect("已判断存在控制器");
                    controller
                        .enter_fel(channels.en, channels.fel, &mut detect, self.config.fel_timeout, &self.cancel)
                        .context("控制器进入 FEL 失败（控制器 ACK 不代表硬件状态，必须枚举到 1F3A:EFE8）")?;
                    self.emit(0.0, "FEL 设备已枚举并复查释放成功");
                }
            }
        }

        self.emit(0.0, "FEL 在线：只更新 Bootloader（其他分区零写入），写完读回整包核对 SHA-256");
        let identity = self
            .backend
            .flash_bootloader(self.package, image, selector.as_deref(), self.on_progress, Arc::clone(&self.cancel))
            .context("通过 FEL 更新 F101 Bootloader 失败")?;
        self.report.bootloader_updated = true;
        self.report.bootloader_readback_verified = true;
        self.report.fel = Some(FelRecord {
            chip_id: identity.chip_id,
            firmware: identity.firmware,
            protocol: identity.protocol,
            entered_by: if manual { "manual" } else { "controller" }.to_string(),
            readback_verified: true,
        });
        self.emit(0.0, "Bootloader 已写入并读回校验通过");

        // FEL 触点会短路 NOR 片选，必须松开后才能继续用 UART/NOR。
        self.release_controller()?;
        if manual {
            if self.config.rts_reset.is_some() {
                self.emit(0.0, "Bootloader 已通过 FEL 更新：接下来由目标串口 RTS 复位回到 Bootloader UART（无需人工复位）");
            } else {
                self.emit(0.0, PROMPT_FEL_MANUAL_RESET);
            }
        }
        Ok(())
    }
```

- [ ] **Step 9: 新增 `reassess` 与 `write_bootloader_over_uart`**

在 `Session` 的 `impl` 里加入：

```rust
    /// 用当前会话重新读取 `PARTINFO` 并判定是否仍需更新。
    pub(crate) fn reassess(&mut self) -> Result<Option<UpdateReason>> {
        let required = self.required;
        let hello = self.hello.context("尚未与 F101 串口加载器握手")?;
        let partinfo = {
            let loader = self.loader.as_mut().context("尚未建立 F101 串口加载器会话")?;
            loader.partinfo().unwrap_or_default()
        };
        let state = HandshakeState::Ready { hello: &hello, partinfo: &partinfo };
        Ok(bootloader::assess(self.package, state, required))
    }

    /// 用当前 UART 会话做一次 Bootloader 维护写。
    pub(crate) fn write_bootloader_over_uart(&mut self, image: &[u8]) -> Result<WriteReport> {
        let loader = self.loader.as_mut().context("尚未建立 F101 串口加载器会话")?;
        loader.write_bootloader_maintenance(self.package, image, self.on_progress, &self.cancel)
    }
```

- [ ] **Step 10: 重写 `connect_uart`**

```rust
    /// 握手 → 全量比对 → 需要时更新 Bootloader → 采用会话。
    fn connect_uart(&mut self) -> Result<()> {
        let required = self.required;
        let mut loader = self.open_loader()?;
        self.enter_uart_mode(&mut *loader)?;
        let ready = match self.handshake(&mut *loader)? {
            Handshake::Ready(info) => {
                // PARTINFO 读不到时按空表处理：能力检查先于几何比对，缺能力会先命中。
                let partinfo = loader.partinfo().unwrap_or_default();
                Some((info, partinfo))
            }
            Handshake::Missing(error) => {
                self.emit(0.0, &format!("未收到 F101 串口加载器握手（{error:#}）"));
                None
            }
        };

        let reason = if self.plan.explicit_bootloader {
            Some(UpdateReason::Explicit)
        } else {
            let state = match &ready {
                Some((hello, partinfo)) => HandshakeState::Ready { hello, partinfo },
                None => HandshakeState::Missing,
            };
            bootloader::assess(self.package, state, required)
        };

        let Some(reason) = reason else {
            let (info, _) = ready.expect("assess 返回 None 时必然已经握手");
            return self.adopt_loader(loader, info);
        };

        if !self.plan.explicit_bootloader && !self.config.update_bootloader {
            bail!("{}", bootloader::unauthorized_message(&reason));
        }

        match ready {
            Some((info, _)) => self.adopt_loader(loader, info)?,
            None => drop(loader),
        }
        let image = self.bootloader_image()?;
        let outcome = bootloader::update(self, &reason, &image)?;
        self.report.bootloader_update = Some(BootloaderUpdateRecord {
            reason: bootloader::describe(&reason),
            channel: outcome.channel,
            readback_verified: outcome.readback_verified,
        });
        Ok(())
    }
```

- [ ] **Step 11: 改 `drive` 与 `execute`**

`drive` 开头改为：

```rust
    fn drive(&mut self) -> Result<()> {
        if !self.plan.needs_uart {
            // `flash bootloader` 且没有目标串口：只能走 FEL。
            let image = self.bootloader_image()?;
            let outcome = bootloader::update(self, &UpdateReason::Explicit, &image)?;
            self.report.bootloader_update = Some(BootloaderUpdateRecord {
                reason: bootloader::describe(&UpdateReason::Explicit),
                channel: outcome.channel,
                readback_verified: outcome.readback_verified,
            });
            return Ok(());
        }
        self.connect_uart()?;
        // ……后续 writes / erases / verify_boot 保持不变
```

`execute` 里，在 `let plan = Plan::prepare(&request, package, archive)?;` 之后加入：

```rust
    let mut plan = Plan::prepare(&request, package, archive)?;
    if plan.explicit_bootloader && !config.port.is_empty() {
        // 给了目标串口：`flash bootloader` 也先走 UART 维护写。
        plan.needs_uart = true;
    }
```

（把原来的 `let plan = ...` 改成 `let mut plan = ...`。）

- [ ] **Step 12: 在 `bootloader.rs` 里实现 `update`**

追加到 `bootloader.rs`（`unauthorized_message` 之后、`#[cfg(test)]` 之前）：

```rust
/// 更新 Bootloader：UART 维护写优先，失败降级 FEL；成功后回连并重新判定。
///
/// `NoLoader`（或没有目标串口）时没有可用的 UART 会话，直接从 FEL 探测开始。
pub(crate) fn update(session: &mut crate::f101::workflow::Session<'_>, reason: &UpdateReason, image: &[u8]) -> Result<UpdateOutcome> {
    if session.loader.is_some() {
        match session.write_bootloader_over_uart(image) {
            Ok(_) => {
                session.emit(0.0, "Bootloader 已通过 UART 维护写更新，重新握手核对");
                match session.reenter_loader() {
                    Ok(()) => {
                        if let Some(still) = session.reassess()? {
                            anyhow::bail!(
                                "UART 更新 Bootloader 后加载器仍不满足要求（{}）：不再二次写入，请人工检查设备",
                                describe(&still)
                            );
                        }
                        return Ok(UpdateOutcome {
                            channel: BootloaderChannel::Uart,
                            readback_verified: true,
                        });
                    }
                    Err(error) => {
                        session.emit(0.0, &format!("UART 更新后重新握手失败（{error:#}），降级到 FEL"));
                    }
                }
            }
            Err(error) => match classify(&error) {
                Fallback::Abort => {
                    return Err(error.context("F101 Bootloader 主机侧校验失败：未写入任何字节，也不降级 FEL"));
                }
                Fallback::Fel => {
                    session.emit(0.0, &format!("UART 维护写 Bootloader 失败（{error:#}），降级到 FEL"));
                }
            },
        }
    }

    session.flash_bootloader_via_fel(image)?;
    if session.config.port.is_empty() {
        // 没有目标串口：无法回连核对，FEL 的整包读回 SHA-256 就是唯一证据。
        return Ok(UpdateOutcome {
            channel: BootloaderChannel::Fel,
            readback_verified: true,
        });
    }
    session.reenter_loader().context("FEL 更新 Bootloader 后重新握手失败")?;
    if let Some(still) = session.reassess()? {
        anyhow::bail!(
            "FEL 更新 Bootloader 后加载器仍不满足要求（{}）：不再二次写入，请人工检查设备",
            describe(&still)
        );
    }
    Ok(UpdateOutcome {
        channel: BootloaderChannel::Fel,
        readback_verified: true,
    })
}
```

- [ ] **Step 13: 扩展测试夹具**

`LoaderScript` 增加两个字段与两个 builder：

```rust
        /// 加载器上报的 PARTINFO（offset, size, flags）；`None` 表示与包内布局一致。
        partitions: Option<Vec<(u32, u32, u32)>>,
        /// UART 维护写 Bootloader 失败。
        fail_bootloader_maintenance: bool,
```

三个构造器（`uart`/`missing`/`protocol`）都补上 `partitions: None, fail_bootloader_maintenance: false,`，并加入：

```rust
        fn with_partitions(mut self, partitions: Vec<(u32, u32, u32)>) -> Self {
            self.partitions = Some(partitions);
            self
        }

        fn fail_bootloader_maintenance(mut self) -> Self {
            self.fail_bootloader_maintenance = true;
            self
        }
```

`Log` 增加字段：

```rust
        /// UART 维护写 Bootloader 的镜像记录。
        bootloader_maintenance: Vec<Vec<u8>>,
```

`FakeLoader` 实现新 trait 方法：

```rust
        fn partinfo(&mut self) -> Result<Vec<PartitionInfo>> {
            self.check_writable()?;
            let entries = self.script.partitions.clone().unwrap_or_else(loader_partitions);
            Ok(entries
                .into_iter()
                .enumerate()
                .map(|(index, (offset, size, flags))| PartitionInfo {
                    id: index as u32,
                    offset,
                    size,
                    flags,
                })
                .collect())
        }

        fn write_bootloader_maintenance(&mut self, _package: &F101Package, image: &[u8], _on_progress: &ProgressCallback, _cancel: &AtomicBool) -> Result<WriteReport> {
            self.check_writable()?;
            if self.script.fail_bootloader_maintenance {
                bail!("模拟 UART 维护写 Bootloader 失败");
            }
            {
                let mut log = self.log.borrow_mut();
                log.bootloader_maintenance.push(image.to_vec());
                log.committed = true;
                log.events.push(format!("maint-boot@{}", self.session_id));
            }
            Ok(WriteReport {
                partition: "bootloader".to_string(),
                partition_id: PARTITION_BOOTLOADER,
                image_size: u32::try_from(image.len()).unwrap(),
                image_crc32: crc32fast::hash(image),
                codec: Codec::Raw,
                packed_size: u32::try_from(image.len()).unwrap(),
                frame_bytes: 1024,
                nor_readback_verified: true,
            })
        }
```

`options()` 测试辅助函数补上新字段：

```rust
            update_bootloader: false,
```

`loader_partitions()` 用到的 `PARTITION_FLAG_READ` 需要从 `crate::f101::uart` 导入（测试模块顶部 `use crate::f101::uart::{...}` 那一行加 `PARTITION_BOOTLOADER, PARTITION_FLAG_READ`）。

- [ ] **Step 14: 跑测试**

Run: `cargo test -p luatos-flash --lib f101`
Expected: PASS。若旧测试因「握手后新增 PARTINFO 查询」而改变事件序列（例如 `state.loader_opens` / `fel_probes` 断言），按实际行为更新断言——不要放宽对「能力足够时零 FEL」的断言。

- [ ] **Step 15: 提交**

```bash
git add crates/luatos-flash/src/f101/bootloader.rs crates/luatos-flash/src/f101/workflow.rs
git commit -m "feat(f101): 握手后全量比对并按 UART→FEL 顺序更新 bootloader"
```

---

### Task 6: 删除 S4 专用分支

**Files:**
- Modify: `crates/luatos-flash/src/f101/mod.rs:255`、`crates/luatos-flash/src/f101/workflow.rs:82`（`S4_NO_FEL_RECOVERY`）、`:747`、`:1103`、`:1111`、`:1120-1122`、`:1184`

- [ ] **Step 1: 写失败的测试**

在 `workflow.rs` 的 `mod tests` 里加入：

```rust
    /// S4 与 S3 完全一致：握手失败时同样可以经 FEL 恢复 Bootloader。
    #[test]
    fn s4_missing_loader_falls_back_to_fel_like_s3() {
        let fixture = Fixture::s4();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::missing(), LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::Run { script_overlay: None },
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("S4 握手失败也应当经 FEL 恢复");
        assert_eq!(report.bootloader_update.unwrap().channel, BootloaderChannel::Fel);
    }

    /// `flash bootloader` 对 S4 同样可用，且给了目标串口时先走 UART。
    #[test]
    fn s4_bootloader_only_is_supported_and_prefers_uart() {
        let fixture = Fixture::s4();
        let mut archive = fixture.archive();
        let mut backend = FakeBackend::new(vec![LoaderScript::uart(FULL_CAPABILITIES)]);
        let (progress, _log) = progress_log();
        let cancel = backend.cancel();
        let report = execute(
            &mut backend,
            F101Request::BootloaderOnly,
            &fixture.package,
            &mut archive,
            &authorized_options(Some("COM15")),
            &progress,
            Arc::clone(&cancel),
        )
        .expect("S4 的 flash bootloader 应当可用");
        assert_eq!(report.bootloader_update.unwrap().channel, BootloaderChannel::Uart);
    }
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p luatos-flash --lib f101::workflow s4`
Expected: FAIL —— S4 仍被 `S4_NO_FEL_RECOVERY` 拦下。

- [ ] **Step 3: 删除 S4 分支**

- `crates/luatos-flash/src/f101/mod.rs` 的 `flash_bootloader` 里删除：

```rust
    ensure!(!package.is_s4(), "F101S4 不支持通过 FEL 刷写 Bootloader：请使用已安装的兼容 Bootloader 通过 UART 下载");
```

- `crates/luatos-flash/src/f101/workflow.rs` 删除常量：

```rust
const S4_NO_FEL_RECOVERY: &str = "F101S4 不支持通过 FEL 恢复 Bootloader：请确认已安装兼容 Bootloader、RTS→RESET 接线与 UART 连接";
```

- `Plan::prepare` 的 `F101Request::BootloaderOnly` 分支已在 Task 5 去掉 `ensure!(!package.is_s4(), ...)`；确认它不存在。
- `connect_uart` 已在 Task 5 重写，不再引用 `is_s4()`；确认文件里没有残留的 `self.package.is_s4()` 与 `S4_NO_FEL_RECOVERY`。

- [ ] **Step 4: 更新旧测试**

删除或改写这些断言 S4 特殊性的测试：`s4_bootloader_only_is_rejected_before_hardware`、`s4_low_level_flash_bootloader_is_rejected_before_fel`、`s4_missing_uart_never_falls_back_to_fel`、`s4_missing_partition_capability_never_falls_back_to_fel`、`s4_run_requires_bootloader_image_before_hardware`（保留与 S4 无关的断言，删除「S4 必须被拒绝」的部分）。`s4_run_writes_app_and_script_without_maintenance_capability` 里 `assert!(report.fel.is_none(), "S4 能力足够时不得访问 FEL")` 保留（能力足够时确实不碰 FEL，与型号无关）。

- [ ] **Step 5: 跑测试**

Run: `cargo test -p luatos-flash --lib f101`
Expected: PASS。

- [ ] **Step 6: 提交**

```bash
git add crates/luatos-flash/src/f101/mod.rs crates/luatos-flash/src/f101/workflow.rs
git commit -m "refactor(f101): 删除 S4 专用分支，S3/S4 走同一份刷机逻辑"
```

---

### Task 7: CLI 接线（`--update-bootloader` 与 `flash bootloader`）

**Files:**
- Modify: `crates/luatos-cli/src/reset_args.rs:18-47`、`:49-62`、`:70-86`
- Modify: `crates/luatos-cli/src/cmd_flash.rs:152-160`、`:404-430`
- Modify: `crates/luatos-cli/src/main.rs:271-278`、`:1169-1190`

- [ ] **Step 1: 写失败的测试**

`reset_args.rs` 的 `mod tests` 里加入：

```rust
    /// `--update-bootloader` 默认关闭，开启后原样进入 F101Options。
    #[test]
    fn f101_update_bootloader_flag_reaches_options() {
        let cmd = parse(&[]).unwrap();
        assert!(!cmd.reset.update_bootloader);
        assert!(!cmd.reset.f101_options("COM36").update_bootloader);

        let cmd = parse(&["--update-bootloader"]).unwrap();
        assert!(cmd.reset.update_bootloader);
        assert!(cmd.reset.f101_options("COM36").update_bootloader);
    }
```

`cmd_flash.rs` 的 `mod tests` 里把 `f101_bootloader_rejects_rts_reset_before_hardware` 整个替换为：

```rust
    /// `flash bootloader` 现在先走 UART：RTS 复位不再被拒绝，参数错误仍在读包之前报出。
    #[test]
    fn f101_bootloader_accepts_rts_reset_and_validates_options_first() {
        let both = ResetArgs {
            rts_reset: true,
            control_port: Some("COM15".to_string()),
            ..ResetArgs::default()
        };
        let error = cmd_flash_bootloader("PR_TEST_NO_SOC_FILE.soc", Some("COM36"), 10, &OutputFormat::Text, &both).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("不能同时"), "RTS 与控制器互斥由选项校验拦截：{error}");
        assert!(!error.contains("不支持 --rts-reset"), "不得再拒绝 RTS：{error}");
    }
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p luatos-cli --lib f101`
Expected: FAIL —— `no field update_bootloader` / `cmd_flash_bootloader` 仍拒绝 RTS。

- [ ] **Step 3: `reset_args.rs` 加参数**

`ResetArgs` 增加字段（放在 `fel_device` 之后）：

```rust
    /// F101: 授权在检测到需要时更新 Bootloader（先 UART 维护写，失败降级 FEL）
    #[arg(long)]
    pub update_bootloader: bool,
```

`impl Default for ResetArgs` 增加：

```rust
            update_bootloader: false,
```

`f101_options` 的结构体字面量增加：

```rust
            update_bootloader: self.update_bootloader,
```

- [ ] **Step 4: `cmd_flash.rs` 统一 `flash bootloader`**

删除 `f101_bootloader_reject_rts_reset` 函数，并把 `cmd_flash_bootloader` 改为：

```rust
/// F101 只更新 Bootloader：给了 `--port` 就先走 UART 维护写，失败降级 FEL；
/// 省略 `--port` 时只能走 USB FEL。
pub fn cmd_flash_bootloader(soc: &str, port: Option<&str>, step: u8, format: &OutputFormat, reset: &ResetArgs) -> anyhow::Result<()> {
    let command = "flash.bootloader";
    let info = luatos_soc::read_soc_info(soc)?;
    anyhow::ensure!(
        info.family() == luatos_soc::ChipFamily::F101,
        "flash bootloader 目前只支持 F101（当前芯片: {}）；其他芯片请使用 flash run",
        info.chip.chip_type
    );
    let options = match port {
        Some(port) => {
            log::info!("F101 bootloader：先在 {port} 上尝试 UART 维护写，失败降级 FEL");
            reset.f101_options(port)
        }
        None => {
            log::info!("F101 bootloader：未给 --port，只走 USB FEL");
            reset.f101_bootloader_options()
        }
    };
    let mut archive = SocArchive::open(soc).context("打开 F101 .soc 失败")?;
    let package = F101Package::load(&mut archive).context("加载 F101 固件包失败")?;
    package.require_image("bootloader").context("F101 固件包缺少 bootloader 镜像")?;

    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    event::install_cancel_handler(format, command, &cancel);
    let on_progress = make_progress_callback(format, command, step);
    let report = luatos_flash::f101::bootloader_only(&package, &mut archive, &options, &on_progress, cancel)?;
    f101_emit_report(format, command, "ok", &report)?;
    Ok(())
}
```

（`ChipFamily` 已在 `cmd_flash.rs` 顶部导入，原函数用的就是 `info.family() == ChipFamily::F101`。）

- [ ] **Step 5: 报告文案**

`f101_emit_report` 的文本分支里，把 Bootloader 那一行改为：

```rust
            match &report.bootloader_update {
                Some(update) => println!(
                    "  Bootloader: 经{}更新并读回校验（原因：{}）",
                    match update.channel {
                        luatos_flash::f101::bootloader::BootloaderChannel::Uart => " UART 维护写 ",
                        luatos_flash::f101::bootloader::BootloaderChannel::Fel => " USB FEL ",
                    },
                    update.reason
                ),
                None => println!("  Bootloader: 未改动（UART 能力足够）"),
            }
```

- [ ] **Step 6: `main.rs` 帮助文案**

`FlashCommands::Bootloader` 的 `port` 帮助改为：

```rust
        /// 目标串口（给出则先尝试 UART 维护写，失败降级 FEL；省略则只走 USB FEL）
```

`main.rs` 里 `flash_bootloader_allows_omitting_target_port` 测试保持不变（仍然允许省略 `--port`）。

- [ ] **Step 7: 跑测试**

Run: `cargo test -p luatos-cli --lib f101`
Expected: PASS。

- [ ] **Step 8: 提交**

```bash
git add crates/luatos-cli/src/reset_args.rs crates/luatos-cli/src/cmd_flash.rs crates/luatos-cli/src/main.rs
git commit -m "feat(cli): 新增 --update-bootloader 并统一 flash bootloader 通道"
```

---

### Task 8: 文档与 CHANGELOG

**Files:**
- Modify: `docs/f101-flash-protocol.md`
- Modify: `docs/models/f101s3.md`
- Modify: `CHANGELOG.md`

- [ ] **Step 1: 更新 `docs/f101-flash-protocol.md`**

把分区表小节改成六段（删除 `reserved` 行，`kv` 改 `0xFF0000`/`0x010000`，`littlefs` 改 `0xC20000`/`0x3D0000`），并把 Bootloader 更新相关描述改成：

```markdown
## Bootloader 更新

S3 与 S4 走同一份流程，没有型号差异：

1. 握手成功后一次性全量比对 `PARTINFO` 与包内 `partitions.json`（任一分区 offset/size 不符或缺项即判定需要更新）。
2. 需要更新且已授权（`--update-bootloader`，或显式执行 `flash bootloader`）时，先发 `MAINTAIN(4)` 做 UART 维护写。
3. UART 维护写失败（设备侧或通信问题）时探测 FEL 设备；已枚举到就直接写，否则进入 FEL 模式（控制器 CH EN/FEL 序列，或人工按住 FEL 复位）后写 Bootloader。
4. 主机侧校验失败（包内 SHA-256、容量、eGON 结构）直接报错，不写 Bootloader 也不碰 FEL。
5. 写完松开 FEL、复位回 UART 重新握手并重新比对；仍不一致时报错停下，不再二次写入。

`flash bootloader` 省略 `--port` 时没有 UART 会话，直接从第 3 步开始。
```

- [ ] **Step 2: 更新 `docs/models/f101s3.md`**

把分区表改成六段，并删除「S4 需设备预装 Bootloader、本工具不写」这类型号差异描述，统一写成与上面一致的更新流程。

- [ ] **Step 3: 写 CHANGELOG**

在 `CHANGELOG.md` 顶部未发布小节加入：

```markdown
- F101：S3/S4 刷机逻辑完全统一，删除 S4 的 FEL 禁令；握手后全量比对 `PARTINFO`，需要更新 Bootloader 时先走 UART 维护写，失败再探测/进入 FEL 刷写；新增 `--update-bootloader` 授权开关；`flash bootloader` 统一走同一流程。
- F101：适配 SDK 2026-12-04 的六段分区表（`littlefs` 0xC20000/3904 KiB、`kv` 末尾 0xFF0000/64 KiB，移除 `reserved`）。
```

- [ ] **Step 4: 提交**

```bash
git add docs/f101-flash-protocol.md docs/models/f101s3.md CHANGELOG.md
git commit -m "docs(f101): 同步六段分区表与 Bootloader 双通道更新流程"
```

---

### Task 9: 全量验证

**Files:** 无改动（只验证）

- [ ] **Step 1: 跑三个 crate 的测试**

Run:
```bash
cargo test -p luatos-soc
cargo test -p luatos-flash
cargo test -p luatos-cli
```
Expected: 全部 PASS。

- [ ] **Step 2: clippy**

Run: `cargo clippy --all-targets -- -D warnings`
Expected: 无告警。若有 `clippy::bool_assert_comparison` 等，按提示改成 `assert!(!...)` 形式。

- [ ] **Step 3: 格式检查**

Run: `cargo fmt --all -- --check`
Expected: 无差异（有则 `cargo fmt --all` 后提交）。

- [ ] **Step 4: 确认工作区干净**

Run: `git status --short`
Expected: 只有本计划新增/修改的文件被提交，无遗留未跟踪文件（`.acl-recovery/`、`.hzv-eval/`、`.workbuddy/`、`weixin/` 是仓库原有的未跟踪目录，不要动）。

- [ ] **Step 5: 提交（如有格式修正）**

```bash
git add -u
git commit -m "style: 格式化与 clippy 修正"
```

---

## 自审记录

- 规格覆盖：判定（Task 4）、全量比对（Task 4/5）、授权（Task 5/7）、UART 维护写（Task 3）、FEL 探测与进入（Task 5 Step 8）、失败分类（Task 4）、回连后不再二次写（Task 5 Step 12）、S4 统一（Task 6）、`flash bootloader` 统一（Task 5 Step 11 + Task 7）、报告（Task 5/7）、文档（Task 8）、既有红灯与夹具（Task 1/2）。
- 类型一致性：`UpdateReason`/`LayoutDiff`/`HandshakeState`/`Fallback`/`BootloaderChannel`/`UpdateOutcome` 在 Task 4 定义，Task 5/7 只引用不改名；`HostRejected` 在 Task 3 定义，Task 4 的 `classify` 依赖它。判定用的状态类型特意叫 `HandshakeState`，避免与 `uart::LoaderState`（STATUS 查询结果）撞名。
- 已知取舍：`flash bootloader` 省略 `--port` 时没有 UART 会话，直接走 FEL（保持 CLI 兼容，S3/S4 行为一致）；该取舍已在规格的「回连」与本计划 Task 7 Step 6 的帮助文案中写明。
