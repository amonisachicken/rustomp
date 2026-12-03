# 生态与仓库边界（ecosystem）

> **这份文档回答一个问题：这么多仓库，谁负责什么？**
>
> 状态：**结论已定**（2026-10-27）；**拆仓已完成**，三个平台的打包工具都已落地（mac `v0.1.7`、Windows `v0.3.0`、Linux `v0.1.0`）。历史进度见 [`history/repo-split.md`](history/repo-split.md)。
> 相关决策：ADR-014（声明式构建两个平面）、ADR-015（macOS 默认 + 外部打包工具）。

---

## 1. 仓库地图

```text
                        ┌─────────────────────────────┐
                        │  rustomp（框架，本仓）        │
                        │  DSP / 器件 / MNA / 实时路径  │
                        │  代码生成 + 平台契约          │
                        └───────────┬─────────────────┘
                                    │ 被依赖（git tag）
        ┌───────────────────────────┼───────────────────────────┐
        ▼                           ▼                           ▼
┌──────────────────┐      ┌──────────────────┐      ┌────────────────────┐
│ sparklin-drive   │      │ rustomp-mac-     │      │ rustomp-box-       │
│ 参考插件（v2）    │─────►│ plugin（打包）    │      │ designer（面板）    │
│ 电路 + GUI 产物   │ 调用  │ AU/VST3/CLAP     │      │ → [ui] + PNG       │
└──────────────────┘      └──────────────────┘      └────────────────────┘
                                    ▲
                          ┌─────────┴──────────┐
                          │ rustomp-win-plugin  │  （✅ v0.3.0，VST3/CLAP + MSI）
                          │ rustomp-linux-plugin│  （✅ v0.1.0，VST3/CLAP + tar.gz）
                          └────────────────────┘

另有独立仓（不在本图数据流上）：
- rustomp-circuit-designer  **首选**原理图设计器：原理图 → `.design.json` 工程（可直读）/ `.cir` 网表
- rustomp-standalone        **独立 app 宿主**：同一份插件再出一个可独立运行的桌面程序（见 §2「契约 D」）
- sparklin-drive-legacy     冻结归档：手推实现 + 基线数据（只读参考）
```

| 仓库 | 负责 | 不负责 |
|---|---|---|
| **rustomp**（本仓） | 器件模型、MNA 装配器、实时路径、代码生成、面板契约、ngspice 对拍 | 任何平台打包、素材美术、插件身份之外的业务 |
| **rustomp-mac-plugin** | macOS 打包：AUv2 / VST3 / CLAP（universal）、clap-wrapper 补丁、签名、安装、AU 自检 | DSP、代码生成、素材 |
| **rustomp-win-plugin** | Windows 打包：VST3 / CLAP（x64 + arm64 各自产物）、MSI（系统级 / 用户级两个包）、clap-probe + pluginval + PE 架构自检 | DSP、代码生成、素材、**AU / standalone**（平台不存在 / 不在范围） |
| **rustomp-linux-plugin** | Linux 打包：VST3 / CLAP（x64 + arm64 各自产物）、可复现 tar.gz（`install.sh` + `SHA256SUMS`）、clap-probe + pluginval + ELF/ldd 自检、glibc 基线声明 | DSP、代码生成、素材、**AU / standalone**（平台不存在 / 不在范围） |
| **sparklin-drive** | 一个**完整可构建**的参考插件：电路网表、生成物、面板产物、`build.sh` | 框架代码（只通过 tag 依赖） |
| **rustomp-box-designer** | 面板编辑 → `rustomp.toml` 的 `[ui]` + 素材 PNG（零依赖浏览器端） | DSP、插件身份 |
| **rustomp-circuit-designer** | 原理图 → 工程文件 `.design.json`（**首选**，可直接导入）/ `.cir` 网表 + 指令 | 生成 Rust、打包 |
| **rustomp-standalone** | **插件 → 独立 app**：通用 `run::<P>(AppInfo)` 宿主、iced 设备设置栏（后端/设备/L&R 路由/采样率/buffer/自动重连）、CPAL 后端（CoreAudio / WASAPI / ASIO（opt-in）/ ALSA-PipeWire）、`audio.toml`/`state.toml` 持久化、三平台 app 打包脚本 | DSP、参数定义、插件自带 editor 的实现、AU/VST3/CLAP 打包（仍归三个 packer） |
| **sparklin-drive-legacy** | 冻结的历史基线（WDF 手推实现 + AB 数据） | 一切活跃开发 |

