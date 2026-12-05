//! F101 Bootloader 更新：判定、失败分类与 UART→FEL 编排。

use anyhow::Result;
use luatos_soc::F101Package;

use crate::f101::uart::{partition_id, HelloInfo, HostRejected, PartitionInfo};
use crate::f101::workflow::{missing_capabilities, NorWrite};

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
    // `NoLoader` 没有串口加载器会话，没有 UART 维护写可试：措辞不能许诺「先 UART」。
    let how = match reason {
        UpdateReason::NoLoader => "没有可用的串口加载器会话，将直接走 USB FEL",
        _ => "先 UART 维护写，失败自动降级 FEL",
    };
    format!(
        "F101 需要更新 Bootloader（{}）：加 --update-bootloader 授权更新（{how}），或改用 `flash bootloader`",
        describe(reason)
    )
}

/// 更新 Bootloader：UART 维护写优先，失败降级 FEL；成功后回连并重新判定。
///
/// `NoLoader`（或没有目标串口）时没有可用的 UART 会话，直接从 FEL 探测开始。
pub(crate) fn update(session: &mut crate::f101::workflow::Session<'_>, reason: &UpdateReason, image: &[u8]) -> Result<UpdateOutcome> {
    session.emit(0.0, &format!("更新 Bootloader（{}）", describe(reason)));
    // 两条通道都失败时的措辞要如实区分「试过 UART」与「根本没有 UART 会话」。
    let uart_attempted = session.loader.is_some();
    let mut uart_write_failed = false;

    if session.loader.is_some() {
        match session.write_bootloader_over_uart(image) {
            Ok(report) => {
                session.emit(0.0, "Bootloader 已通过 UART 维护写更新，重新握手核对");
                // 旧 Bootloader 是 115200 握手，包内的新 Bootloader 可能是 6000000；
                // 回连必须按新包的 download.bootloader_br，否则一定收不到 HELLO。
                session.adopt_package_loader_baud();
                match session.reconnect_loader() {
                    Ok(()) => {
                        // 握手成功：能力够不够、几何一致不一致都交给 assess，避免被误判成
                        // 「回连握手失败」而再擦写一次 Bootloader。
                        if let Some(still) = session.reassess()? {
                            anyhow::bail!("UART 更新 Bootloader 后加载器仍不满足要求（{}）：不再二次写入，请人工检查设备", describe(&still));
                        }
                        return Ok(UpdateOutcome {
                            channel: BootloaderChannel::Uart,
                            readback_verified: report.nor_readback_verified,
                        });
                    }
                    Err(error) => {
                        session.emit(0.0, &format!("UART 更新后重新握手失败（{error:#}），降级到 FEL"));
                    }
                }
            }
            Err(error) => match classify(&error) {
                Fallback::Abort => {
                    return Err(error.context("F101 Bootloader 未写入任何字节，也不降级 FEL"));
                }
                Fallback::Fel => {
                    uart_write_failed = true;
                    session.emit(0.0, &format!("UART 维护写 Bootloader 失败（{error:#}），降级到 FEL"));
                }
            },
        }
    }

    // FEL 通道失败时按「谁的问题」和「NOR 是否已经开始擦写」分流，避免贴假告警。
    let fel_result = session.flash_bootloader_via_fel(image);
    let nor_write = session.nor_write();
    fel_result.map_err(|error| {
        // `hint`：FEL 访问本身失败时最可能的原因是触点没松开（见 `FEL_RELEASE_HINT`）。
        let (note, hint) = match classify(&error) {
            // 主机侧校验（包/镜像结构）：硬件根本没被碰。
            Fallback::Abort => (Some(HOST_REJECTED_NO_WRITE.to_string()), false),
            // 还没开始擦写（用户取消、探测/进入 FEL 失败）：NOR 里的 Bootloader 没被动过。
            Fallback::Fel if nor_write == NorWrite::NotStarted => (None, true),
            // 写完之后的松弛失败（例如松开 FEL 触点失败）：NOR 里已经是新 Bootloader。
            Fallback::Fel if nor_write == NorWrite::Completed => (Some(BOOTLOADER_WRITTEN_NO_UART.to_string()), false),
            // 擦写过程中失败：两条通道都没能完成更新，NOR 里的 Bootloader 可能不完整。
            Fallback::Fel => (Some(both_channels_failed_note(uart_attempted, uart_write_failed)), true),
        };
        let error = match note {
            Some(note) => error.context(note),
            None => error,
        };
        if hint {
            error.context(FEL_RELEASE_HINT)
        } else {
            error
        }
    })?;
    if session.target_port().is_empty() {
        // 没有目标串口：无法回连核对，FEL 的整包读回 SHA-256 就是唯一证据。
        return Ok(UpdateOutcome {
            channel: BootloaderChannel::Fel,
            readback_verified: true,
        });
    }
    // 只回连、不做能力门禁：能力仍缺要由下面的 assess 报出来，不能报成「重新握手失败」。
    // 走到这里 FEL 已经写完并整包读回校验过，不能再说「FEL 也未成功」。
    // FEL 只写 NOR，回连时的握手速率由包内新 Bootloader 的 download.bootloader_br 决定。
    session.adopt_package_loader_baud();
    session.reconnect_loader().map_err(|error| error.context(BOOTLOADER_WRITTEN_NO_UART))?;
    if let Some(still) = session.reassess()? {
        anyhow::bail!("FEL 更新 Bootloader 后加载器仍不满足要求（{}）：不再二次写入，请人工检查设备", describe(&still));
    }
    Ok(UpdateOutcome {
        channel: BootloaderChannel::Fel,
        readback_verified: true,
    })
}

