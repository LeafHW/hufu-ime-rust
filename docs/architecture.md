# HuFu 架构设计

## 0. 模块总览

```
engine/（Rust workspace，跨平台核心）
  hufu-types       按键 / 候选 / 会话等共享类型
  hufu-dict        多格式码表解析 + Trie + 用户词 + 注释表
  hufu-engine      会话状态机：顶屏 / 选重 / 反查 / 符号 / 滤镜链
  hufu-sentence    TCSKNM02/03/04 模型加载 + beam 组句 + 提前上屏
  hufu-rerank      Qwen3 GGUF 神经重排（纯 Rust；Windows 可走原生）
  hufu-config      设置模型（JSON）+ 热更新
  hufu-skin        皮肤模型（JSON/SSF）+ weasel/squirrel 互导
  hufu-server      常驻 daemon：引擎实例 + IPC + HTTP（设置 / 云同步 / 跟打器 / 更新下载 / 音效包）
  hufu-cli         码表转换 / REPL 测试 / 安装辅助
  hufu-render-helper  Windows 渲染测试助手（仅 Windows）

        ▲ IPC（Windows 命名管道；Linux/macOS Unix socket）    ▲ HTTP（127.0.0.1:4390）
        │                                                      │
platform/windows              platform/linux                  platform/macos
  hufu-tsf：TSF COM 组件        fcitx5 addon：C++ 薄壳 +       HuFuIME：InputMethodKit
  （Rust + windows-rs）        Rust staticlib（Unix socket）   （骨架，未开发）
  候选窗 candwin2：D3D11 +
  DirectComposition + Direct2D
设置 UI：旧页 `/`（settings-ui）+ React 页 `/next`（settings-app）
```

仓库目录：

```
hufu/
├── engine/          Rust workspace（核心引擎 + hufu-server，全平台共享）
├── platform/windows Windows TSF 输入法前端 + 安装/打包脚本
├── platform/linux   Linux fcitx5 前端（Rust staticlib + C++ 薄壳 + CMake）
├── platform/macos   macOS InputMethodKit 前端（开发中，IMK 骨架已落地）
├── settings-app/    React 19 + Vite 设置页（/next，由 hufu-server 编译期嵌入）
├── settings-ui/     旧设置页（/，单文件无外部依赖，保留回滚）
├── assets/          码表与数据资源（多方案码表/注释/拆分/反查/音效）
└── docs/            架构与调研文档
```

## 1. 设计原则

1. **单引擎，多前端**：所有输入逻辑（键处理、码表检索、整句组句、用户词、滤镜）都在 Rust 引擎内，
   平台层只做「按键进、文字/候选出」的桥接。Windows TSF、Linux fcitx5、macOS IMK 都是薄壳。
2. **配置完全图形化**：设置存 JSON（`config.json` / `skins/*.json`），由 Web 设置界面读写。
   平台不暴露 yaml/lua 给用户；导入 Rime/虎爪配置仅作为一次性迁移。
3. **码表格式宽松兼容**：原生格式之外，多多 / Rime dict.yaml / QQ五笔 / 虎整句可直接放入方案目录，
   引擎按文件特征自动识别加载。
4. **可逆副作用**：用户操作（调序/置顶/删词）写追加式日志，可全量导出与回放。

## 2. 数据流（一次按键）

```
平台按键事件 (TSF keyEvent / fcitx5 keyEvent / IMK handle)
   │ 序列化为 KeyCommand {vk, ch, shift, ctrl, alt, caps, is_press}
   ▼
hufu-engine Session::process_key()
   ├─ 1 键位分类器：可打印/功能/选重/翻页/切换/命令
   ├─ 2 模式层：中英切换、全半角、标点风格、Caps
   ├─ 3 命令层：`\` 命名空间、`` ` `` 反查、`/` 符号、`;x` 快符
   ├─ 4 编码层：alphabet 校验 → raw 追加/回删
   │     ├─ 顶屏判定（max_code_length + auto_select/auto_clear）
   │     ├─ 唯一候选自动上屏（auto_select_unique）
   │     └─ 生成 CandidateList：
   │          a) 精确码命中（按 权重→码表序→用户调整序 排序）
   │          b) 整句模式：hufu-sentence beam 组句（raw>4 或方案启用）
   │          c) 用户词注入、反查候选注入
   ├─ 5 滤镜链：简繁 → 拼音注 → 拆分注 → emoji 注 → 字集过滤 → 去重
   └─ 6 输出 EngineReply
        { Commit(text) | Update{preedit, aux, candidates, caret} | Passthrough | ToggleMode }
   ▼