---

## 2. 四个契约（跨仓协作的全部接口）

生态里**只有这四个契约**（A/B/C 是必选，D 只在做独立 app 时用得上），改动 A/B/C 等于改公共 API：

### 契约 A：`rustomp.toml`（插件项目的清单）

```toml
[plugin] [au] [build] [circuit] [[params]] [assets] [ui] [requires]
```

- 由**插件作者**维护 `[plugin] [au] [circuit] [[params]] [requires]`；
- 由**设计器**写 `[assets]` + `[ui]`（标记块内，其余不许碰）；
- 由 `rustomp-gen` 读全部，生成 `plugin/src/generated/*.rs`；
- 由**打包工具**读 `[plugin] [au] [build]`（及 `[requires] packer`）。

规范：`docs/declarative-build.md`、`rustomp-box-designer/docs/01-contract-panel-toml.md`。

### 契约 B：打包工具的命令行与产物

```bash
<packer> <plugin_dir> --variant mono|stereo|dual --format au|vst3|clap|dmg|pkg|tarxz|msi|targz [--arch x64|arm64|both] [--install|--no-install]
# 成功：stdout 逐行 "ARTIFACT: /abs/path"（可被脚本抓取）
# 失败：非 0 退出 + 人话原因（缺 Xcode CLT / 缺 MSVC / 缺 rust target / 素材缺失…）
```

三个已落地的实现（入口都叫 `pack.sh`，参数按各自平台能力略异）：

| 实现 | 支持的 `--format` | 默认安装位置 |
|---|---|---|
| `rustomp-mac-plugin` | `au` / `vst3` / `clap` / `dmg`（用户级安装包）/ `pkg`（系统级安装包）/ `tarxz`（`.tar.xz`+`.sha256` 分发归档） | `~/Library/Audio/Plug-Ins/`（`pkg` 装 `/Library/…`） |
| `rustomp-win-plugin` | `vst3` / `clap` / `msi`（+ `--arch x64` / `arm64` / `both`） | `%LOCALAPPDATA%\Programs\Common\` |
| `rustomp-linux-plugin` | `vst3` / `clap` / `targz`（+ `--arch x64` / `arm64` / `both`、`--container`） | `~/.vst3` / `~/.clap`（`--system-install` → `/usr/local/lib/…`） |

**框架侧永远不知道平台的细节**（clap-wrapper / codesign / CMake），只知道这一行 `ARTIFACT:`。

### 契约 C：设计器导出的 `[ui]` + 素材

```toml
# >>> rustomp-box-designer … # <<<（标记块内整段替换）
[assets] panel = "assets/panel.png" …    # 素材相对项目根
[ui]     svg_width / svg_height / window_* / background / [[ui.knobs|leds|toggles|buttons]]
```

素材密度：**12 px/mm**；坐标：**毫米，浮点**；旋钮行程固定 270°（指针朝上 ⇔ 0.5）。

### 契约 D：standalone 接入（可选，`rustomp-standalone`）

一个插件要再出一个**独立 app**，只需三处改动，**DSP / 参数 / editor 零修改**：

```toml
# 1) 插件 workspace 根 Cargo.toml —— 只加可见性的 nih-plug fork（上游 ParamPtr setter 是 pub(crate)）
[patch."https://github.com/robbert-vdh/nih-plug.git"]
nih_plug = { git = "https://github.com/amonisachicken/nih-plug.git", rev = "9d988faaed8c62b7f54bd98d52ca8cdf862cb788" }

