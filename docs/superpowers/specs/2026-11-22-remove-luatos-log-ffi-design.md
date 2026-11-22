# 移除 luatos-log-ffi 设计

日期：2026-11-22

状态：设计已批准，移除实现与自动化回归完成

## 目标

彻底移除 `luatos-log-ffi` 功能，在后续版本中不再构建、发布或维护 SOC 日志 C ABI。随后继续实施日志口 IP 抓包与 PCAPNG 功能。

## 移除范围

- 删除 `crates/luatos-log-ffi/` 整个目录，包括 Rust cdylib、C 头文件、C/Python 示例和 ABI 测试。
- 删除 `docs/luatos-log-c-abi.md`。
- 从根 `Cargo.toml` 的 workspace members 删除 `crates/luatos-log-ffi`，通过 Cargo 更新 `Cargo.lock`。
- 从 `.github/workflows/release.yml` 删除所有 FFI 构建、头文件/示例复制、压缩包、artifact 上传和 macOS universal dylib 步骤，保留 `luatos-cli` 的发布流程。
- 从 `.codecov.yml`、`.github/copilot-instructions.md`、项目说明中移除对应条目，并同步 workspace crate 数量。
- 删除 README 的 C 共享库章节，以及 `docs/luatos-cli-usage.md` 中“发布包包含 C 共享库”的描述。
- 在 CHANGELOG 当前版本记录移除；历史条目保持原样，不改写历史。
- 不修改未跟踪的 `.workbuddy/`、`.hzv-eval/` 等目录。

## 保留范围

- `crates/luatos-log` 及其中的 SOC 日志解码器、公开数据类型和测试继续保留。
- `luatos-cli` 的文本/二进制日志功能不受影响。
- 原 IP 抓包设计中的 `SocLogDecoder::feed()` 兼容封装继续保留，目的是减少现有 CLI 调用方改动，不再以 FFI 兼容为理由。

## 方案取舍

采用彻底移除。仅停止发布会继续保留本地 ABI 维护成本；仅标记废弃则没有完成用户要求的移除目标。

## 验证

- Cargo metadata 的 workspace 包列表不再包含 `luatos-log-ffi`。
- Release workflow 不再引用 `luatos-log-ffi`、`luatos_log_ffi`、`pySoclogAnalyze` 或 FFI 动态库产物。
- 除历史 CHANGELOG 和本设计/计划存档外，受维护的构建与使用文档不再提供 C ABI。
- `cargo test --workspace`、`cargo fmt --all -- --check`、`cargo clippy --workspace -- -D warnings` 全部通过。
- `luatos-cli` 的 Release 构建保持通过。