平台层执行：TSF SetText/InsertTextAtSelection；fcitx5 commit；候选窗刷新
```

整句的异步神经重排结果不阻塞按键路径：server 按停顿去抖打分，引擎在下一次按键取用。

## 3. 会话与实例

- `Engine`（进程级）：配置 + 全部方案 + ngram 模型 + 用户词库；监听配置变化热重载。
- `Session`（每输入上下文一个）：raw 编码、候选页、命令状态、英文缓冲、中英状态。
- daemon `hufu-server` 持有 Engine；前端通过 IPC 连接：
  - Windows：命名管道 `\\.\pipe\hufu-ime`。
  - Linux / macOS：Unix domain socket `$XDG_RUNTIME_DIR/hufu-ime.sock`；
    `XDG_RUNTIME_DIR` 未设时用 `/tmp/hufu-ime.sock`，socket 文件权限 0600。
  - 帧协议：4 字节小端长度 + JSON 请求/响应；可调试、可模拟回放。
- 用户数据目录：Windows `%LOCALAPPDATA%\HuFu`，Linux `~/.local/share/hufu`。

## 4. 码表子系统

- 方案（Schema）= `dictionaries/<方案名>/` 目录，加载器按角色识别文件：
  - 主码表：`*.dict.yaml`（rime）、`*多多*`（多多）、`*.txt`（按内容嗅探：`词\t码` vs `码 词 词`）
  - `快符.txt`、`常用符号.txt`、`一简符号.txt`、`补充语料.txt`、`用户调整.txt`
  - `*.注释`（拼音/unicode）、`虎码.拆分`、`*.反查.txt`
- 内存结构：`DictTrie`（前缀树，节点存候选切片）+ `code_index: HashMap<String, Vec<Entry>>`
  （精确命中）+ `rank` 保序。虎码单字 113k 行加载约 272ms（UTF-8 直读，见 [status.md](status.md)）。
- 原生格式（导出/交换用）：TSV，`码\t词\t权重`，`#hufu-dict v1 name=...` 头。

## 5. 整句子系统（hufu-sentence）

- **模型**：按文件头 8 字节魔数装载 TigerClaw 生态 `sentence-ngram-*.bin`：
  - `TCSKNM02`：三阶 Kneser-Ney（104B 头 / unigram 数组 / bigram、trigram 分页块 + 稀疏页索引）；
  - `TCSKNM04`：三阶量化变体（概率 1 字节量化）；
  - `TCSKNM03`：五阶（256B 头，版本 1=Q16 / 2=Q8，mmap；2–5 gram 256 桶目录，
    查询按 5→4→3→2→unigram 回退）。格式详见 [dictionary-formats.md](dictionary-formats.md)。
- **解码**：按 raw 前缀位置分桶的 beam search（beam_width 默认 200），
  字级打分 + 出字奖励 + 名次惩罚 + 孤立生僻惩罚 + 补充语料 AC 奖励；
  五阶路径使用完整历史，三阶路径取最近两位。
- **提前上屏**：候选前缀质量占比 ≥ confidence（默认 0.99）的最长真前缀，
  默认攒 `early_need`=3 键证据后提交；同码分歧护栏默认开（句中 gap 4.0 / 句尾 tail 12），
  断供时按 `empty_code_auto_commit` 用剩余 raw 重开一段解码。
- **权重全部可调**（`config.sentence.weights.*`）：beam_width、candidate_limit、
  emitted_character_reward、rank_penalty、isolation_threshold/lambda、confidence、
  supplement_baseline/scale/maximum、high_freq_limit（整句高频字上限，0=不限制）、dict_bias。
- **神经重排**：Qwen3-0.6B GGUF，`hufu-rerank` 提供纯 Rust 推理（q8 流式反量化 + 并行 GEMM）。
  server 的 `hufu-rerank` 工作线程按停顿去抖（默认 350ms）对 top-5 候选打分，引擎在下一键取用；
  Windows 优先动态加载 `TigerClaw.Sentence.Native.dll`（进程内 llama.cpp），失败回落纯 Rust；
  Linux 固定纯 Rust。模型按 `sentence.rerank.model_path` 或自动探测 `模型/*.gguf`，
  空闲 30 分钟卸载。

## 6. 皮肤子系统（hufu-skin）

- 皮肤 JSON：`colors`(19 角色，兼容 weasel 全部字段名)、`layout`(圆角/间距/边距/阴影/字体/编码内联)、
  `material`(solid/translucent/frosted/glass + tint、opacity、darken、边框、master_alpha)。
- SSF 位图皮肤：`.ssf` 包可直接导入，用户自管、不内置；server 解析并投影预览图，
  逐皮肤覆盖项写 `overrides.json`。
- Windows：候选窗 `candwin2` 用 D3D11 + DirectComposition + Direct2D/DirectWrite 绘制，
  材质经 `SetWindowCompositionAttribute`（Acrylic）与 DWM 合成。
- Linux：候选窗由 fcitx5 自绘并使用 fcitx5 原生主题，hufu 材质/挂件/SSF 不参与渲染。
- macOS：`NSVisualEffectView`（骨架）。
- 编辑器：`/next` 皮肤工作室实时预览，一键导入 weasel/squirrel 的 `preset_color_schemes`。

## 7. Windows 前端（platform/windows）

