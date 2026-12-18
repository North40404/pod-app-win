# vendor/latex-rust — 公式引擎 vendor 记录

> 本目录是 `latex-rust 3.0.3` 的本地 vendor 副本，供 `pod-math` 通过根 workspace
> 的 `[patch.crates-io]` 引用。**升级/排障前先读完本文件**；升级流程见
> [`../../pod-math/README.md`](../../pod-math/README.md) §8。

## 1 上游信息

| 项 | 值 |
|---|---|
| crate | `latex-rust` **3.0.3** |
| 上游仓库 | <https://github.com/jscarr64/latex-rust>（tag 3.0.3） |
| 许可证 | Rust 源码 **MIT OR Apache-2.0**；内嵌 STIX Two Math **OFL 1.1**；`data/dvipsnames.tsv` **LPPL-1.3c or later**（详见 §5） |
| edition / rust-version | 2021 / **1.99**（本机 rustc 1.100.1 满足） |
| 源码来源 | 离线缓存 `tmp/build-cache/cargo/home/registry/src/rsproxy.cn-*/latex-rust-3.0.3`（crates.io 发布包，`.cargo-ok` 已剔除） |
| 复制日期 | 2026-12-13（task-77） |
| 本地补丁 | 2026-12-13（task-79）CJK overlay 补丁，见 §3.1 |
| 依据 | `docs/pod-app/rust-rewrite/desktop/08-latex-rust-spike.md` §3.2、§8；`03-富内容与公式.md` §9.1（D-76-1） |

## 2 复制范围

保留发布包全部内容（便于跑上游金样与核对契约）：

- `src/`、`tests/`（60 个 test target）、`benches/`、`golds/`、`documents/`、`data/`、`fonts/`
- `LICENSE-MIT`、`LICENSE-APACHE`、`NOTICE`、`README.md`、`CHANGELOG.md`、`CONTRIBUTING.md`
- 上游 `Cargo.lock`、`Cargo.toml.orig`（仅供追溯，path 依赖时 cargo 忽略它们）
- 剔除：`.cargo-ok`（registry 解包标记）

## 3 改动清单（与上游发布包的差异 = 2 行 Cargo.toml + CJK overlay 补丁 + 自定义 MathParams 布局入口）

由于上游对 `egui`/`epaint` 使用**精确 pin**（`=0.36.2`），下游无法用版本区间放宽，
必须 vendor（08 §0-5）。本仓 `P2` 锁定 egui **0.38**（U-01），spike 实测 0.38 源码级
兼容、0 处 Rust 修补（08 §3.2）。`Cargo.toml` 改动：

```diff
 [dependencies.egui]
-version = "=0.36.2"
+version = "0.38"
 [dependencies.epaint]
-version = "=0.36.2"
+version = "0.38"
```

- `"0.38"` 语义 = `>=0.38.0,<0.39`，实际由根 `Cargo.lock` 锁定 **egui/epaint 0.38.0**。
- `[[test]]`、features、`skrifa = "=0.39.0"`、optional `tiny-skia`、dev-dependencies
  （proptest/tempfile）**全部保持原样**。（离线集成路径不启用 `png` feature、不解析
  这些可选/测试依赖；`cargo check/test -p pod-math` 已验证，见 §4。）
- 未删除任何 feature/文件，便于随时对齐上游；新增文件只有 `VENDOR.md`（本文件）。

### 3.1 CJK overlay 补丁（task-79，D-76-2）

**目的**：STIX Two Math 单 face 无 CJK 字形，`\text{中文}` 原本在布局期报
`missing glyph`。补丁在文字/数学排版路径把 CJK 字符排成 **1 em 宽占位盒**
（`width = 1 em × style_scale`，高度 88 % / 深度 12 %），并在 egui 后端转为
`TextOverlay { text, x, y, size_px, color }` 交给宿主用系统中文字体补画；
非 CJK 字符路径**逐字节保持原样**。SVG/PNG 后端对占位盒仍返回
`FontError::MissingGlyph`（不伪造字形），上游金样输入不含 CJK，输出不变。

改动文件（全部为最小增量，未重排既有逻辑）：

