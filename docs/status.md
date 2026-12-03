# 虎符 HuFu · 当前进度与测试

> 当前进度、模块状态与测试基准；随版本持续更新。

## 模块进度

| 模块                     | 状态       | 实测                                                         |
| ------------------------ | ---------- | ------------------------------------------------------------ |
| `hufu-types`             | ✅          | —                                                            |
| `hufu-dict`              | ✅          | 虎码单字 113k 条/272ms、虎码字词（import 闭包）246k 条/1.2s、QQ五笔 96k/114ms、多多 B 定制 33k/81ms；置顶/软删回放（最新在前、无重复、pinned 标记） |
| `hufu-config`            | ✅          | —                                                            |
| `hufu-engine`            | ✅          | 真实码表 REPL：顶屏（`tuj`+死端字母推字 𪚠）、`jd`+`;` 次选、注释/拼音/分区回显；动态变量 `\da`→真实日期、`\n12345`→一万二千三百四十五、`\N1234`→壹萬贰仟大写金额、**`\calc(1+2)*3`→上屏 9**（HTTP 在线实测）、**`\w就就`→构码 jj 入库**（Rime encoder fixture）；Ctrl+Shift+数字 置顶 / Ctrl+Delete 软删（日志落盘+回放）；音效标签 key/select/commit/page；OpenCC 繁体变体（真实 ST 表：来→來、那个→那個 ⚑繁 + emoji） |
| `hufu-sentence`          | ✅          | TCSKNM02（三阶）与 TCSKNM03/04（五阶）模型；真实 TCSKNM02 224MB 加载 87ms；`tujatuja`→「我们我们」、`mfyto`→「大一点我是」；单次组句 0.4–2.8ms；提前上屏提案 |
| `hufu-skin`              | ✅          | 19 颜色角色 + 材质模型；weasel 配色互导（含 0xAABBGGRR ↔ #RRGGBBAA） |
| `hufu-cli`               | ✅          | check / convert / repl                                       |
| `hufu-server` + 设置 GUI | ✅          | **75 REST 路由**（36 GET + 38 POST + 1 DELETE）：设置读写/候选置顶隐藏/音效包与试听/云同步 15 条/跟打器词提/更新下载/全量快照导入导出；`\\.\pipe\hufu-ime` 命名管道 + Unix socket；pipeclient 全操作通过；**双设置页**：`/next` 为 React 19 + Vite 的 `settings-app`（dist 编译期嵌入二进制），`/` 保留旧单页（已并入 Linux 加词/加权/个人存储表与云同步/音效包等新功能） |
| Windows TSF              | ✅ 实机验证 | `hufu_tsf.dll`（纯 Rust + windows-rs 0.58）；**系统级激活实测**：Win+空格 第 4 项（虎图标）、汉字上屏、候选窗贴光标跟随、选区顺序正确；**应用矩阵**：记事本/浏览器/VSCode/QQ/DSH/Listary 全通过。注册九步一键化（install.ps1 + reg-fix.ps1）；DLL 轨迹日志 `%TEMP%\hufu-tsf-trace.log`。运行时铁律：EditSession 用 ASYNCDONTCARE、组段走 GetSelection→StartComposition、GetTextExt 即屏幕坐标 |
| macOS IMK                | 🚧 开发中   | HuFuInputController（键码→Unix socket→组段/上屏）+ CandidatePanel（NSVisualEffectView 四材质）+ Info.plist + build.sh；帧协议与 Windows 管道一致；**IMK 骨架已落地，需在 Mac 上实机迭代；暂无安装包** |
| Linux fcitx5             | ✅ 可用     | Rust staticlib + C++ 薄壳（Unix socket）：候选/组段/上屏/点击上屏，fcitx5-configtool 与 Web 设置页；托盘菜单、字反查、`install.sh -s/-u/-t/-m` 与对称卸载；隔离 fcitx5 端到端已验，系统级安装全量回归待做（见 [open-items.md](open-items.md)） |

## 测试

- 引擎 workspace：**387 测试 0 失败**（Linux 上排除 `hufu-render-helper`：该 crate 为 Windows 专用，直接 `cargo test --workspace` 会在链接期失败；1 个作者本机对照件默认 `#[ignore]`）（字典格式/引擎状态机/动态变量/数字转中文/置顶回放/整句/Shift 标点/音效标签/皮肤/配置/GGUF f16/GEMM/q8 对 llama.cpp F32 基准/wav 解析/云同步与跟打器词提）
- `hufu-server` 单测：**138 通过**（路由/配置 CAS/云同步/跟打器/候选翻页/设置快照导入导出）
- Linux 前端单测：hufu-fcitx5-client 23/23（mock socket：commit/update/回删/透传/断线直通；含 重载/打开目录/音效/设置/导出/候选菜单/加词/加权/方案清单与切换 薄封装、字反查索引解析与三类降级）
- Linux 冒烟：真实码表 server + Unix socket（ping/key/state/中英切换）+ HTTP 设置页 + 三方案装配（脚本 `_tmp/dev-data/smoke.py`）
- Linux 回归电池：`cargo run -p hufu-cli --example socketbattery` **23/23**（协议帧/键流：候选·数字选重·`;` 次选·`'` 三选·退格·Esc·顶屏·空格上屏·`-/=` 翻页/方案列表与切换/音效开关/Shift·Caps 不切中英（Linux 策略）/focus·reset/HTTP）
- 管道回归电池：lock 12/12、battery2 16/16、edge 17/17、flow 全过、设置生效性 7/7（皮肤热反映/横排/序号/延时/音效/调整日志）
- Windows 冒烟：12 步 exit=0（COM 层 + msctf + 管道 + 候选窗 v2 四材质，横竖排各验一轮）
- 重排端到端：`bwjdsk` → Qwen3 翻转 `[弱斗该,嫁𡀲]→[嫁𡀲,弱斗该]`，二次输入缓存即时生效
- **万句基准（tbench v2，NOLEARN）**：整句虎规则逐字全码连打 1 万句——纯 ngram 准率 **99.73%**（2026-10-26 万句 A/B 实测 99.740%，26 错句）；叠加 Qwen3 神经重排 **≥99.9%**（2026-11-03 错句重排实测 99.93%）；提前上屏覆盖 ~85%、残留码长 ~4.4 键、触达 p50 8~12ms。各版本基准与口径见 [benchmark-qwen-vs-ngram.md](benchmark-qwen-vs-ngram.md) / [benchmark-latency-100.md](benchmark-latency-100.md)

## 整句 A/B 压测（5 万句语料）

```powershell
# 语料：prepare_corpus_50k.py 生成（LCCTS/THUCNews/评论 混配，4~30 字纯汉字句）
cd engine
cargo run --release -p hufu-rerank --bin sentence-bench -- `
  <语料目录>\test_sentences_50k.txt --arm AB --sample 2000 --wa 8 --wb 2 `
  --out ..\docs\benchmark-qwen-vs-ngram.md
```

录入规则完全按整句虎：逐字全码连打（一简字取 2 码全码）、一句打完才空格；提前上屏前缀由引擎提交累计。A 臂 ngram 全量；B 臂 +Qwen 重排在停顿后空格前一次性介入（同生产路径）。输出 Wilson 95% CI、按句长分桶、打捞/拖累翻转统计。报告见 [benchmark-qwen-vs-ngram.md](benchmark-qwen-vs-ngram.md)。
