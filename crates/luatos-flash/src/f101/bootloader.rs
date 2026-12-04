//! F101 Bootloader 更新：判定、失败分类与 UART→FEL 编排。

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
    /// 设备上报的 (offset, size)；`None` 表示 `PARTINFO` 里没有这一项，
    /// 或包内分区名不在协议映射表里（如旧包的 `reserved`），设备无从报告。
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
///
/// 能力检查先于几何比对：加载器缺能力时 `PARTINFO` 不可信（调用方可能按空表处理）。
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
                    Some((offset, size)) => format!("{} 设备 0x{offset:X}+0x{size:X} / 包 0x{:X}+0x{:X}", diff.name, diff.expected.0, diff.expected.1),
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
        let text = describe(&reason);
        match reason {
            UpdateReason::LayoutMismatch(diffs) => {
                assert_eq!(diffs.len(), 1);
                assert_eq!(diffs[0].name, "kv");
                assert_eq!(diffs[0].expected, (0xFF_0000, 0x1_0000));
                assert_eq!(diffs[0].actual, Some((0xE7_0000, 0x1_0000)));
            }
            other => panic!("期望 LayoutMismatch，实际 {other:?}"),
        }
        assert!(text.contains("kv 设备 0xE70000+0x10000 / 包 0xFF0000+0x10000"), "{text}");
    }

    #[test]
    fn missing_entry_and_short_partinfo_are_mismatches() {
        let Some(package) = package_or_skip() else { return };
        let info = hello(CAP_PARTITION);
        let mut short = entries_from(&package);
        short.truncate(3); // 只保留 app/script/kv：包内后续分区全部缺项
        let reason = assess(&package, HandshakeState::Ready { hello: &info, partinfo: &short }, CAP_PARTITION).expect("应当需要更新");
        match reason {
            UpdateReason::LayoutMismatch(diffs) => {
                assert!(!diffs.is_empty());
                assert!(diffs.iter().all(|diff| diff.actual.is_none()), "缺项时 actual 必须是 None：{diffs:?}");
            }
            other => panic!("期望 LayoutMismatch，实际 {other:?}"),
        }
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
        // 几何**也**不一致：能力不足必须优先于它。
        let mut entries = entries_from(&package);
        entries[partition_id("kv").unwrap() as usize] = entry(0xE7_0000, 0x1_0000);
        let info = hello(0);
        let reason = assess(&package, HandshakeState::Ready { hello: &info, partinfo: &entries }, CAP_PARTITION).expect("应当需要更新");
        assert!(
            matches!(reason, UpdateReason::MissingCapabilities(ref missing) if missing == &["分区读写"]),
            "能力不足优先于几何不一致，实际 {reason:?}"
        );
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
        // 文本里带「主机侧校验失败」但类型不在错误链里：必须仍判设备侧（防住按文本匹配的实现）。
        let text_only = anyhow::anyhow!("外层上下文").context(format!("{host:#}"));
        assert_eq!(classify(&text_only), Fallback::Fel, "判据是类型而不是错误文本");
    }

    #[test]
    fn unauthorized_message_names_the_flag() {
        let message = unauthorized_message(&UpdateReason::NoLoader);
        assert!(message.contains("--update-bootloader"), "{message}");
    }
}