# 2) plugin/Cargo.toml
[features]
standalone = ["dep:rustomp-standalone"]
[dependencies]
rustomp-standalone = { git = "https://github.com/amonisachicken/rustomp-standalone", tag = "v0.3.0", optional = true }
[[bin]]
name = "my-effect-standalone"
path = "src/bin/standalone.rs"
required-features = ["standalone"]
```

```rust
// 3) plugin/src/bin/standalone.rs（就这几行）
fn main() {
    rustomp_standalone::run::<my_effect::MyEffect>(
        rustomp_standalone::AppInfo::from_plugin::<my_effect::MyEffect>(
            "com.example.my_effect.standalone",   // 必须与 CLAP/VST3/AU id 不同
        ),
    );
}
```

约束（细节见 `rustomp-standalone/docs/integration.md`）：

- 插件自身 `nih_plug` 的 rev **不变**（`de42101`），只加 workspace `[patch]`；
- **不要**打开 nih-plug 的 `standalone` feature / `nih_export_standalone`（那套不连输入、无设备 UI）；
- standalone 固定使用插件的 **stereo（2 in / 2 out）** layout，aux/sidechain 不启用；
- app id 只允许 `[A-Za-z0-9._-]`，且与插件格式 id 不同；
- Windows 建议给 bin 加 `#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]`。

> **框架侧尚未内置**：`rustomp-gen` 还不会生成这三处（`rustomp.toml` 的 `[standalone]`
> 段是 `rustomp-standalone` 的 FR-07 计划，v0.3.0 仍需手写 bin）。所以 standalone
> **不是** `pack.sh` 的一个 `--format`，而是插件侧的独立构建目标。

---

## 3. 依赖方向与版本约束

```text
插件项目  ──git tag──►  rustomp（框架 crates）
插件项目  ──调用────►  平台打包工具（AU / VST3 / CLAP / 安装包）
插件项目  ──可选 git tag──►  rustomp-standalone（出自己的独立 app）
设计器    ──导出────►  插件项目的 [assets]/[ui]（单向）
```

**唯一允许的循环**：打包工具需要 `rustomp-gen` 的产物，但**不需要 rustomp 的源码**（生成物入库）。

跨仓版本用 `rustomp.toml` 的 `[requires]` 显式声明，由 `rustomp-gen`（校验 `framework`）与
packer（校验 `packer`）各校验一次：

```toml
[requires]
framework = ">=0.1,<0.2"   # rustomp crates（插件 Cargo.toml 的 git tag 应对应）
packer    = ">=0.1"        # rustomp-mac-plugin / win / linux
packer_tag = "v0.1.7"      # 插件 build.sh 自动 clone 打包工具时钉的 tag（可选）
designer  = ">=0.1"        # 仅记录（用于解释 [ui] 的字段版本）
```

语法：逗号分隔的比较式（`>=` / `>` / `<=` / `<` / `=`），空串 = 不约束；
按 `major.minor.patch` 比较。新插件由模板自动带上 `framework` / `packer` 两行。
不匹配就**明确报错**，不要产出一个"能编但行为不同"的插件。

---

## 4. 文件边界（当前）

| 谁 | 拥有 | 不拥有 |
|---|---|---|
| **rustomp（本仓）** | `crates/`、`devices/`（SPICE 侧）、`template/`、`scripts/`（new-plugin / build-all / verify / 网表 / 基线）、`tools/meta`、`tools/oracle`、`tests/packer_contract.sh`、`docs/` | 平台打包、具体插件、素材美术 |
| **rustomp-mac-plugin** | macOS 构建、AUv2 包装/补丁、DMG、AU 自检 | DSP、代码生成、插件源码 |
| **rustomp-win-plugin** | Windows 构建、MSVC/PE 校验、MSI、clap-probe/pluginval | 同上 |
| **rustomp-linux-plugin** | Linux 构建、ELF/ldd、tar.gz、clap-probe/pluginval | 同上 |
| **rustomp-standalone** | 宿主主循环、音频后端（CPAL/ASIO）、iced 设备设置栏、`audio.toml`/`state.toml`、三平台 app 打包脚本 | DSP、代码生成、插件格式（AU/VST3/CLAP） |
| **插件仓**（如 sparklin-drive） | 电路值/网表、生成物、面板素材、产品身份、`src/bin/standalone.rs`（可选） | 框架代码（只通过 git tag 依赖） |

