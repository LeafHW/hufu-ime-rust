# 虎符 HuFu · 源码构建指南

> 终端用户免构建安装见 [README 快速指南](../README.md)。

## 引擎 + CLI（Windows / macOS / Linux 均可）

```powershell
cd engine
cargo build --release
cargo build --release -p hufu-server   # 常驻 daemon（IPC + 设置页）
cargo test -p hufu-server              # daemon 单测
cargo test                             # Windows：整个 workspace
cargo test --workspace --exclude hufu-render-helper   # Linux / macOS

# REPL 体验引擎
cargo run -p hufu-cli -- repl --dict ../assets/码表/虎码单字
```

`hufu-render-helper` 是 Windows 专用测试工具（加载 `hufu_tsf.dll` 渲染皮肤），
在 Linux 下参与 workspace 构建会链接失败，故测试时排除；当前基线：引擎 387 passed / 1 ignored，
`hufu-server` 138 passed。

## 设置前端（settings-app，React 19 + Vite）

React 设置页位于 `settings-app/`，构建产物 `dist/` 随仓库提交；`hufu-server` 的 `build.rs` 在
**编译期**把 `dist/` 嵌入二进制，服务 `GET /next`、`GET /assets/*`、`GET /hufu-icon-q-256.png`。

```bash
cd settings-app
npm install          # 或 pnpm install
npm run dev          # http://127.0.0.1:5173，/api 代理到 127.0.0.1:4390
npm run build        # tsc -b && vite build → dist/
```

注意：

- 只改 Rust 后端时不需要 Node，直接用已提交的 `dist/`。
- 改前端后必须 `npm run build` 生成 `dist/`，再重新编译 `hufu-server`；运行时不再读磁盘，
  仅刷新页面不会更新 `/next`（`build.rs` 对 dist 声明了 `rerun-if-changed`，重编译即重新嵌入）。
- `dist/` 缺失时构建不报错，`/next` 返回 404，旧页 `/` 与其他接口不受影响。
- 旧设置页 `settings-ui/index.html` 为单文件零依赖，直接修改并刷新 `GET /` 即可，无需编译。
- Windows 独立设置壳 `hufu-settings.exe`（WebView2，加载 `/next?shell=1`）由发行渠道提供，
  本仓库不含其源码；server 找不到壳时回落到 Edge `--app` / Chrome / 默认浏览器。
- 前端脚本自测：`npm run test:config-write`、`npm run test:request-lifecycle`。

## Windows TSF 前端（需要 Windows；x86_64-pc-windows-gnu 工具链）

```powershell
cd platform/windows
cargo build --release          # hufu_tsf.dll + hufu-tsf-smoke.exe
./target/release/hufu-tsf-smoke.exe   # 冒烟：COM 层 + 管道引擎链
# 注册见 platform/windows/install/README.md
```

daemon 在 engine 工作区构建：`cd engine && cargo build --release -p hufu-server`。

### 系统激活（真机安装）

```powershell
# 管理员终端，一条完成全部注册（COM + msctf 档案 + 分类 + 语言列表 + 切换器）
powershell -ExecutionPolicy Bypass -File "platform\windows\install\install.ps1"
# 若切换器不显示第 4 项（全局分类被清）：
powershell -ExecutionPolicy Bypass -File "platform\windows\install\reg-fix.ps1"
```

注意事项：

- `hufu-server.exe` 需先运行（命名管道与设置页；设置页默认 `http://127.0.0.1:4390/`，React 页 `/next`）
- **启动早于注册的应用要重启才能用 HuFu**（QQ/DSH 实测；TSF 应用启动时缓存输入法列表）
- ctfmon 重启/注销后当前输入法会重置回默认，需 Win+空格 重选（系统行为）
- 搜索启动器（Listary 等）打中文时字母进候选——按 `Shift` 切英文直通

## Linux fcitx5 前端

```bash
cmake -S platform/linux/hufu-addon -B platform/linux/build \
    -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/usr
cmake --build platform/linux/build -j
# 一键安装（构建并安装 addon + hufu-server systemd user 服务 + 码表装配）：
platform/linux/install.sh
fcitx5 -r -d && fcitx5-configtool   # 重启后在配置工具添加「虎符」
```

测试与本地检查：

```bash
# 客户端单测（当前基线 23 passed）
(cd platform/linux && cargo test -p hufu-fcitx5-client)

# 资产 / 品牌 / 主题 / 构建 / 单测全量检查
bash platform/linux/checks/ci-local.sh
```

安装 / 卸载 / 功能与作者声明见 **[platform/linux/README.md](../platform/linux/README.md)**；
前端结构与构建细节亦见该 README。安装后设置页在 `http://127.0.0.1:4390/`（旧页），
React 设置页为 `http://127.0.0.1:4390/next`。

## macOS 前端

开发中（IMK 骨架已落地，待 Mac 实机迭代；暂无安装包）。结构见 [platform/macos/README.md](../platform/macos/README.md)。