| 文件 | 改动 |
|---|---|
| `src/font/mod.rs` | 新增 `pub(crate) fn is_cjk(char) -> bool`（Unicode CJK/假名/谚文/全半角区段；emoji 不算） |
| `src/layout/mod.rs` | 新增 `pub(crate) const CJK_PLACEHOLDER_GLYPH_ID: u16 = u16::MAX`（真实字形 id 不可达）；`BoxContent::Glyph` 文档说明占位语义（变体本就 `#[non_exhaustive]`，API 不变） |
| `src/layout/engine.rs` | `Engine::glyph()` 在查字形前先判 `is_cjk` → 返回占位 `MathBox`；新增 `cjk_placeholder()` 构造器。所有文字路径（`\text`/`\operatorname`/裸中文 atom）共用该入口 |
| `src/render/egui/emit.rs` | `shapes()` 内部改为 `shapes_impl(..., overlays: Option<&mut Vec<TextOverlay>>)`；遇到占位盒时收集 `TextOverlay`（`x`=单元格左缘、`y`=基线、`size_px`=em×style scale、`color`=当前 fill） |
| `src/render/egui/mod.rs` | 新增 `pub struct TextOverlay`、`pub fn shapes_with_overlays()`、`pub fn latex_to_shapes_with_overlays()`（消费 `BoxContent::Glyph` 的 egui 路径） |
| `src/lib.rs`、`src/render/mod.rs` | re-export 上述新 API（旧 `shapes`/`latex_to_shapes` 行为不变：CJK 仍报错，不静默丢字） |

**兼容性**：既有公开 API 签名/语义不变（`shapes` 只是内部转调）；`BoxContent` 无新增
变体；`CJK_PLACEHOLDER_GLYPH_ID`、`is_cjk` 均 `pub(crate)`。`latex_to_shapes` 遇到
CJK 仍返回 `Error::Font`（不伪造），需要 CJK 的调用方改用 `*_with_overlays`。

**不变量**：`ScriptAlternate`/`italic_correction`/SVG/PNG 的既有逻辑未触碰；
非 CJK 布局输出的 `MathBox`/`Shape` 与补丁前完全一致（金样安全）。

### 3.2 `MathParams` 自定义布局入口（task-90，D-77）

**目的**：`pod-math` 的清晰度档需要覆盖两个 OpenType MATH 常量——角标比例
（`script_percent_scale_down` / `script_script_percent_scale_down`）与规则线线宽
（`fraction/radical/overbar/underbar_rule_thickness`）——而不改字体、不影响旧入口。
上游 `layout_with_em_size_pt` 内部固定用 `MathParams::from_font(font)`，无法从外部覆盖。

改动文件（全部为增量，旧 API/旧行为逐字节不变）：

| 文件 | 改动 |
|---|---|
| `src/layout/engine.rs` | `layout_impl` 增加 `params: Option<&MathParams>` 参数（`None` = 旧行为，内部 `from_font`）；新增 `pub fn layout_with_em_size_pt_and_params(node, font, style, em_size_pt, params)`（公开、带文档） |
| `src/layout/mod.rs`、`src/lib.rs` | re-export 新函数 |

**兼容性**：既有 5 个 `layout*` 入口全部传 `None`，输出与上游 3.0.3 一致；新入口只在
调用方显式传 `params` 时生效。上游金样/`tests`（联网跑时）不含新入口，不受影响。

**调用方**：`pod-math/src/engine.rs::math_params()` 从 `MathParams::from_font` 克隆后按
`FormulaStyle` 覆盖上述字段，再调新入口。`POD_MATH_STYLE=legacy` 时覆盖值 = STIX 原值
（70/55 %、线宽 ×1.0），即旧观感。


## 4 本仓验证（离线）

task-79 补丁后重跑（2026-12-13）：

