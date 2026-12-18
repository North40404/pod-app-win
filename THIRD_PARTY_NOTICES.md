# 第三方组件与许可

本仓库包含以下随源码分发的第三方组件。构建产物或安装包分发时，必须同时保留对应的许可与声明文件。

| 组件 | 位置 | 许可 / 义务 |
|---|---|---|
| `latex-rust 3.0.3`（含本地 CJK overlay 补丁） | `vendor/latex-rust/` | **MIT OR Apache-2.0**。保留 `LICENSE-MIT`、`LICENSE-APACHE`、`NOTICE`。 |
| STIX Two Math 字体 | `vendor/latex-rust/fonts/stix-two-math/` | **SIL Open Font License 1.1**。保留 `OFL.txt`；STIX 是 IEEE 商标，不得暗示官方认可。 |
| `dvipsnames.tsv` 颜色数据 | `vendor/latex-rust/data/dvipsnames.tsv` | **LPPL-1.3c or later**。文件头含许可声明，随文件保留。 |

其余通过 Cargo 解析的依赖按各自 crate 的许可分发；精确版本见 `Cargo.lock`。发布前如新增第三方代码/字体/数据，请同步更新本文件与发布门禁中的「许可证齐全」项。
