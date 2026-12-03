# 虎符 HuFu · 功能总览

> 本页为 README「主要功能」的明细版。功能速览见 [README](../README.md)。
> 未标注平台的能力由引擎 / daemon 提供，Windows 与 Linux 共用；标「Windows」「Linux」的仅在该前端生效。

| 能力 | 说明 |
| --- | --- |
| 虎码整句 | 整句输入为核心；27 码元（a–z + `;` `'`）、最大码长 4、第 5 码顶屏首选、四码唯一上屏、空码清屏 |
| 多码表格式 | HuFu 原生、Rime dict.yaml（columns/import_tables/encoder）、多多（---config@ 头、`#固`、`=>`）、QQ五笔、虎整句 `码 词 词`、符号/注释/拆分/反查/补充语料 |
| 方案管理 | 方案=目录；一键切换最近方案对；每方案独立用户词 |
| 整句输入 | 兼容 TigerClaw `sentence-ngram-*.bin`：**TCSKNM02 三阶**（Kneser-Ney trigram）、**TCSKNM04 量化三阶**、**TCSKNM03 五阶**（Q16/Q8、mmap、5→4→3→2 回退）；beam search 组句、置信前缀提前上屏（默认 3 键证据）、同码分歧护栏、补充语料 Aho–Corasick 奖励；全部权重可调（`config.sentence.weights.*`） |
| 神经重排 | Qwen3-0.6B GGUF 异步重排 top-5（停顿去抖 350ms，下一次按键生效，空闲 30 分钟卸载）；Windows 优先进程内 llama.cpp 原生 DLL（`TigerClaw.Sentence.Native.dll`），失败回退纯 Rust；Linux / macOS 固定纯 Rust GGUF（q8_0 流式解码 + 并行 GEMM） |
| 候选交互 | 数字/分号/引号/自定义选重键、翻页（`-` `=`）、竖排/横排、调序、置顶、软删、延时显示；候选序号/拼音注释/Unicode 注释开关；同码异字高亮（`candidates.diff_hl`，整句方案恒关）；候选字号（`appearance.font_size`）与逐候选字号（`per_cand_font`、`first_font_scale`、`other_font_scale`）；Shift+标点/数字出 Shift 形态。Windows 另有：滚轮缩放 10–36pt 并写回皮肤、左键拖动固定窗口、右键调频菜单（含解除固定）；Linux 候选由 fcitx5 绘制，材质/字号与鼠标交互不适用 |
| 键位编辑 | 可视化编辑主键位表（`keymap.map`）、空闲键位表（`keymap.map_idle`）、Shift 符号表（`shift_symbols`）、Shift 字母常出（`shift_letters_always`），支持按键捕获录入 |
| 语言栏（Windows） | 语言栏右键「中」图标：方案列表切换 / 打开方案文件夹 / 导出码表 / 按键音效开关 / 设置…；daemon 不显示托盘图标，`Ctrl+Alt+H` 全局呼出设置，`Ctrl+Shift+H` 聚焦已打开的设置窗 |
| 反查 | `` ` `` 引导小鹤双拼反查；注释显示拼音/Unicode 分区/拆分 |
| 符号系统 | 快符 `;a`–`;z`、一简符号、`/xx` 分类符号、动态变量（日期/时间/星期）、`\` 命令空间、`\calc` 真计算器（+ - * / % ^ 括号，全角符号兼容，上屏纯数值）、`\w` 造词（Rime encoder 规则构码，选词自动入用户词库） |
| 繁简与注解 | OpenCC txt 对照（简↔繁、emoji 注），候选滤镜链：前 3 候选自动追加繁体（⚑繁）与 emoji（😊）变体，设置界面开关+方向可选 |
| 用户数据 | 用户词四态（加/隐/权/序）、追加式调整日志、按时间戳导出与导入 |
| 皮肤 | JSON 皮肤：19 个颜色角色 + 布局参数 + 材质（纯色/半透明/毛玻璃/玻璃，默认纯色）；`.ssf` 位图皮肤导入（用户自管，不内置）与逐皮肤覆盖；兼容导入 weasel/squirrel 配色。Windows 用 D3D11 + DirectComposition + Direct2D 绘制、DWM Acrylic，候选挂件 overlay 可清理残留；Linux 用 fcitx5 原生主题（材质、挂件、SSF 不适用）；macOS 仅有骨架 |
| 设置界面 | 双页面：旧页 `GET /`（`settings-ui/index.html`，单文件，含 Linux 独有 加词 / 加权 / 个人存储表）+ React 页 `GET /next`（`settings-app`，13 页：概览/方案/输入/跟打器/键位/皮肤工作室/动效/候选挂件/整句模型/数据与备份/云同步/关于/打赏，Windows 下 `?shell=1` 用设置壳标题栏）；75 条 REST 路由覆盖配置/候选/皮肤/云同步/跟打器/更新/音效；**不碰 yaml/lua** |
| 云同步 | 用户自备 WebDAV（v3）：整方案码表目录 + 可同步配置；启动 20s 后、每 2 分钟、文件改动 8s 防抖、手动触发；同文件按修改时间新者胜；回收站 20 份 / 30 天，备份 10 份；内容明文上传，凭据存 `数据/同步.json` |
| 跟打器 | 文章分析：逐词给出编码/补码/名次提示，提示不可用时说明原因；Windows 内置跟打窗口（默认关闭，需在设置概览页开启），设置页另有跟打器选项与热键 |
| 音效 | 4 类按键音（key/select/commit/page）+ 音量 0–100（可选）：Windows 由 `hufu-tsf` 用 waveOut 播放（管道取 base64 PCM，支持任意声道/位深）；Linux 由前端探测 paplay/pw-play/aplay/play 播放临时 wav；音效包按 `数据/音效/<包>/` 四件 wav 组织，也兼容根目录平铺；设置页开关、试听、选包；默认音源 TigerClaw sounds |
| 更新下载（Windows） | 设置页检查最新版（GitHub Release，Gitee 直链回退），多源下载 `.exe`、进度/取消、完成后打开安装包 |
| 中英切换 | Shift / Ctrl+Space / Caps / 跟随系统；中文态英文标点；大小写保留混输。Linux 下中英切换交给 fcitx5 键盘布局（Shift/CapsLock 不切换） |
| 数据安全 | 全量用户数据快照导出/导入（配置+用户词+调整日志，ISO 日期时间戳）；HTTP BOM 容错；云同步回收站与备份；无遥测 |

## 相关文档

- [架构设计](architecture.md)
- [码表格式规范](dictionary-formats.md)
- [当前进度与测试基准](status.md)