/// FEL 访问失败时最可能的补救办法：触点没松开，NOR 片选被短路，读回全是 0。
const FEL_RELEASE_HINT: &str = "若刚通过人工方式进入 FEL，请先松开 FEL 触点再重试：FEL 会短路 NOR 片选，JEDEC ID 会读成 0x000000";

/// 主机侧校验失败：镜像/包有问题，硬件没有被碰。
const HOST_REJECTED_NO_WRITE: &str = "F101 Bootloader 未写入任何字节：固件包/镜像校验未通过，设备没有被改动";

/// FEL 已经写入并读回校验通过，但设备没有回到串口加载器。
const BOOTLOADER_WRITTEN_NO_UART: &str = "Bootloader 已写入成功，但设备没有回到串口加载器：设备可能已无法从 NOR 启动，需要按住 FEL 上电后重试";

/// **FEL 写入本身失败**时的收尾说明：必须点明设备可能已经无法从 NOR 启动。
///
/// 只用于 FEL 没写成的场景；试过 UART 与根本没有 UART 会话不能混为一谈，
/// `uart_write_failed` 再区分「维护写失败」与「维护写成功但回连失败」。
/// FEL 写成功、只是设备没回到 UART 时用 [`BOOTLOADER_WRITTEN_NO_UART`]。
fn both_channels_failed_note(uart_attempted: bool, uart_write_failed: bool) -> String {
    let what = match (uart_attempted, uart_write_failed) {
        (true, true) => "UART 维护写与 FEL 均未成功",
        (true, false) => "UART 维护写之后回连失败，FEL 也未成功",
        (false, _) => "没有可用的 UART 会话，FEL 更新未成功",
    };
    format!("{what}：设备可能已无法从 NOR 启动，需要按住 FEL 上电")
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
    fn unauthorized_message_names_the_flag_and_the_available_channel() {
        // 没有串口加载器会话：不能许诺「先 UART 维护写」。
        let no_loader = unauthorized_message(&UpdateReason::NoLoader);
        assert!(no_loader.contains("--update-bootloader"), "{no_loader}");
        assert!(no_loader.contains("直接走 USB FEL"), "{no_loader}");
        assert!(!no_loader.contains("先 UART 维护写"), "没有会话就不能许诺先走 UART：{no_loader}");

        // 有能力/布局触发时仍有 UART 会话可试，提示必须说明先走维护写。
        let layout = unauthorized_message(&UpdateReason::LayoutMismatch(Vec::new()));
        assert!(layout.contains("先 UART 维护写"), "{layout}");
        assert!(!layout.contains("直接走 USB FEL"), "{layout}");
    }
}
