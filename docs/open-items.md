# 虎符 HuFu · 未完事项与待办登记

> 只登记尚未完成或待定的事项；已完成的实现与实测见 [status.md](status.md)。

## 平台功能

- **Linux 系统级安装回归**：系统级安装后的托盘状态菜单、原生加词/加权对话框尚未做全量真机回归（用户级安装与隔离 fcitx5 + DBus 的按键/候选/Web 加词链路已验）。
- **Linux 云同步实机验证**：`hufu-server` 已含云同步（WebDAV）的 15 条路由，`/` 与 `/next` 设置页均可配置；尚未用真实网盘账号做双端同步与回收站恢复实测。
- **Windows 专属交互未移植**：候选窗滚轮缩放字号、左键拖动移位、右键锁定/解锁等属 Windows 自绘渲染层；Linux 前端仍用 fcitx5 原生候选窗，跟进需另行设计。
- **跟打器整应用**：Windows 侧 `gale-app` 依赖 windows crate 与自绘窗，未移植；服务端 `/api/trainer/*`（状态、开关、词提）已具备。

## 构建与发行

- **settings-app 截图未入库**：为控制仓库体积，本线只移植 `settings-app` 源码、`dist/` 与脚本，未含 `screenshots/`（约 14MB）；`settings-app/README.md` 中的截图路径需到 dev-latency 分支查看。
- **dist 刷新流程**：改动 `settings-app/src` 后须 `npm run build`（或 pnpm）刷新 `settings-app/dist`，再重编译 `hufu-server` 才会嵌入新前端；Linux 发行脚本目前未强制构建 dist。
- **hufu-render-helper**：新版为 Windows 真机渲染预览工具，Linux 未移植；该 crate 仍在 engine workspace，Linux 下 `cargo test --workspace` 会因链接失败，需加 `--exclude hufu-render-helper`（是否移出默认成员待定）。
- **Linux 模型下载源**：`install.sh -m` 仍取 GitHub Release 的 `default.7z`；是否改用国内镜像（如 modelscope）待定。

## 待验证

- Linux 设置页实机点验：云同步页、音效包试听、候选字号、差异高亮、overlay-purge、5s 配置刷新（合并自 dev-latency，静态检查通过，未做 GUI 实机）。
- 音效包下拉在发行包缺少 `数据/音效/<包名>/` 时为空但不报错，需按实际资源补齐或给提示。