- `hufu-tsf`：Rust cdylib，实现 TSF TIP（`ITfTextInputProcessorEx`、`ITfKeyEventSink`、
  `ITfCompositionSink`、`ITfDisplayAttributeProvider`、`ITfThreadMgrEventSink`），
  自注册 DllRegisterServer（写 CLSID + Profile + Categories），参考 weasel WeaselTSF 结构。
- 候选窗 `candwin2`：D3D11 + DirectComposition + Direct2D + DirectWrite 无边框顶层窗；
  圆角、材质、动效与皮肤参数由 server 下发；跟随光标（ITfContextView::GetTextExt）；
  沉浸式宿主（开始菜单搜索等）里 DLL 自绘窗会被 DWM cloaked，改由 server 的越进程候选窗代画。
  鼠标：滚轮调字号（10–36pt，写回皮肤 `layout.font_point`）；左键拖动=拖到哪固定到哪；
  右键=调频菜单（含解除固定）；中键吞掉防穿透。
- 语言栏：右键「中」图标给出方案列表切换、打开方案文件夹、导出码表、按键音效开关、设置…；
  daemon 不显示托盘图标（用户定稿的无托盘模式），设置入口为全局热键 `Ctrl+Alt+H`
  （`Ctrl+Shift+H` 聚焦已打开的设置窗）与开始菜单/设置.bat。
- 设置壳：优先启动同目录 `hufu-settings.exe`（WebView2，加载 `/next?shell=1`），
  缺失时回落 Edge `--app` → Chrome → 默认浏览器。
- 其他窗口：加词词框、候选挂件 overlay、SSF 预览；按键音由 `hufu-tsf` 用 waveOut 播放。
- `hufu-tsf-smoke`：COM 层 + 管道引擎链冒烟测试。

## 8. macOS 前端（platform/macos）

- **状态**：开发中（IMK 骨架已落地，待 Mac 实机迭代；暂无安装包）。
- `HuFuIME`：InputMethodKit（`IMKInputController` 子类 + `IMKServer`），
  候选窗 `NSPanel` + `NSVisualEffectView`；连接 daemon 的 Unix socket（同 §3）。
- 工程为 SPM 包 + bundle 组装脚本（Info.plist：tsInputMethodCharacterIconKey 等），
  参照 Squirrel 的 SquirrelInputController / SquirrelPanel 结构；当前仅有骨架，未开始开发。

## 9. 设置子系统（settings-ui + settings-app + hufu-server）

- daemon 监听 `127.0.0.1:4390`（`--port` 可改），提供两套页面：
  - `GET /`：旧页 `settings-ui/index.html`，单文件、零外部依赖。页签为
    方案 / 输入与候选 / 整句模型 / 皮肤 / 候选挂件 / 导入导出 / 云同步 / 关于；
    含 Linux 独有 加词、加权、个人存储表。页面每 5s 轮询配置、2s 轮询同步进度。
  - `GET /next`：React 19 + TypeScript + Vite 设置页（`settings-app`），13 个页面：
    概览 / 方案 / 输入 / 跟打器 / 键位 / 皮肤工作室 / 动效 / 候选挂件 / 整句模型 /
    数据与备份 / 云同步 / 关于 / 打赏。Hash 路由，每 10s 轮询一次配置快照；
    `?shell=1` 时由 Windows 设置壳提供自定义标题栏。
- 静态资源：`GET /assets/*` 与 `/hufu-icon-q-256.png` 返回嵌入资源，`GET /donate.png` 返回打赏图。
  `/next` 与这些资源由 `hufu-server/build.rs` 在编译期从 `settings-app/dist` 嵌入
  （dist 随仓库提交）；dist 缺失时 `/next` 返回 404，其余接口与旧页不受影响。
- HTTP API：75 条 REST 路由（GET 36 / POST 38 / DELETE 1），覆盖配置与状态、方案与码表、
  候选试算/预览、用户词、皮肤（含 SSF 渲染/导入/选择/overlay 清理）、
  云同步 15 条（`/api/sync/*`）、跟打器 3 条（`/api/trainer/*`）、更新下载 5 条（`/api/update/*`）、
  音效与音效包、字体、设置快照导入导出、打开目录/关机。
- 打开设置：Windows 优先 `hufu-settings.exe`（`/next?shell=1`），无壳则浏览器应用窗；
  Linux 用 `xdg-open http://127.0.0.1:4390/`（旧页；新页手动访问 `/next`）。
- 所有修改经 daemon 校验后原子写入（tmp+rename），并热重载 Engine。

## 10. 安全与边界

- IPC 仅本机：命名管道限本机；Unix socket 文件 0600。
- 设置页仅监听 loopback；写请求与 `/api/*` 校验 Origin/Host/Sec-Fetch-Site 防 CSRF。
- 云同步凭据存 `数据\同步.json`（明文，与本机 config.json 同信任级）；同步内容以明文
  上传用户自备的 WebDAV，信任边界=网盘账号本身。
- 更新只从发行源（GitHub Release，Gitee 直链回退）下载安装包，写入系统下载目录。
- 无遥测；模型与大文件留在用户数据目录。