| 检查 | 结果 |
|---|---|
| `cargo check -p pod-math --offline` | ✅ 通过（vendor 作为 path 依赖随 `pod-math` 编译；egui 0.38 特性） |
| `cargo test -p pod-math`（debug） | ✅ **60 项全绿**：lib 7 / cache 9 / cjk 12 / color 6 / corpus50 3 / fallback 10 / perf 2 / render 6 / doctest 5 |
| `cargo test -p pod-math --release` | ✅ 全绿（含 50 语料 50/50、release 性能门禁） |
| `cargo clippy -p pod-math --all-targets -- -D warnings` | ✅ 无警告 |
| `cargo fmt -p pod-math -- --check` | ✅（vendor 内改动文件用对应 toolchain 的 `rustfmt --edition 2021 --config skip_children=true` 校验为 0 diff） |
| `cargo check -p pod-math --offline`（含 CJK 补丁编译） | ✅ |
| CJK 补丁专项 | `\text{中文}` / `\text{a中文b}` / 分式/上下标/矩阵/`\operatorname`/裸中文/`\textcolor` 全绿（`pod-math/tests/cjk.rs`） |
| 上游自身金样测试 | 本任务未跑（离线缺 proptest=1.5.0 / tempfile=3.14.0 / tiny-skia）；补丁只新增 CJK 分支，非 CJK 布局与发射代码路径未改，金样输入不含 CJK（08 §3.5 历史结果 158 passed / 5 fixture 缺失不受影响） |

> 注：CJK 补丁不改 `pod-math` 的 `FONT_REV`——字体与引擎版本未变，CJK 内容已在
> 缓存键（规范化 LaTeX）内；旧进程若缓存过 CJK 失败结果，重启即恢复（失败缓存不落盘）。

task-90（D-77，2026-12-13）新增 §3.2 入口后复跑：

| 检查 | 结果 |
|---|---|
| `cargo check -p pod-math --offline --all-targets` | ✅ |
| `cargo test -p pod-math`（debug / release） | ✅ **80 项全绿**（lib 17 / cache 9 / cjk 12 / clarity 9 / color 6 / corpus50 3 / fallback 10 / perf 2 / render 6 / doctest 6） |
| `cargo clippy -p pod-math --all-targets -- -D warnings` / `cargo fmt -p pod-math -- --check` | ✅ 0 警告 / 0 diff |
| 上游金样 | 仍未跑（离线缺 dev-deps）；新入口是**新增函数**，旧入口传 `None` 行为不变 |
| 与 registry 上游 3.0.3 的 `engine.rs` diff | 仅 CJK 补丁 + §3.2 新函数，无其它改动（task-90 恢复时逐行核对） |


## 5 许可证与分发义务（D-76-5 / 08 §2.5）

本目录必须随产品分发保留：`LICENSE-MIT`、`LICENSE-APACHE`、`NOTICE`、
`fonts/stix-two-math/OFL.txt`（STIX 是 IEEE 商标），以及 `data/dvipsnames.tsv`
文件头的 LPPL 声明。安装包的「第三方许可」页需包含同样内容（P2 打包 checklist）。
CJK overlay 补丁不新增/修改字体数据，**不引入新的许可义务**（中文字形由宿主系统
字体提供，不随包分发）。

## 6 升级流程（摘要）

1. 取新版本 crates.io 包（或上游 tag），替换本目录内容（保留本 `VENDOR.md`）。
2. 按 §3 重打 `egui`/`epaint` pin（如上游已放宽，则无需补丁并记录）。
3. **重放 §3.1 的 CJK overlay 补丁与 §3.2 的 `layout_with_em_size_pt_and_params` 入口**
   （先确认上游是否已支持 CJK/font fallback、或已允许传入自定义 `MathParams`；若已支持，
   删除对应补丁并同步 `pod-math` 适配层）。
4. 升级 `pod-math/Cargo.toml` 的 `latex-rust` 版本要求（须与目录内 `package.version` 一致）。
5. **`pod-math/src/engine.rs` 的 `FONT_REV` +1**（字体/引擎修订进缓存键）。
6. 跑 `cargo test -p pod-math`（含 50 语料/回退/颜色/缓存/性能），并在联网环境跑
   上游金样：`cargo test --features egui --manifest-path vendor/latex-rust/Cargo.toml`。
7. 回归 `docs/pod-app/rust-rewrite/desktop/03-富内容与公式.md` §9.7 验收项，回写
   本文档与 `08` 的版本指针。
