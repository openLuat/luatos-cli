use clap::Args;
use luatos_flash::f101::workflow::{DEFAULT_EN_CHANNEL, DEFAULT_FEL_CHANNEL};
use luatos_flash::f101::F101Options;

/// F101 的 `--fel-device` 缺省值：交给 FEL 自动挑选唯一的 1F3A:EFE8 设备。
pub const F101_FEL_DEVICE_AUTO: &str = "auto";

/// Shared reset arguments — can be flattened into any subcommand that needs
/// to reset the device via RTS before starting its main operation.
///
/// F101 不走 RTS：复位/进入 FEL 由光耦控制器的 EN/FEL 通道完成，因此这里同时承载
/// `--control-port`/`--en-channel`/`--fel-channel`/`--fel-device` 四个扁平参数。
/// 其余芯片族忽略这些字段，行为保持不变。
#[derive(Args, Debug, Clone)]
pub struct ResetArgs {
    /// Send RTS reset pulse before starting the operation
    #[arg(long)]
    pub rts_reset: bool,

    /// RTS reset pulse width in milliseconds
    #[arg(long, default_value = "100")]
    pub rts_reset_ms: u64,

    /// Wait time after reset for the device to boot (milliseconds)
    #[arg(long, default_value = "500")]
    pub boot_wait_ms: u64,

    /// F101: 外部光耦控制器串口（9600 8N1，用于自动 EN 复位/进入 FEL）；省略则按人工提示操作
    #[arg(long)]
    pub control_port: Option<String>,

    /// F101: 控制器 EN 通道（核心电源）
    #[arg(long, default_value_t = DEFAULT_EN_CHANNEL)]
    pub en_channel: u8,

    /// F101: 控制器 FEL 通道
    #[arg(long, default_value_t = DEFAULT_FEL_CHANNEL)]
    pub fel_channel: u8,

    /// F101: FEL 的 USB 选择器，`auto` 或 `bus:port`（如 1:2-4-2）
    #[arg(long, default_value = F101_FEL_DEVICE_AUTO)]
    pub fel_device: String,
}

impl Default for ResetArgs {
    /// 手写 Default：旧字段默认值必须与改造前逐项一致，F101 字段取通道/选择器缺省。
    fn default() -> Self {
        Self {
            rts_reset: false,
            rts_reset_ms: 100,
            boot_wait_ms: 500,
            control_port: None,
            en_channel: DEFAULT_EN_CHANNEL,
            fel_channel: DEFAULT_FEL_CHANNEL,
            fel_device: F101_FEL_DEVICE_AUTO.to_string(),
        }
    }
}

impl ResetArgs {
    /// 转换为 F101 刷机选项：控制通道与 FEL 选择器来自扁平参数，RTS 复位不参与。
    ///
    /// 速率、超时与主机时序取 [`F101Options::default`]；调用方可继续用 builder 覆盖。
    pub fn f101_options(&self, port: &str) -> F101Options {
        F101Options {
            port: port.trim().to_string(),
            control_port: self.control_port.clone(),
            en_channel: self.en_channel,
            fel_channel: self.fel_channel,
            fel_device: Some(self.fel_device.clone()),
            ..F101Options::default()
        }
    }

    /// `flash bootloader` 只走 USB FEL，不需要目标 UART。
    pub fn f101_bootloader_options(&self) -> F101Options {
        self.f101_options("")
    }