**判断标准**：提到 `clap-wrapper`、`codesign`、CMake/Logic/.component 的文件属于 mac 工具；
提到 `vcvars`、`MSVC`、`WiX`、`%LOCALAPPDATA%`、PE 的属于 win 工具；
提到 ELF/ldd/glibc/tar.gz 的属于 linux 工具。框架侧不允许出现平台专有词
（`tests/packer_contract.sh` 有断言）。

> 拆仓时的逐文件搬运清单、顺序、开工前问题已归档：
> [`history/repo-split.md`](history/repo-split.md) 与 [`history/split-plan.md`](history/split-plan.md)。

---

## 5. 拆仓状态（已完成）

| 步骤 | 结果 |
|---|---|
| 0 契约测试 + 首个 tag | ✅ `tests/packer_contract.sh` 已进 `verify.sh`；`v0.1.0` 起有 tag |
| 1 macOS 打包独立 | ✅ `rustomp-mac-plugin`（当前 `v0.1.7`） |
| 2 参考插件独立 | ✅ `sparklin-drive`（当前 `v0.1.9`，三平台 prerelease） |
| 3 原理图设计器 D0 | ✅ `rustomp-circuit-designer` |
| 4 Windows 打包 | ✅ `rustomp-win-plugin v0.3.0` |
| 5 Linux 打包 | ✅ `rustomp-linux-plugin v0.1.0` |

详细的完成标准与历史证据见 [`history/repo-split.md`](history/repo-split.md)；
配套版本见 §8。

---

## 6. 契约 B 的可执行测试

```bash
# rustomp/tests/packer_contract.sh —— 用假插件 + 假 packer 验证
#  1) 入参（plugin_dir / variant / format / arch）能被解析并透传，且导出 RUSTOMP_ROOT
#  2) 成功时 stdout 有且仅有 "ARTIFACT: <绝对路径>"
#  3) 缺打包工具时给出当前平台可执行的提示（clone 命令）
#  4) 契约 A 的最小可用性：模板带 [requires]，--get/--shell 能拿到 framework/packer
#  5) 框架侧不出现平台专属词（clap-wrapper / codesign / CMake / Logic / .component）
```

有了它，"加一个新的平台打包工具"就是**加一个符合契约的脚本**，而不是改框架。
Windows / Linux 工具（`rustomp-win-plugin v0.3.0` / `rustomp-linux-plugin v0.1.0`）就是照这条路落地的：
**框架与契约零改动**，三个平台隔着同一份 `ARTIFACT:` 输出对接。

### 6.1 发布前固定动作：隔离验证

```bash
./scripts/verify-isolation.sh            # 用各仓最新 semver tag，全新目录，跑真实构建
./scripts/verify-isolation.sh --fast     # 只出 mono 的 AU（约 3 分钟）
./scripts/verify-isolation.sh --keep     # 失败时保留工作区排查
```

它检查：三仓能 clone 到 → `build.sh` 退出码 → `ARTIFACT` 行数与落点 → `au_smoke` + RMS 一致 →
**依赖全部来自 git tag** → 本机仓没被改动。

> 目前只有 macOS 的跨仓隔离验证；Linux 仓自带 `tests/self-test.sh`（快速部分在 macOS 也能跑），
> 但“三仓钉 tag 的真实构建”还没有 Linux 版。

> 存在的理由很具体：DEVLOG E74 里两个缺陷（坏的 `pack.sh`、`engine/identity.rs` 漂移）
> 都是"本机能跑、tag 是坏的"。**「本机能跑」证明不了「tag 能用」。**

