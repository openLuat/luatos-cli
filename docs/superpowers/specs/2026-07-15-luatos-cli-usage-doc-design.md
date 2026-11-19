# luatos-cli 使用文档(对外发布)设计

日期:2026-07-15
状态:已获用户批准

## 背景与目标

luatos-cli 的 README 面向开发者,信息密度高。需要一份面向普通用户的中文使用文档,发布到合宙资料中心(luatos-doc-pool 的 root 站点),并在本仓库 `docs/` 存档作为规格来源。

## 产物与流转

1. 存档:`docs/luatos-cli-usage.md`(本仓库,规格来源)
2. 拷贝:`D:\github\luatos-doc-pool\docs\root\docs\common\luatos_cli.md`(贴合 common 目录 `luatos_xxx.md` 命名惯例)
3. 导航:`D:\github\luatos-doc-pool\docs\root\mkdocs.yml` 的"LuatOS开发工具大全"分区末尾新增 `20 luatos-cli 命令行工具: common/luatos_cli.md`

## 内容结构(单文件、场景驱动)

1. luatos-cli 是什么(定位:命令行刷机/日志/升级包工具,兼提 AI 自动化场景)
2. 获取与安装(LuaTools 资源下载、CDN 备用、GitHub Releases、cargo 自建)
3. 快速上手(连板子 → 刷固件 → 看日志:`serial list` → `soc info` → `flash run` → `log view`)
4. 场景章节:全量刷机 / 只刷脚本 / 看日志 / FOTA 升级包制作 / 固件包查看与修改 / 资源分区与任意地址读写(低阶警示)/ 闭环测试与 trun / HZV 视频转换(简要)/ 其他工具(项目、doctor、guide 简表)
5. 实用功能(`guide models`、`--port auto`、`--format json|jsonl`)
6. 型号支持对照表(浓缩 README 矩阵)
7. 常见问题(多板卡选端口、脚本超容量、BOOT 键等)

## 写作约束

- 全中文;命令用代码块,每条配"什么时候用";参数只讲常用,细节指向 `--help`
- 事实以 README、docs/models/* 与 clap 命令定义(`crates/luatos-cli/src/main.rs`)核对为准,不杜撰参数
- 暂不配截图

## 验证

- 文档内命令与 `luatos-cli <cmd> --help` 输出抽样核对
- mkdocs.yml nav 引用的文件存在、缩进正确
- 存档与拷贝两份内容一致

## 边界与假设

- 不修改任何代码
- 不执行 git commit(设计文档仅落盘)
- 不再走单独的实现计划环节:用户指令(输出文档 → 存档 → 拷贝 → 改 mkdocs.yml)本身即完整实施清单