    /// Execute the RTS reset if --rts-reset is set.
    /// Opens the serial port, pulses RTS HIGH for rts_reset_ms, sets RTS LOW,
    /// closes the port, then waits boot_wait_ms for the device to boot.
    pub fn execute(&self, port: &str) -> anyhow::Result<()> {
        if !self.rts_reset {
            return Ok(());
        }
        log::info!("RTS reset {} ({}ms pulse)...", port, self.rts_reset_ms);
        luatos_serial::rts_reset_pulse(port, self.rts_reset_ms)?;
        log::info!("Reset done, waiting {}ms for device to boot...", self.boot_wait_ms);
        std::thread::sleep(std::time::Duration::from_millis(self.boot_wait_ms));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestCmd {
        #[command(flatten)]
        reset: ResetArgs,
        #[arg(long)]
        port: String,
    }

    fn parse(args: &[&str]) -> Result<TestCmd, clap::Error> {
        let mut argv = vec!["test", "--port", "COM6"];
        argv.extend_from_slice(args);
        TestCmd::try_parse_from(argv)
    }

    #[test]
    fn test_defaults() {
        let cmd = TestCmd::try_parse_from(["test", "--port", "COM6"]).unwrap();
        assert!(!cmd.reset.rts_reset);
        assert_eq!(cmd.reset.rts_reset_ms, 100);
        assert_eq!(cmd.reset.boot_wait_ms, 500);
    }

    #[test]
    fn test_rts_reset_full() {
        let cmd = TestCmd::try_parse_from(["test", "--port", "COM6", "--rts-reset", "--rts-reset-ms", "250", "--boot-wait-ms", "800"]).unwrap();
        assert!(cmd.reset.rts_reset);
        assert_eq!(cmd.reset.rts_reset_ms, 250);
        assert_eq!(cmd.reset.boot_wait_ms, 800);
    }

    #[test]
    fn test_rts_reset_missing_ms_uses_default() {
        let cmd = TestCmd::try_parse_from(["test", "--port", "COM6", "--rts-reset"]).unwrap();
        assert!(cmd.reset.rts_reset);
        assert_eq!(cmd.reset.rts_reset_ms, 100); // default
    }

    /// 旧字段默认值必须逐项不变（`Default` 与 clap 缺省都按同一套值）。
    #[test]
    fn legacy_defaults_are_unchanged() {
        let cmd = parse(&[]).unwrap();
        let default = ResetArgs::default();
        assert_eq!(cmd.reset.rts_reset, default.rts_reset);
        assert_eq!(cmd.reset.rts_reset_ms, default.rts_reset_ms);
        assert_eq!(cmd.reset.boot_wait_ms, default.boot_wait_ms);
        assert!(!default.rts_reset);
        assert_eq!(default.rts_reset_ms, 100);
        assert_eq!(default.boot_wait_ms, 500);
    }

    /// F101 专用参数：缺省通道 3/4，选择器 auto，控制口为空。
    #[test]
    fn f101_defaults_use_channels_3_and_4() {
        let cmd = parse(&[]).unwrap();
        assert_eq!(cmd.reset.en_channel, 3);
        assert_eq!(cmd.reset.fel_channel, 4);
        assert_eq!(cmd.reset.fel_device, "auto");
        assert!(cmd.reset.control_port.is_none());

        let options = cmd.reset.f101_options("COM36");
        assert_eq!(options.port, "COM36");
        assert_eq!(options.en_channel, 3);
        assert_eq!(options.fel_channel, 4);
        assert!(options.control_port.is_none());
        // auto 在 workflow 校验后归一化为 None（自动挑选唯一设备）。
        assert_eq!(options.validate().unwrap().fel_device, None);
    }

    /// 显式参数覆盖缺省值，并原样进入 F101Options。
    #[test]
    fn f101_overrides_reach_options() {
        let cmd = parse(&["--control-port", "COM15", "--en-channel", "1", "--fel-channel", "2", "--fel-device", "1:2-4-2"]).unwrap();
        let options = cmd.reset.f101_options("COM36");
        assert_eq!(options.control_port.as_deref(), Some("COM15"));
        assert_eq!(options.en_channel, 1);
        assert_eq!(options.fel_channel, 2);
        let config = options.validate().expect("合法 F101 选项");
        assert_eq!(config.fel_device.as_deref(), Some("1:2-4-2"));
        assert_eq!(config.port, "COM36");
        assert_eq!(config.channels.en, 1);
        assert_eq!(config.channels.fel, 2);
    }

    /// 通道相同、非法选择器都在校验阶段报错（不碰硬件）。
    #[test]
    fn f101_invalid_channel_and_selector_are_rejected_by_validation() {
        let same = parse(&["--en-channel", "4"]).unwrap();
        assert!(format!("{:#}", same.reset.f101_options("COM36").validate().unwrap_err()).contains("不能相同"));

        let zero = parse(&["--fel-channel", "0"]).unwrap();
        assert!(zero.reset.f101_options("COM36").validate().is_err(), "通道 0 必须被拒绝");

        let bad_selector = parse(&["--fel-device", "没有冒号"]).unwrap();
        assert!(format!("{:#}", bad_selector.reset.f101_options("COM36").validate().unwrap_err()).contains("USB 选择器"));
    }

    /// `--en-channel` 只接受 u8：越界数值由 clap 直接拒绝。
    #[test]
    fn channel_args_reject_out_of_range_values() {
        assert!(parse(&["--en-channel", "256"]).is_err());
        assert!(parse(&["--fel-channel", "-1"]).is_err());
    }

    /// bootloader 模式不需要目标串口。
    #[test]
    fn f101_bootloader_options_have_no_target_port() {
        let cmd = parse(&["--control-port", "COM15"]).unwrap();
        let options = cmd.reset.f101_bootloader_options();
        assert_eq!(options.port, "");
        assert!(options.validate_bootloader_only().is_ok(), "bootloader_only 允许省略目标 UART");
        assert!(options.validate().is_err(), "普通刷机仍然要求目标串口");
    }
}