---

## 7. 已知风险

| 风险 | 影响 | 对策 |
|---|---|---|
| `nih_plug` 是 **git rev 依赖**（非 crates.io） | 新手以为是网络问题；rev 漂移会改变行为 | 打包工具维护 `deps.lock`（rev + 补丁 sha），`doctor` 子命令先行检查 |
| universal 需要两个 rust target | `bundle-universal` 失败信息不直观 | `doctor` 检查 `rustup target list --installed`，缺了直接给出安装命令 |
| **standalone 不在三个打包器里**（它们只出 AU/VST3/CLAP/安装包） | 用户以为"standalone"是 packer 的一个 `--format` | 已由独立仓 `rustomp-standalone v0.3.0` 承接：插件侧加 feature + 10 行 `main.rs`（契约 D）；设备设置/持久化/热插拔仍归它，不回流到框架 |
| 现在是 **ad-hoc 签名**（`codesign -s -`） | 对外分发会被 Gatekeeper 拦 | 签名 + 公证（Developer ID + notarytool）**单独一项**，不混进拆仓 |
| ~~`plugins/` 是 gitignore 却是 workspace member~~ | 全新 clone **解析不了 workspace**（已修） | 根 `Cargo.toml` 去掉插件成员 + `exclude = ["plugins"]`；插件自带 workspace；用 `RUSTOMP_GUEST=/path` 指路 |
| **`cargo-nih-plug` 会 chdir 到"最顶层"的 `Cargo.toml`** | 插件嵌在本仓 `plugins/` 里时，会拉到 rustomp 根 → `cannot specify features for packages outside of workspace` | **插件项目必须住在本仓之外**（默认 `../<slug>`）；`new-plugin.sh` 已改为生成到 `$RUSTOMP_GUEST`；`target/` 与 `bundler.toml` 都落在插件项目根 |
| 插件仓的生成物 | 用户可能编到过期代码 | `build.sh` 先跑 `rustomp-gen --check`（漂移即 fail），不允许跳过 |
| Windows **只能用 MSVC**（`-gnu` 与宿主 ABI 不兼容） | 用户装了 MSYS2 的 rustc 会莫名编不出可加载的插件 | `doctor.sh` 对 `rustc -vV` 的 host 做硬校验并给出装法；`deps.lock` 钉 rust target |
| Windows 两架构 **identity 相同**，`both` 默认只装 x64 | 同机装两份会让宿主扫到重复插件 | 工具层只装 x64；文档明确“一台机器只装一种” |
| MSI **单包双范围不可行**（实测会两处都写，W-010） | 想要“一个安装包向导里选范围”会得到坏安装 | 按范围固定出**两个 MSI**（不同 `UpgradeCode` = 两个产品身份）；要单入口得再加 EXE 引导器 |
| arm64 在 x64 机器上只能**静态校验** | “产物存在”≠“宿主能加载” | `RUSTOMP_REQUIRE_VERIFY=1` 时主动失败；文档写明待 ARM 机器验证 |
| Linux 产物与**构建机 glibc 绑定** | 在滚动发行版上打的包，老发行版装不上 | `tar.gz` 的 README 写明基线；CI 用 Ubuntu 22.04（glibc 2.35），要更老的系统用 `--container`（debian:12 / 2.36） |
| Linux 的 docker/arm64/GUI 未实测 | “脚本就绪”不等于“跑过” | x64 已经在 release workflow 真实构建；docker/arm64/GUI 仍标注 ⚠，`doctor.sh` 给出装法 |

---

## 8. 命名与许可

| 项 | 决定 |
|---|---|
| 打包仓命名 | `rustomp-mac-plugin` / `rustomp-win-plugin` / `rustomp-linux-plugin`（与 ADR-015 一致） |
| 参考插件仓名 | **`sparklin-drive`**（v2 引擎）；与 `sparklin-drive-legacy`（冻结归档）在 README 里互相指明 |
| 代码许可 | **GPL-3.0-or-later**（链接 rustomp 决定） |
| 素材/美术 | 建议在插件仓显式声明（同 GPL 或 CC BY-SA），避免 fork 时的犹豫 |
| **tag 约定** | 每个仓发布即打 tag；下游**一律钉 tag**，不钉 `master`。**tag 必须在干净 checkout 里验证过才算数**（DEVLOG E74 就是没验证导致 v0.1.0 是坏的） |
| **依赖布局** | 各仓**必须同级**（`some-dir/{rustomp, rustomp-mac-plugin, rustomp-win-plugin, rustomp-linux-plugin, sparklin-drive}`，按平台取用）——脚本按此自动发现，不假设任何绝对路径 |
| **当前可用组合** | standalone：`rustomp-standalone v0.3.0`（macOS/Windows/Linux 三平台 app）+ 插件侧 `[patch]` 到 nih-plug fork `9d988faa…`；macOS：`rustomp v0.1.5` + `rustomp-mac-plugin v0.1.8` + `rustomp-circuit-designer v0.2.1` + `sparklin-drive v0.1.10`（三平台正式版已发布）；Windows：`rustomp ≥ v0.1.3`（工具在 `7a186e4` 上验证）+ `rustomp-win-plugin v0.3.0`；Linux：`rustomp ≥ v0.1.3` + `rustomp-linux-plugin v0.1.0`（工具在 `7a186e4` 上验证） |（更早的 mac packer `v0.1.0`–`v0.1.5` 与插件 `v0.1.0`–`v0.1.7` 请勿使用：`v0.1.5` 及更早的 packer 会触发 clap-wrapper 的 CPM 联网下载，见 DEVLOG E88.3/E95） |
| **CI 必须真跑过** | 第一次 CI 是"假绿"（缺 cargo-nih-plug + `\| tee` 吞掉失败 + 上传空目录只警告），见 DEVLOG E75。判据：**产物数量 ≥1 且能下载** |

---

## 9. 参考插件的仓库内容（契约 C 的落地样板）

```text
sparklin-drive/
  rustomp.toml                 # 含 [requires]
  circuit/netlist/*.cir        # 电路"源码"（ngspice 可直接跑）
  circuit/src/generated/*.rs    # 生成物入库（--check 防漂移）
  circuit/tests/engine.rs      # 电路行为测试
  plugin/src/{lib.rs,editor.rs,generated/*.rs}
  assets/{panel.png,panel.svg,knob_round_dark.png,toggle_small_{up,down}.png,3pdt_alt_hold.png}
  design/panel.box.json        # 设计器源文件（可回设计器继续改）
  scripts/build.sh             # doctor / 构建 / test / verify
  doc/{current,history}/        # 现状（构建 / 二次开发 / 架构 / 发布） + 历史留档
  pictures/                    # README 截图（含 macOS Gatekeeper 放行示意）
  LICENSE  README.md  .github/workflows/{build,release}.yml
```

`build.sh` 的四条硬要求：

1. `doctor` 子命令检查 Toolchain / Xcode CLT / rust targets / packer / 网络；
2. 构建前 `rustomp-gen --check`（漂移即 fail）；
3. 缺 packer 时打印**一行可复制的 clone 命令**；
4. 结尾打印 `ARTIFACT:` 列表（与契约 B 同形），便于 CI 抓取。

CI：参考插件有两条流水线：

- **build.yml**（macOS）：三仓 checkout → `build.sh` → 上传产物（证明"任何人拉取后能构建"）；
- **release.yml**（三平台）：tag `v*` → macOS/Windows/Linux 构建 → GitHub Release
  （DMG / MSI×2 / tar.gz，未签名 prerelease）；`workflow_dispatch` 可 dry-run。

---

## 10. 历史问题（已归档）

开工前的三个问题（第一个 tag、是否带 `design/panel.box.json`、参考插件是否兼任模板）
均已有结论，见 [`history/repo-split.md`](history/repo-split.md) §3。
