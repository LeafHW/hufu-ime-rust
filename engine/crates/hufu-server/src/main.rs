//! hufu-server —— 守护进程：引擎宿主 + HTTP 设置界面 + 前端 IPC。
//!
//! 用法：hufu-server [--data <目录>] [--port <端口>] [--console]
//! 默认数据目录：./hufu-data（或环境变量 HUFU_DATA）；默认端口 4390。
//!
//! 【GUI 子系统】修复「开机自启弹出终端（重排装载日志）」：HKCU Run 裸路径
//! 启动控制台程序会弹黑窗。改为 windows 子系统后任何拉起方（Run/DLL/
//! explorer 中转）都无窗；开发态从终端启动时 AttachConsole(父进程)
//! 接回 stdout/stderr（首次输出前调用，std 句柄懒初始化可拿到控制台）；
//! --console 强制 AllocConsole（双击 exe 调试用）。
#![cfg_attr(not(feature = "console"), windows_subsystem = "windows")]

#[cfg(windows)]
mod candwin;
#[cfg(windows)]
mod clipboard;
mod candidate_export;
mod fontinfo;
mod host;
mod http;
#[cfg(windows)]
mod overlay;
mod pipe;
mod platform;
mod scheduling;
mod render_paths;
mod skin_files;
mod ssf;
mod sync;
mod trainer;
#[cfg(windows)]
mod tray;

use host::{parse_key, Host};
use http::{Request, Response};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// A directory fingerprint and its lock-free preload belong to this exact
/// configuration revision. A user switch (including A -> B -> A) wins over it.
struct SchemaWatchTarget {
    data_dir: PathBuf,
    schema_dir: String,
    current: String,
    dir: PathBuf,
    config_rev: u64,
    config: hufu_config::Config,
    resource_generation: u64,
}

impl SchemaWatchTarget {
    fn capture(host: &Host) -> Self {
        Self {
            data_dir: host.data_dir.clone(),
            schema_dir: host.engine.config.schema.dir.clone(),
            current: host.engine.config.schema.current.clone(),
            dir: hufu_engine::Engine::resolve_data_sub(
                &host.data_dir, &host.engine.config.schema.dir,
            ).join(&host.engine.config.schema.current),
            config_rev: config_rev(),
            config: host.engine.config.clone(),
            resource_generation: host.engine.resource_generation(),
        }
    }

    fn is_current(&self, host: &Host) -> bool {
        !host.engine.schema_switch_pending()
            && self.config_rev == config_rev()
            && self.resource_generation == host.engine.resource_generation()
            && self.data_dir == host.data_dir
            && self.schema_dir == host.engine.config.schema.dir
            && self.current == host.engine.config.schema.current
            && self.dir == host.engine.schema.dir
    }
}

/// A reverse-table warmup is useful only for the exact schema/configuration
/// that requested it. Disk parsing never owns the input Host mutex.
struct ReverseWarmTarget {
    path: PathBuf,
    rule: Option<hufu_dict::ShuangpinRule>,
    schema_dir: PathBuf,
    config_rev: u64,
    resource_generation: u64,
}

impl ReverseWarmTarget {
    fn capture(host: &Host) -> Option<Self> {
        if host.engine.schema.reverse.is_some() {
            return None;
        }
        Some(Self {
            path: host.engine.schema.reverse_path.clone()?,
            rule: host.engine.schema.reverse_rule,
            schema_dir: host.engine.schema.dir.clone(),
            config_rev: config_rev(),
            resource_generation: host.engine.resource_generation(),
        })
    }

    fn apply(self, host: &mut Host, table: hufu_dict::annotation::ReverseTable) -> bool {
        if self.config_rev != config_rev()
            || self.resource_generation != host.engine.resource_generation()
            || self.schema_dir != host.engine.schema.dir
            || host.engine.schema.reverse.is_some()
            || host.engine.schema.reverse_path.as_ref() != Some(&self.path)
            || host.engine.schema.reverse_rule != self.rule
        {
            return false;
        }
        host.engine.schema.reverse = Some(table);
        host.engine.schema.reverse_path = None;
        true
    }
}

fn schema_watch_changed_files(
    base: &[(String, u64, i64)],
    current: &[(String, u64, i64)],
) -> Vec<String> {
    let mut changed: Vec<String> = current.iter()
        .filter(|row| !base.contains(row))
        .map(|(name, _, _)| name.clone())
        .collect();
    // A removed main/symbol table also requires a full reload. An empty list
    // would otherwise satisfy all(user_only) and leave its old entries alive.
    changed.extend(base.iter()
        .filter(|(name, _, _)| !current.iter().any(|(n, _, _)| n == name))
        .map(|(name, _, _)| name.clone()));
    changed
}

/// Caller holds the existing Host guard; never reacquire it in this helper.
fn apply_schema_watch_reload(
    host: &mut Host,
    target: &SchemaWatchTarget,
    schema: hufu_engine::PreparedSchema,
) -> std::io::Result<bool> {
    apply_preloaded_schema(host, target, &target.current, schema)
}

/// Lock-free schema reads must only commit against the Host they started from.
/// This also covers explicit HTTP/pipe selections and manual reloads.
fn apply_preloaded_schema(
    host: &mut Host,
    target: &SchemaWatchTarget,
    name: &str,
    schema: hufu_engine::PreparedSchema,
) -> std::io::Result<bool> {
    let expected_dir = hufu_engine::Engine::resolve_data_sub(
        &target.data_dir, &target.schema_dir,
    ).join(name);
    if !target.is_current(host) || schema.schema.dir != expected_dir {
        return Ok(false);
    }
    host.engine.apply_prepared_schema(name, schema)?;
    host.session.clear();
    Ok(true)
}

const INDEX_HTML: &str = include_str!("../../../../settings-ui/index.html");

/// 【打赏码 2026-10-26】关于页打赏码图片（include_bytes 进 exe 自包含，
/// 发行线零改动；设置页 <img src="/donate.png"> 取用）。
const DONATE_PNG: &[u8] = include_bytes!("../../../../settings-ui/donate.png");

// 【新设置页 2026-10-31】构建期把 `settings-app/dist` 嵌进 exe；`/next`
// 与 `/assets/*` 由 `next_static` 直接服务，老 `/` 不受影响。
include!(concat!(env!("OUT_DIR"), "/next_assets.rs"));


/// 开发态接回终端（见文件头注释）。必须在任何 stdout/stderr 输出前调用。
/// 零依赖直声明（与 pipe/tray 同风格）；std 句柄懒初始化，Attach 成功后
/// 首次 println 即可写入父控制台。
#[cfg(windows)]
fn attach_console_for_dev(force: bool, dev_attach: bool) {
    const ATTACH_PARENT_PROCESS: usize = usize::MAX;
    // windows-sys 原型（保持零特性门）
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(dwProcessId: usize) -> i32;
        fn AllocConsole() -> i32;
        fn GetConsoleWindow() -> isize;
    }
    unsafe {
        if GetConsoleWindow() != 0 {
            return; // 已有控制台（终端里 cargo run / --console 二次调用）
        }
        if force {
            let _ = AllocConsole();
        } else if dev_attach {
            // 仅开发显式开关（HUFU_DEV_CONSOLE=1）时接回父控制台；默认零
            // 输出——安装器/Run/DLL 自愈等任何拉起方都静默（用户实测反馈：
            // 安装窗口出现装载日志会吓到人）。
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// 【重排防死机·进程级写死 2026-10-12】见 main() 调用点注释（作者令：
/// 亲和性半核掩码 + 输入/后台分级调度）。零依赖直声明（与
/// attach_console_for_dev 同风格）。结果落 diag\anti-freeze.log 一行
/// （取证生命线——出事时先看这两项是否真的生效）。
#[cfg(windows)]
fn anti_freeze_guards(data_dir: &std::path::Path) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetPriorityClass(h: isize, cls: u32) -> i32;
        fn GetProcessAffinityMask(h: isize, pmask: *mut usize, smask: *mut usize) -> i32;
        fn SetProcessAffinityMask(h: isize, mask: usize) -> i32;
    }
    unsafe {
        let h = GetCurrentProcess();
        let mut sys_mask: usize = 0;
        let mut proc_mask: usize = 0;
        // 【死赋值清扫 2026-10-26 审计】原 String::new() 初值从不被读——
        // 改延迟初始化（所有分支恰好赋值一次后使用）。
        let mask_line;
        let prio_line;
        // 1) 亲和性：系统可用逻辑核的最低半数（16 线程 → 0xFF；64 位
        //    usize 上限 64 核，更高核数机器只锁低 32 位——防死机目的
        //    是封顶振幅，锁 32 核已远超推理需要）。取「系统掩码里置
        //    位的低半数位」尊重异常拓扑（跳核分配）。
        if GetProcessAffinityMask(h, &mut proc_mask, &mut sys_mask) != 0 && sys_mask > 1 {
            let total = sys_mask.count_ones();
            let half = (total / 2).max(1).min(63) as u32;
            let mut mask: usize = 0;
            let mut left = half;
            let mut bit = 0u32;
            while left > 0 && bit < 64 {
                if (sys_mask >> bit) & 1 == 1 {
                    mask |= 1usize << bit;
                    left -= 1;
                }
                bit += 1;
            }
            if SetProcessAffinityMask(h, mask) != 0 {
                mask_line = format!("affinity ok mask=0x{mask:X} ({half}/{total} cores)");
            } else {
                mask_line = format!("affinity FAIL mask=0x{mask:X} (err {})", std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
            }
        } else {
            mask_line = "affinity SKIP (query fail)".into();
        }
        // Input pipe threads are explicitly +2 (base 10), preserving the
        // previous AboveNormal response priority. Keeping the process Normal
        // avoids promoting HTTP/model I/O and restores rerank pool -1 to base 7.
        if SetPriorityClass(h, scheduling::PROCESS_PRIORITY_CLASS) != 0 {
            prio_line = "priority ok Normal; input threads Highest (base 10)".into();
        } else {
            prio_line = format!("priority FAIL (err {})", std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
        }
        let diag = hufu_engine::diag_dir(data_dir);
        let _ = std::fs::create_dir_all(&diag);
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(diag.join("anti-freeze.log"))
            .and_then(|mut f| {
                use std::io::Write;
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                writeln!(f, "[{ts}] pid={} {mask_line}; {prio_line}", std::process::id())
            });
        eprintln!("anti-freeze: {mask_line}; {prio_line}");
    }
}

/// 默认数据目录。
/// - Windows：exe 同目录下的「数据」（安装布局 %LOCALAPPDATA%\HuFu\数据）。
///   不用相对路径 hufu-data——CWD 不可控（开机自启/explorer 中转启动时
///   CWD 是 system32 等），相对默认会凭空建出错误目录。
/// - 其他平台（Linux）：`$XDG_DATA_HOME/hufu/数据`（回退
///   `~/.local/share/hufu/数据`）。`resolve_data_sub` 以父级为安装根，
///   于是 码表/模型 自然落在 `~/.local/share/hufu/` 下。
fn default_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .map(|d| d.join("数据"))
            .unwrap_or_else(|| PathBuf::from("hufu-data"))
    }
    #[cfg(not(windows))]
    {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| {
                let home = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                home.join(".local").join("share")
            });
        base.join("hufu").join("数据")
    }
}

/// 【2026-11-02 P2】一次 bind 成功就返回监听器（不 drop 再 bind）。
/// 首选端口被系统保留/占用时按固定候选顺序回退；全失败返回 None，
/// 主循环稍后重试（管道服务不受影响）。
fn bind_http_listener(preferred: u16) -> Option<(u16, std::net::TcpListener)> {
    for cand in [preferred, 17890, 17891, 17892, 17893, 17894, 27890] {
        match std::net::TcpListener::bind(("127.0.0.1", cand)) {
            Ok(l) => return Some((cand, l)),
            Err(e) => eprintln!("HTTP 候选端口 {cand} 不可用: {e}"),
        }
    }
    None
}

/// 【设置页端口握手 2026-11-05】把实际监听端口写到
/// `%LOCALAPPDATA%\HuFu\http_port.txt`：设置壳（hufu-settings.exe）原来只能按
/// 固定候选表猜端口，4390 被系统保留/被别家占用时 server 换到 17890，
/// 壳探不到就停在一个"猜出来的端口"上，点多少次重试都连不上。
/// 落盘后壳优先读这个文件，端口怎么变都能找到；壳侧仍会用 /api/about 复核，
/// 文件过期/伪造不会导致连错服务。
#[cfg(windows)]
fn write_http_port_file(port: u16) {
    let Some(base) = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from) else {
        return;
    };
    let dir = base.join("HuFu");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("http_port.txt");
    // 写临时文件再改名：壳可能正在读，读到半个端口号会解析失败
    let tmp = dir.join("http_port.txt.tmp");
    let body = format!("{port}\r\n");
    if std::fs::write(&tmp, body.as_bytes()).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
        return;
    }
    // 改名失败（杀软/占用）退回直接写——单行小文件，最坏是壳读空一次
    let _ = std::fs::write(&path, body.as_bytes());
}

#[cfg(not(windows))]
fn write_http_port_file(_port: u16) {}

/// 【2026-11-05 支持取证】启动/退出原因落盘到 %LOCALAPPDATA%\HuFu\server-start.log。
/// GUI 子系统没有控制台，用户反馈「hufu-server 闪一下就没了」时这是唯一能拿到
/// 原因的地方（单实例让路 / 数据目录不可写 / 引擎初始化失败 / 端口绑定结果）。
fn log_startup(msg: &str) {
    #[cfg(windows)]
    {
        let Some(base) = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from) else {
            return;
        };
        let dir = base.join("HuFu");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("server-start.log");
        if std::fs::metadata(&path).map(|m| m.len() > 256 * 1024).unwrap_or(false) {
            let _ = std::fs::rename(&path, dir.join("server-start.old.log"));
        }
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let _ = writeln!(f, "[{ts}] pid={} {msg}", std::process::id());
        }
    }
}

/// 构建标记：同版本号重打包时用来区分新旧包（/api/about 与设置页日志都会带）。
const BUILD_TAG: &str = "2026-11-10-v1.9.9.4-r2";

fn main() {
    #[cfg(all(windows, not(feature = "console")))]
    {
        let force = std::env::args().any(|a| a == "--console");
        let dev = std::env::var("HUFU_DEV_CONSOLE")
            .map(|v| v == "1")
            .unwrap_or(false);
        attach_console_for_dev(force, dev);
    }
    let mut args = std::env::args().skip(1);
    let mut data_dir = std::env::var("HUFU_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| default_data_dir());
    let mut port: u16 = 4390;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--data" => {
                if let Some(v) = args.next() {
                    data_dir = PathBuf::from(v);
                }
            }
            "--port" => {
                if let Some(v) = args.next() {
                    port = v.parse().unwrap_or(4390);
                }
            }
            _ => {}
        }
    }
    log_startup(&format!(
        "start build={BUILD_TAG} exe={:?} data={:?} port_arg={port}",
        std::env::current_exe().ok(),
        data_dir
    ));
    if let Err(e) = std::fs::create_dir_all(&data_dir) {
        eprintln!("数据目录不可创建: {e}");
        log_startup(&format!("exit: data dir create failed: {e}"));
        std::process::exit(1);
    }
    // 【渲染缓存 2026-10-16】ssf-render 锁前分发拿不到 Host——数据目录
    // 存全局供指纹计算（皮肤缓存目录/overrides/config 的 stat）。
    let _ = DATA_DIR.set(data_dir.clone());
    // 【单实例互斥 2026-09-11】此前靠 4390 端口 bind 冲突兜底，但管道
    // 线程先于 HTTP 启动 → 双实例并存窗口期（双 pipe、双托盘消息窗）。
    // 命名互斥体进程级兜底：已存在即本进程直接退（老实例继续服务）。
    // 【渲染预热风暴修复 2026-10-29】预热线程原挂在此处（互斥体之前）
    // ——每个被 DLL 自愈/渲染链拉起的临时服务器都会先甩出渲染驱动
    // powershell 再被互斥体秒退：powershell 独立存活→DLL 再拉下一个
    // 服务器→每 ~3s 一轮「冷启动+进程创建」无限风暴（用户实锤「后台
    // 一直有东西在跑」）。预热只允许互斥体胜者（常驻实例）做。
    #[cfg(windows)]
    if sys_win::already_running() {
        eprintln!("hufu-server 已在运行（命名互斥体命中），本实例退出");
        log_startup("exit: already running (single-instance mutex)");
        std::process::exit(0);
    }
    #[cfg(unix)]
    if sys_unix::already_running(&data_dir) {
        eprintln!("hufu-server 已在运行（flock 命中），本实例退出");
        std::process::exit(0);
    }
    // 【渲染预热 2026-10-16】启动即后台预热全部 ssf 皮肤渲染缓存（见
    // warm_render_cache_throttled 注释）——设置页首次打开列表就能秒切。
    // 必须在单实例互斥体之后（见上），仅常驻实例预热。
    std::thread::spawn(warm_render_cache_throttled);
    // 【DPI 感知 2026-09-11】server 代画候选窗此前按 96-DPI 逻辑像素
    // 当物理像素用：进程默认 DPI-unaware，窗口被系统拉伸模糊、坐标
    // 与 DLL（物理像素）错位。声明 Per-Monitor V2 后按窗口实际 DPI
    // 缩放渲染（candwin.rs render_frame），与 candwin2 同款语义。
    #[cfg(windows)]
    sys_win::declare_per_monitor_dpi();
    // 【重排防死机·写死 2026-10-12 作者令】2026-10-11~12 取证：逐键
    // 全核 AVX 爆发引发「深省电→爆频」电源管理震荡，AMD APU 平台
    // 状态机在转换处整机挂死（SoC 级、看门狗复位）。两条进程级铁律
    // （详见 E:\DSH-KF\虎符重排打包强制规范.md，对所有重排引擎版本
    // 长期有效；此前由外部 hufu-guard.ps1 临时兜底，现写死进本体）：
    // 1) 亲和性锁最低半数逻辑核（16 线程机=掩码 0xFF/255）——重排
    //    脉冲振幅封顶一半；native llama.cpp 线程池（FFI 无线程数
    //    参数）同样被进程亲和性兜住。
    // 2) Normal process + dedicated input threads +2: input retains base 10,
    //    background work stays at 8, Rust pool -1 is 7. Native internal threads
    //    are not assumed to inherit the Rust pool's EcoQoS or foreground yield.
    // 失败（权限/容器）不阻断启动——仅记录，守护脚本/用户可补。
    #[cfg(windows)]
    anti_freeze_guards(&data_dir);
    let host = match Host::new(&data_dir) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("引擎初始化失败: {e}");
            log_startup(&format!("exit: engine init failed: {e}"));
            std::process::exit(1);
        }
    };
    // 【字体文件夹退役 2026-10-09】私用字体装载删除——用户定调下拉只列
    // 系统已装字体（霞鹜优先/雅黑兜底），数据\字体 文件夹不再使用。
    {
        // 【性能插桩】main 侧总戳（与 host.rs 的 Host::new 打点配套）
        // 【轮转 2026-09-11】启动追加了无上限增长——超 4MB 翻转 .old
        use std::io::Write;
        let diag = hufu_engine::diag_dir(&data_dir);
        let p = diag.join("startup-trace.txt");
        let _ = std::fs::create_dir_all(&diag);
        if std::fs::metadata(&p)
            .map(|m| m.len() > 4 << 20)
            .unwrap_or(false)
        {
            let _ = std::fs::rename(&p, diag.join("startup-trace.old.txt"));
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
        {
            let _ = writeln!(f, "--- Host::new 完成（含 spawn 前全部同步工作）---");
        }
    }
    let shared = Arc::new(Mutex::new(host));
    // 【/jq→补充语料 2026-09-06】weight API 运行时触发整句模型重载
    // 需要 'static 句柄——全局登记。
    let _ = HOST_HANDLE.set(shared.clone());
    // 【2026-11 端口被系统保留的修复】Windows 的 Hyper-V/WSL 动态端口保留
    // 会把 4390 圈进去（用户实测排除段 4324-4423 命中 4390），bind 报
    // WSAEACCES(10013)。旧实现 HTTP 失败即 exit(1) → 管道线程随进程一起死，
    // 输入法整个打不了字（重装/重启后必现，见 21:04 事故）。
    // 【2026-11-02 P2】一次 bind 成功就保留 listener 直接交给 serve
    // （不再 drop 后二次 bind，消 TOCTOU）；全失败时先跑管道，主循环 5s
    // 重探，HTTP 恢复后设置页自动可用。
    let (chosen_port, mut listener) = match bind_http_listener(port) {
        Some((p, l)) => (p, Some(l)),
        None => (port, None),
    };
    if listener.is_some() {
        if chosen_port != port {
            eprintln!("HTTP 端口 {port} 不可用（系统保留/占用），改用 {chosen_port}");
        }
        log_startup(&format!("http listening on 127.0.0.1:{chosen_port} (preferred {port})"));
        write_http_port_file(chosen_port);
    } else {
        // 【审计 P2-A 2026-11-05】全候选 bind 失败 → 管道模式：此前仍打
        // "listening"（假成功）且把未监听的首选口写进端口文件，恰在排查
        // 「连不上」时误导支持方向。现如实记 FAILED 且不写端口文件（壳
        // 按无文件处理直接候选表探测，不被死端口带偏）。
        log_startup(&format!(
            "http bind FAILED (all candidates, preferred {port}); pipe-only, retry 5s"
        ));
    }
    let addr = format!("127.0.0.1:{chosen_port}");
    platform::set_http_port(chosen_port);

    // 前端 IPC 独立线程（Windows 命名管道 `\\.\pipe\hufu-ime`，Unix
    // `$XDG_RUNTIME_DIR/hufu-ime.sock`）——非 Windows 此前未启动 unix 分支。
    {
        let p = shared.clone();
        std::thread::spawn(move || {
            if let Err(e) = pipe::run_pipe(p) {
                eprintln!("IPC 服务退出: {e}");
            }
        });
    }

    // 整句模型后台装载：Host::new 只载词典（秒级），此处线程不持锁
    // 载 ngram（~10s），载完短锁热挂。期间管道/设置页/打字照常
    //（词典模式），整句能力稍后自动就位——修「装完要等好久才能
    // 正常打字」：管道不再被模型加载阻塞。
    spawn_sentence_reload(shared.clone(), false);
    // 【性能】反查表后台预热：启动路径已不载（懒加载省冷启动 ~700ms），
    // 此处稍等片刻（让位 ngram/打字 IO）后装表，用户首按反查前缀
    // （默认 `）前即已就绪。
    {
        let shared_bg = shared.clone();
        let _ = std::thread::Builder::new()
            .name("hufu-reverse-warm".into())
            .spawn(move || {
                // 【T2-4 2026-11-07】2s→6s：错峰启动盘 IO 高峰（server 起
                // 动+词典+ngram 并发读盘），减首分把按键撞上 700ms 锁内
                // 装表的概率；错过窗口首按反查自动懒加载兜底。
                std::thread::sleep(std::time::Duration::from_secs(6));
                let target = {
                    let h = shared_bg.lock().unwrap_or_else(|p| p.into_inner());
                    ReverseWarmTarget::capture(&h)
                };
                if let Some(target) = target {
                    match hufu_engine::Engine::prepare_reverse_table(&target.path, target.rule) {
                        Ok(table) => {
                            let mut h = shared_bg.lock().unwrap_or_else(|p| p.into_inner());
                            target.apply(&mut h, table);
                        }
                        Err(e) => eprintln!("反查表后台预热失败: {e}"),
                    }
                }
            });
    }

    // 【拖入模型自动生效 2026-09-10】无模型小包用户事后把模型文件拖进
    // 目录，此前不会自动装载——须切一次方案/重载一次码表才生效（用户
    // 实测确认）。本线程每 2s 探测模型文件（GGUF 重排 + ngram 整句），
    // 「先缺后在且尺寸稳定（拷贝完成：两轮同 size+mtime）」边沿触发
    // 一次 reload_sentence_bg——GGUF 补建重排线程、ngram 后台装载、
    // 整句门控判断一条通道全办（幂等：BUSY 闸门+装载内部门控）。
    // 启动时已在场的文件视为「启动路径已装载」不触发；文件被删除重置
    // 边沿（再次拖入可再触发）；装载失败（文件损坏）不重试，手动重载
    // 码表仍可救。探测开销：每 2s 两次 metadata 读取，可忽略。
    //（5s→2s 2026-09-10：稳定判定占一轮周期，2s 周期把「拖入到触发」
    // 从平均 ~7.5s 缩到 ~3s；两轮同参的防半截拷贝语义不变。）
    {
        let shared_w = shared.clone();
        let data_dir_w = data_dir.clone();
        let _ = std::thread::Builder::new()
            .name("hufu-model-watch".into())
            .spawn(move || {
                let stat_of = |p: &std::path::Path| -> Option<(u64, i64)> {
                    let m = p.metadata().ok()?;
                    Some((
                        m.len(),
                        m.modified()
                            .ok()?
                            .duration_since(std::time::UNIX_EPOCH)
                            .ok()?
                            .as_secs() as i64,
                    ))
                };
                // 【指纹 2026-10-03】(gguf 数, 最新 mtime)——拖入/删除/
                // 换任意名 gguf 都构成边沿;旧探针只看第一个找到的文件。
                let gguf_stat = |data_dir: &std::path::Path| -> Option<(u64, i64)> {
                    let model_dir = hufu_engine::Engine::resolve_data_sub(data_dir, "模型");
                    let mut count: u64 = 0;
                    let mut newest: i64 = 0;
                    for e in std::fs::read_dir(&model_dir).ok()? {
                        let e = e.ok()?;
                        let p = e.path();
                        if !p
                            .extension()
                            .map(|x| x.eq_ignore_ascii_case("gguf"))
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        let md = std::fs::metadata(&p).ok()?;
                        count += 1;
                        if let Ok(mt) = md.modified() {
                            if let Ok(d) = mt.duration_since(std::time::UNIX_EPOCH) {
                                newest = newest.max(d.as_secs() as i64);
                            }
                        }
                    }
                    if count == 0 {
                        return None;
                    }
                    Some((count, newest))
                };
                // 状态机：0=不在 1=首轮见 2=稳定（两轮同参）3=消失
                // prev 永远同步为本轮快照（cur）。
                let step = |prev: &mut Option<(u64, i64)>, cur: Option<(u64, i64)>| -> u8 {
                    let old = prev.take();
                    *prev = cur;
                    match (old, cur) {
                        (None, None) => 0,
                        (None, Some(_)) => 1,
                        (Some(_), None) => 3,
                        (Some(p), Some(c)) => {
                            if p == c {
                                2
                            } else {
                                1
                            }
                        }
                    }
                };
                let mut prev_gguf: Option<(u64, i64)> = None;
                let mut prev_ngram: Option<(u64, i64)> = None;
                let mut seen_gguf = false; // 已在场/已触发过（防重复）
                let mut seen_ngram = false;
                let mut first_round = true;
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    let (ngram_path, rerank_enabled) = {
                        let h = shared_w.lock().unwrap_or_else(|p| p.into_inner());
                        (
                            hufu_engine::Engine::resolve_data_sub(
                                &data_dir_w,
                                &h.engine.config.sentence.ngram_path,
                            ),
                            h.engine.config.sentence.rerank.enabled,
                        )
                    };
                    // 【ngram 自动探测 2026-10-09 二十】与装载计划同口径：
                    // config 路径不存在时探测「模型」目录最大 .bin——拖
                    // 任意名 ngram 进来 watch 线程才能看到边沿触发装载。
                    // 【指纹改 2026-09-25】旧探针只看「最大 bin 大小」，
                    // 拖入比现有更小的模型时统计量不变→不触发重载。
                    // 改为指纹（bin 数量, 最新 mtime）：任意拖入/删除
                    // 都构成边沿；装载端逐候选试读，02/03/04 魔数自适配。
                    let ngram_stat = |cfg_p: &std::path::Path, data_dir: &std::path::Path| -> Option<(u64, i64)> {
                        if cfg_p.exists() {
                            return stat_of(cfg_p);
                        }
                        let model_dir = hufu_engine::Engine::resolve_data_sub(data_dir, "模型");
                        let mut newest: i64 = 0;
                        let mut count: u64 = 0;
                        for e in std::fs::read_dir(&model_dir).into_iter().flatten().filter_map(|e| e.ok()) {
                            let p = e.path();
                            if !p.extension().map(|x| x.eq_ignore_ascii_case("bin")).unwrap_or(false) {
                                continue;
                            }
                            let md = match std::fs::metadata(&p) {
                                Ok(m) => m,
                                Err(_) => continue,
                            };
                            count += 1;
                            if let Ok(mt) = md.modified() {
                                if let Ok(d) = mt.duration_since(std::time::UNIX_EPOCH) {
                                    newest = newest.max(d.as_secs() as i64);
                                }
                            }
                        }
                        if count == 0 {
                            return None;
                        }
                        Some((count, newest))
                    };
                    let cur_gguf = if rerank_enabled {
                        gguf_stat(&data_dir_w)
                    } else {
                        None
                    };
                    let cur_ngram = ngram_stat(&ngram_path, &data_dir_w);
                    let g = step(&mut prev_gguf, cur_gguf);
                    let n = step(&mut prev_ngram, cur_ngram);
                    // 启动首轮在场：视为已装载（启动路径自己会装），不算边沿
                    if first_round {
                        first_round = false;
                        if cur_gguf.is_some() {
                            seen_gguf = true;
                        }
                        if cur_ngram.is_some() {
                            seen_ngram = true;
                        }
                        continue;
                    }
                    if g == 3 {
                        seen_gguf = false;
                    }
                    if n == 3 {
                        seen_ngram = false;
                    }
                    let trig = (g == 2 && !seen_gguf) || (n == 2 && !seen_ngram);
                    if g == 2 {
                        seen_gguf = true;
                    }
                    if n == 2 {
                        seen_ngram = true;
                    }
                    if trig {
                        eprintln!("模型监视：检测到新拖入的模型文件，自动装载（GGUF/整句通道）");
                        reload_sentence_bg(false, false);
                    }
                }
            });
    }

    // 【码表实时生效 2026-11】方案目录文件变化自动重载（语言栏
    // 「重载码表」菜单已删——改完码表不用再手点，保存即生效）。每
    // 500ms 指纹轮询（文件名+尺寸+mtime；只看 Schema::load 消费的
    // 扩展名 txt/注释/拆分/dict.yaml，tmp/bak/swp 噪声不进指纹），
    // 两轮稳定才触发（编辑器分步写/大码表拷贝中途尺寸持续变化=不
    // 稳定不触发；极端停顿误载的残表也会在写入完成后下一轮签名再
    // 变化自愈重载）。端到端延迟 ≈1~1.5s。
    // 分档重载：
    // ①仅 用户调整/用户词 变化 → reload_user_data 轻路径：不清组段
    //   （打字无感）、不重建整句。引擎自身的调整落盘（置顶/删词等）
    //   也走此档——内存态与文件已同步，回读幂等，仅一次冗余解析；
    // ②其余（主码表/符号表/补充语料/反查表…）→ 与旧菜单同源全量：
    //   switch_schema(当前) + session.clear + reload_sentence_bg(true,
    //   true)。打字保护：组段未闭合（!is_idle）时等空档再动（60s 强制
    //   兜底），避免清掉在打的输入串。
    // 解析失败（文件写错/编码坏）保持旧码表不动（Schema::load 失败
    // 在替换前返回），指纹照常前移防重试风暴；切方案换目录时基线随
    // 之重置（切方案本身已装载，不双触发）。
    {
        let shared_w = shared.clone();
        let _ = std::thread::Builder::new()
            .name("hufu-schema-watch".into())
            .spawn(move || {
                // 指纹：(文件键 stem|ext, 尺寸, mtime秒) 有序表
                let fingerprint = |dir: &std::path::Path| -> Option<Vec<(String, u64, i64)>> {
                    let mut v: Vec<(String, u64, i64)> = Vec::new();
                    for e in std::fs::read_dir(dir)
                        .ok()?
                        .into_iter()
                        .flatten()
                    {
                        let p = e.path();
                        if !p.is_file() {
                            continue;
                        }
                        let ext = p
                            .extension()
                            .map(|x| x.to_string_lossy().to_lowercase())
                            .unwrap_or_default();
                        let stem = p
                            .file_stem()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default();
                        // 只收 Schema::load 消费的扩展名；yaml 仅
                        // <名>.dict.yaml（Rime 词典），其余 yaml 噪声跳过
                        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        let consumed = match ext.as_str() {
                            "txt" | "注释" | "拆分" => true,
                            "yaml" => name.ends_with(".dict.yaml"),
                            _ => false,
                        };
                        if !consumed {
                            continue;
                        }
                        let Ok(md) = std::fs::metadata(&p) else {
                            continue;
                        };
                        let mtime = md
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        v.push((format!("{stem}|{ext}"), md.len(), mtime));
                    }
                    v.sort();
                    Some(v)
                };
                let mut base: Vec<(String, u64, i64)> = Vec::new();
                let mut prev: Vec<(String, u64, i64)> = Vec::new();
                let mut base_dir = std::path::PathBuf::new();
                let mut armed_since: Option<std::time::Instant> = None;
                let mut first_round = true;
                loop {
                    // 【500ms 轮询】方案目录一轮 read_dir+几次 stat 在
                    // 微秒级——开销可忽略（每秒 2 轮×~6 文件仍远低于
                    // 千分之一核）。两轮稳定=改动到生效 ≈1~1.5s。
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    // 当前方案目录（切方案后跟着走；短锁只取两个字符串）
                    let target = {
                        let h = shared_w.lock().unwrap_or_else(|p| p.into_inner());
                        SchemaWatchTarget::capture(&h)
                    };
                    let dir = &target.dir;
                    let current = &target.current;
                    let Some(cur) = fingerprint(&dir) else {
                        continue; // 方案目录不在/不可读：静默等下一轮
                    };
                    // 首轮 or 目录切换：换基线不触发（切方案路径已装载）
                    if first_round || *dir != base_dir {
                        first_round = false;
                        base_dir = dir.clone();
                        base = cur.clone();
                        prev = cur;
                        armed_since = None;
                        continue;
                    }
                    if cur == base {
                        prev = cur;
                        armed_since = None;
                        continue; // 无变化（回落=编辑中途放弃）
                    }
                    if cur != prev {
                        // 还在变（编辑器分步写/拷贝中）：等稳定
                        prev = cur;
                        armed_since = None;
                        continue;
                    }
                    // 稳定的变化：cur != base && cur == prev → 分档重载
                    let changed = schema_watch_changed_files(&base, &cur);
                    let user_only = changed
                        .iter()
                        .all(|n| n == "用户调整|txt" || n == "用户词|txt");
                    if user_only {
                        let mut h = shared_w.lock().unwrap_or_else(|p| p.into_inner());
                        if !target.is_current(&h) {
                            continue;
                        }
                        h.engine.reload_user_data();
                        eprintln!("码表监视：用户调整/用户词变化，轻量重载完成");
                        // 【云同步 2026-10-28】变化通知同步线程（防抖后
                        // 上传；自写回环无害——内容与上次一致即跳过上传）
                        sync::notify("码表变化");
                    } else {
                        // 打字保护：组段未闭合等空档（60s 强制兜底）
                        // 【死赋值清扫 2026-10-26 审计】原 false 初值从不被
                        // 读——改表达式直取。
                        let defer = {
                            let h = shared_w.lock().unwrap_or_else(|p| p.into_inner());
                            if !target.is_current(&h) {
                                continue;
                            }
                            !h.session.is_idle()
                        };
                        if defer {
                            let elapsed_ok = armed_since
                                .map(|t| t.elapsed().as_secs() < 60)
                                .unwrap_or(true);
                            if armed_since.is_none() {
                                armed_since = Some(std::time::Instant::now());
                            }
                            if elapsed_ok {
                                continue; // 下一轮再看（组段通常秒级闭合）
                            }
                            eprintln!("码表监视：组段迟迟未闭合，60s 到点强制全量重载");
                        }
                        // 【流畅度二批 2026-11-07】重载装载段出锁
                        //（原锁内 switch_schema = load 0.05-1s + apply，
                        // 云同步落表后首键被顶）：取路径 → 放锁装载 →
                        // 短锁应用。配置/路径快照在前后两段核对；装载
                        // 期间用户切方案或保存设置，旧结果作废并下一轮
                        // 重新观察，不能回切旧方案或清空新方案的组字。
                        let ok = {
                            let loaded = hufu_engine::Engine::prepare_schema_for(
                                &target.data_dir,
                                &target.config,
                                current,
                            );
                            let mut h = shared_w.lock().unwrap_or_else(|p| p.into_inner());
                            if !target.is_current(&h) {
                                continue;
                            }
                            match loaded {
                                Ok(schema) => {
                                    match apply_schema_watch_reload(&mut h, &target, schema) {
                                        Ok(true) => true,
                                        Ok(false) => continue,
                                        Err(_) => false,
                                    }
                                }
                                Err(_) => false,
                            }
                        };
                        if ok {
                            eprintln!(
                                "码表监视：方案「{current}」目录变化（{:?}），全量重载完成",
                                changed
                            );
                            reload_sentence_bg(true, true);
                            // 【云同步 v3 2026-10-30】换主码表/快符等目录级
                            // 变化也通知同步（防抖 8s 后增量上传；同步线程
                            // 自己的写盘经 mtime 回拨不会误触发）
                            sync::notify("码表变化");
                        } else {
                            eprintln!("码表监视：全量重载失败（文件写错/编码坏），保持旧码表");
                        }
                    }
                    base = cur;
                    prev = base.clone();
                    armed_since = None;
                }
            });
    }

    // 【云同步 2026-10-28】P1 WebDAV 同步线程（独立线程+全超时，绝不错过
    // 打字路径；详见 sync.rs 模块头）。启动延迟 20s，周期 5min，码表
    // 变化/手动/设置保存触发。
    sync::spawn(shared.clone(), data_dir.clone());

    // Windows 托盘（双击开设置页 / 右键退出）
    #[cfg(windows)]
    {
        use std::sync::mpsc;
        let (quit_tx, quit_rx) = mpsc::channel::<()>();
        let (open_tx, open_rx) = mpsc::channel::<()>();
        let (focus_tx, focus_rx) = mpsc::channel::<()>();
        tray::spawn(quit_tx, open_tx, focus_tx, Some(shared.clone()));
        let url = format!("http://{addr}/next?shell=1");
        // 【设置窗聚焦 2026-10-10】Ctrl+Shift+H：只把已开的设置窗弹到
        // 最前（最小化恢复/被盖置顶），不开新窗。
        std::thread::spawn(move || {
            while focus_rx.recv().is_ok() {
                unsafe {
                    crate::sys_win::raise_settings_window();
                }
            }
        });
        std::thread::spawn(move || {
            // 【审计 P3 2026-11-05】MSDN：调用 ShellExecuteW 前应初始化
            // COM——个别默认浏览器/Shell 扩展走 COM/DDE 路径，未初始化
            // 可能 SE_ERR_DDEFAIL。APARTMENTTHREADED|DISABLE_OLE1DDE=
            // 0x2|0x4；S_FALSE(1) 也算已初始化，hr<0 才记日志。线程常
            // 驻，不配 CoUninitialize。
            unsafe {
                let hr = sys_win::co_init_apartment();
                if hr < 0 {
                    eprintln!("CoInitializeEx hr={hr:#x}（open-url 仍继续）");
                }
            }
            // 常驻循环：每次托盘信号都开窗口（旧版一次性线程导致第二次进不去）
            while open_rx.recv().is_ok() {
                // 【设置窗唯一性 2026-10-10】已开（枚举得到标题窗）先弹到
                // 最前——Ctrl+Alt+H 一直按不再一直弹新窗（用户实锤）；
                // 没找到才走开窗路径。
                if unsafe { crate::sys_win::raise_settings_window() } {
                    continue;
                }
                // 【新设置壳 2026-10-31】优先启动同目录的 hufu-settings.exe
                // （Win32+WebView2，默认/next）。没有壳时再回落 Edge --app。
                let exe_dir = std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.to_path_buf()));
                if let Some(shell) = exe_dir
                    .map(|d| d.join("hufu-settings.exe"))
                    .filter(|p| p.is_file())
                {
                    let mut c = std::process::Command::new(shell); // zi-ok: shell=ShellExecuteW 回退链首选项路径（非解释器）
                    // 【2026-11-09 根治】子进程不继承本进程 stdio：server 曾被
                    // codex 运行时拉起（管道句柄后失效），其拉起的设置壳/跟打器
                    // 全部死于 main 之前（零日志）。显式接 null，子进程不再受
                    // 父进程句柄状态牵连。
                    c.stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null());
                    c.arg("--url").arg(url.clone());
                    match c.spawn() {
                        Ok(child) => {
                            // 【P0-2d 2026-11-01】spawn 成功≠窗口会显示：壳自身
                            // 现有导航失败兜底/启动超时/单实例互斥（验收 D-1）。
                            // 这里只记 pid 供排查，不做 2s 复检回落 Edge——
                            // 复检窗口期（壳 1.5s 隐身期）必然误判，会与壳
                            // 自己的错误页/互斥机制打架（双窗口）。
                            eprintln!("设置壳已启动 pid={}（{}）", child.id(), url);
                            continue;
                        }
                        Err(e) => {
                            eprintln!("设置壳启动失败（{e}），回落浏览器窗口");
                        }
                    }
                }
                // 独立应用窗口（Chromium --app 模式）：有自己的任务栏图标、无地址栏，
                // 观感等同原生窗口。CreateProcess 不查 App Paths，须用完整路径；
                // Edge → Chrome → 默认浏览器三级回退（没装 Edge 的机器用 Chrome
                // 同样得到独立窗口）。窗口已开时再启动会聚焦/新开一窗。
                let pf86 = std::env::var("ProgramFiles(x86)").unwrap_or_default();
                let pf = std::env::var("ProgramFiles").unwrap_or_default();
                let pflocal = std::env::var("LOCALAPPDATA").unwrap_or_default();
                let app_arg = format!("--app={url}");
                // 【用户定稿】900×800 紧凑窗口（DIP）。Edge/Chrome 单实例驻留时
                // --window-size 会被忽略（参数转发给已有实例）——独立
                // user-data-dir 让设置窗口自成实例，尺寸参数永远生效，
                // 也避免与用户日常浏览器窗口互相干扰。
                let profile = std::env::var("LOCALAPPDATA")
                    .map(|p| format!("{p}\\HuFuSettingsProfile"))
                    .unwrap_or_else(|_| "HuFuSettingsProfile".to_string());
                // 【DPI 缩放修复】Edge/Chrome 清单自带 Per-Monitor V2，
                // --window-size/--window-position 一律按 DIP（96 基准逻辑
                // 像素）解释，与屏幕缩放无关。旧实现把固定 900,800 和按
                // 物理像素算的居中坐标当恒定值传：100% 时 DIP=物理像素没
                // 事，别的缩放全错——150% 机器窗口实占 1350×1200 物理像
                // 素（视觉大 1.5 倍），物理坐标又被当 DIP 用导致右/下溢出。
                // 改为主屏有效 DPI 把工作区折算成 DIP，在 DIP 空间截断
                // 900×800 并居中：任何缩放下窗口物理尺寸恒定（同一块屏
                // 上厘米宽不变、内容布局不变），小屏（如 1366×768@150%
                // 工作区 DIP 高仅 ~512）自动收窄不溢出。
                let (size_arg, pos_arg) = sys_win::settings_window_args();
                if std::env::var("HUFU_DEV_CONSOLE").is_ok() {
                    eprintln!("设置窗口参数: {size_arg} {pos_arg}");
                }
                let extra_args = [
                    format!("--user-data-dir={profile}"),
                    "--no-first-run".to_string(),
                    "--no-default-browser-check".to_string(),
                ];
                let browser = [
                    format!("{pf86}\\Microsoft\\Edge\\Application\\msedge.exe"),
                    format!("{pf}\\Microsoft\\Edge\\Application\\msedge.exe"),
                    format!("{pflocal}\\Google\\Chrome\\Application\\chrome.exe"),
                    format!("{pf}\\Google\\Chrome\\Application\\chrome.exe"),
                    format!("{pf86}\\Google\\Chrome\\Application\\chrome.exe"),
                ]
                .into_iter()
                .find(|p| std::path::Path::new(p).exists());
                let opened = match &browser {
                    Some(exe) => {
                        let mut c = std::process::Command::new(exe); // zi-ok: exe=卸载器等受控绝对路径（非解释器）
                        c.arg(&app_arg).arg(&size_arg).arg(&pos_arg);
                        for a in &extra_args {
                            c.arg(a);
                        }
                        c.spawn().is_ok()
                    }
                    None => false,
                };
                if !opened {
                    // 【零解释器铁律 2026-11-05】末级兜底原为 `cmd /C start`
                    // （拉起 cmd.exe 解释器，违反运行时零解释器铁律，见
                    // AGENTS.md）。改 ShellExecuteW 直开系统默认浏览器，
                    // 零子进程、行为与资源管理器双击一致。
                    // 【审计 P3 2026-11-05】返回值落取证（此前静默丢弃，
                    // 末级兜底失败无线索）。
                    if !sys_win::open_url_default(&url) {
                        eprintln!("open_url_default 末级兜底失败（{url}）");
                    }
                }
            }
        });
        std::thread::spawn(move || {
            if quit_rx.recv().is_ok() {
                // 【pid 路径修复 2026-09-11】旧实现用 current_dir()（GUI
                // 子系统 CWD 不可控，基本删不中）。谁都不写 server.pid
                //（历史上只有开发脚本假定它存在）——按脚本期望路径防御
                // 性清理一次。
                let _ = std::fs::remove_file(data_dir.join("server.pid"));
                std::process::exit(0);
            }
        });
    }

    let handler = Arc::new({
        let shared = shared.clone();
        move |req: &Request| -> Response { route(&shared, req) }
    });
    // 【2026-11-02 P2】listener 已 bind 直接 serve（TOCTOU 消除）；serve 失败
    // 或全端口不可用 → 5s 后重探重试，管道/打字线程不受影响。
    loop {
        if listener.is_none() {
            match bind_http_listener(port) {
                Some((p, l)) => {
                    platform::set_http_port(p);
                    write_http_port_file(p);
                    eprintln!("HTTP 端口 {p} 可用，开始服务");
                    // 【审计 P2-A 2026-11-05】恢复路径也落取证日志（此前只
                    // eprintln，GUI 子系统不可见，日志缺恢复事件）。
                    log_startup(&format!(
                        "http recovered: listening on 127.0.0.1:{p} (preferred {port})"
                    ));
                    listener = Some(l);
                }
                None => {
                    eprintln!("HTTP 无可用端口，5s 后重试（输入法管道继续）");
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    continue;
                }
            }
        }
        if let Some(l) = listener.take() {
            if let Err(e) = http::serve(l, handler.clone()) {
                eprintln!("HTTP 服务失败: {e}（5s 后重试；输入法管道继续）");
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
}

/// 【/jq→补充语料 2026-09-06】weight API 运行时触发整句模型重载需要
/// 'static 句柄——main 里登记，全局登记。
static HOST_HANDLE: std::sync::OnceLock<std::sync::Arc<std::sync::Mutex<Host>>> =
    std::sync::OnceLock::new();

/// 配置版本号（CAS）：HTTP、管道、托盘和同步的配置变更都须推进。
/// 持 Host 锁期间读/比对/自增天然串行；仍用原子量是为了未来锁外
/// 读取不引入锁序问题。初始 1——首次 GET 拿到的 rev 就是 1，第一次写回
/// 时客户端带 1 与服务端一致，不会误报冲突。
static CONFIG_REV: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 【2026-11-11 并行测试互踩修复】CONFIG_REV 与词提码表缓存（trainer::sources::SOURCES）
/// 均为进程级全局：并行的路由测试（config CAS / trainer 词提）互推 rev、互切来源，
/// 会让对方观察到设计外的 409/503。触碰这两个全局的测试共持此锁串行。
#[cfg(test)]
pub(crate) static GLOBALS_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn config_rev() -> u64 {
    CONFIG_REV.load(std::sync::atomic::Ordering::Relaxed)
}

fn bump_config_rev() -> u64 {
    CONFIG_REV.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// 【卡死修复 2026-09-11】切方案/重载码表/改配置路径经此入口重建整句：
/// 旧 setup_sentence 在持锁状态同步载 546MB ngram（秒级~10s），期间
/// 全机按键/轮询阻塞。现统一为：独立线程短锁决策——门控不满足
///（切到非整句方案/关整句）立即拆旧模型（便宜）；teardown_old=真
///（方案切换，旧模型词典与新方案不符）也先拆——打字暂时走码表
///（词典模式），后台不持锁装载、载完短锁热挂（与启动路径同款）。
/// 调用方可能正持有 Host 锁（pipe dispatch/HTTP 路由/tray）：函数
/// 体内再入锁会死锁，故先 spawn 井线程、由它等锁释放。
pub fn reload_sentence_bg(teardown_old: bool, resupplement: bool) {
    std::thread::Builder::new()
        .name("hufu-sentence-reload-kick".into())
        .spawn(move || {
            let Some(shared) = HOST_HANDLE.get() else {
                return;
            };
            {
                let mut h = shared.lock().unwrap_or_else(|p| p.into_inner());
                if teardown_old || h.sentence_load_plan().is_none() {
                    h.engine.set_sentence_decoder(None);
                }
                // 拖入模型补装（原 setup_sentence 尾部语义）：rerank 线程
                // 缺位而 qwen 模型如今在场 → 补建
                h.ensure_rerank_if_late();
            }
            spawn_sentence_reload(shared.clone(), resupplement);
        })
        .ok();
}

/// 整句模型后台装载（启动与 /jq 加权后共用）：短锁取装载计划
///（resupplement=true 时先重读 补充语料.txt 刷新内存快照——补充语料
/// 只在模型装载时生效，写入后必须重载模型），不持锁载 ngram
///（page cache 热时 ~2s），载完短锁热挂。期间管道/设置页/打字照常
///（旧模型继续服务）。
/// 【加载去重 2026-09-11】连续触发（weight API 连续调/快速切方案）
/// 不再各起一个装载线程并发载 N 份 546MB：BUSY 闸门 + PENDING 重跑，
/// 装载串行、最后一次请求语义不丢。
static NGRAM_LOAD_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static NGRAM_LOAD_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// 装载与按键都推进代际，旧预热不会被下一轮装载重新激活。
pub(crate) struct NgramWarmEpoch(std::sync::atomic::AtomicU64);
impl NgramWarmEpoch {
    pub(crate) fn advance(&self) -> u64 {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed).wrapping_add(1)
    }
    fn is_current(&self, epoch: u64) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed) == epoch
    }
}
pub(crate) static NGRAM_WARM_EPOCH: NgramWarmEpoch =
    NgramWarmEpoch(std::sync::atomic::AtomicU64::new(0));

fn warm_model_pages(reader: &mut impl std::io::Read, active: impl Fn() -> bool) -> std::io::Result<bool> {
    if !active() { return Ok(false); }
    let mut buf = vec![0u8; 4 << 20];
    loop {
        // 先让路再读，已取消的预热不再额外发起一笔 4 MiB I/O。
        if !active() { return Ok(false); }
        if reader.read(&mut buf)? == 0 { return Ok(true); }
    }
}

#[cfg(test)]
mod ngram_warm_tests {
    use super::*;
    #[test]
    fn next_reload_never_revives_a_cancelled_warmup() {
        let epochs = NgramWarmEpoch(std::sync::atomic::AtomicU64::new(0));
        let old = epochs.advance();
        assert!(epochs.is_current(old));
        epochs.advance(); // first key cancels
        assert!(!epochs.is_current(old));
        let new = epochs.advance(); // another model load starts
        assert!(epochs.is_current(new));
        assert!(!epochs.is_current(old));
    }
    #[test]
    fn cancelled_warmup_reads_no_more_chunks() {
        struct Reader<'a>(&'a std::cell::Cell<usize>);
        impl std::io::Read for Reader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0.set(self.0.get() + 1);
                buf[0] = 1;
                Ok(1)
            }
        }
        let reads = std::cell::Cell::new(0);
        assert!(!warm_model_pages(&mut Reader(&reads), || false).unwrap());
        assert_eq!(reads.get(), 0);
        assert!(!warm_model_pages(&mut Reader(&reads), || reads.get() == 0).unwrap());
        assert_eq!(reads.get(), 1);
    }
}

/// 【批2-F 2026-11-09】暖走线程降权：进后台调度模式（CPU+I/O 双降权）。
/// 失败（含已在后台模式）静默保持原级。
/// 线程退出时系统自动恢复默认优先级，无需显式退出后台模式。
#[cfg(windows)]
fn warm_thread_background_mode() {
    use windows::Win32::System::Threading::{
        SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_PRIORITY,
    };
    unsafe {
        // GetCurrentThread() 伪句柄——本线程自身。
        let h = windows::Win32::System::Threading::GetCurrentThread();
        let _ = SetThreadPriority(
            h,
            THREAD_PRIORITY(THREAD_MODE_BACKGROUND_BEGIN.0 as i32),
        );
    }
}
#[cfg(not(windows))]
fn warm_thread_background_mode() {}

fn spawn_sentence_reload(shared: std::sync::Arc<std::sync::Mutex<Host>>, resupplement: bool) {
    use std::sync::atomic::Ordering;
    if NGRAM_LOAD_BUSY.swap(true, Ordering::SeqCst) {
        // 已有装载在跑：只记「再来一次」（装载完成后补跑，覆盖最新
        // 配置——补跑按重读补充语料语义，保证 weight 类变更生效）
        NGRAM_LOAD_PENDING.store(true, Ordering::SeqCst);
        return;
    }
    std::thread::Builder::new()
        .name("hufu-ngram-load".into())
        .spawn(move || {
            // 【坏模型健壮性 2026-11 / P1-3】装载线程 panic（坏模型/解码器
            // 内部越界）会把 NGRAM_LOAD_BUSY / NGRAM_LOAD_PENDING 永久打满
            // → 此后整句模型**永不重载**。守卫 Drop 兜底复位两个闸门 +
            // catch_unwind 兜住 body：panic 后落诊断，且下次触发仍可装载。
            struct LoadBusyGuard;
            impl Drop for LoadBusyGuard {
                fn drop(&mut self) {
                    NGRAM_LOAD_BUSY.store(false, Ordering::SeqCst);
                    NGRAM_LOAD_PENDING.store(false, Ordering::SeqCst);
                }
            }
            let _busy_guard = LoadBusyGuard;
            let body = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let mut first = true;
            loop {
                let warm_epoch = NGRAM_WARM_EPOCH.advance();
                let resupplement = if first { resupplement } else { true };
                first = false;
                let t0 = std::time::Instant::now();
                let plan = {
                    let mut h = shared.lock().unwrap_or_else(|p| p.into_inner());
                    if resupplement {
                        let p = h.engine.schema.dir.join("补充语料.txt");
                        match hufu_dict::supplement::Supplement::load(&p) {
                            Ok(s) => {
                                h.engine.schema.supplement = s;
                                h.engine.invalidate_supplement_cache();
                            }
                            Err(e) => eprintln!("补充语料重读失败: {e}"),
                        }
                    }
                    h.sentence_load_plan()
                };
                let Some((candidates, dict, supplement, weights)) = plan else {
                    break;
                };
                // 【候选逐试 2026-09-25】装载计划给出候选清单（config
                // 路径优先，其后「模型」目录全部 .bin 按 mtime 新→旧）。
                // 逐个试读——魔数不符/文件损坏的候选跳过，首个装载
                // 成功者生效（02/04 三阶、03 五阶由 Lm::load 自适配）。
                // 【性能】mmap 页缓存预热：v5 模型 546MB 惰性映射，首查
                // 缺页逐条读盘。冷启动时并行顺序读整文件填 page cache；
                // 重载时页缓存已热，顺序读很快返回。
                // 【批2-F 2026-11-09】暖走线程不扰前台：进后台调度模式
                // （THREAD_MODE_BACKGROUND_BEGIN——CPU+I/O 双降权）；
                // 首个按键到达即取消（键路径设置
                // NGRAM_WARM_EPOCH，每 4MB 块检查一次——冷启动用户
                // 开打时暖走立即让路，不再抢盘）。每次模型装载重开一个
                // 暖走窗口（重载/换方案后页缓存可能已失效）。
                let mut loaded_path: Option<std::path::PathBuf> = None;
                let mut last_err: Option<std::io::Error> = None;
                let mut dec_opt = None;
                for cand in &candidates {
                    {
                        let p = cand.clone();
                        std::thread::Builder::new()
                            .name("hufu-ngram-warm".into())
                            .spawn(move || {
                                let t0 = std::time::Instant::now();
                                warm_thread_background_mode();
                                if let Ok(mut f) = std::fs::File::open(&p) {
                                    match warm_model_pages(&mut f, || NGRAM_WARM_EPOCH.is_current(warm_epoch)) {
                                        Ok(false) => {
                                            eprintln!(
                                                "ngram 页缓存预热让路于首键（{:.1}s 处）",
                                                t0.elapsed().as_secs_f32()
                                            );
                                            return;
                                        }
                                        Err(e) => {
                                            eprintln!("ngram 页缓存预热跳过：{e}");
                                            return;
                                        }
                                        Ok(true) => {}
                                    }
                                }
                                eprintln!("ngram 页缓存预热完成（{:.1}s）", t0.elapsed().as_secs_f32());
                            })
                            .ok();
                    }
                    match hufu_sentence::SentenceEngine::load(
                        cand,
                        dict.clone(),
                        &supplement,
                        weights.clone(),
                    ) {
                        Ok(dec) => {
                            eprintln!(
                                "ngram 候选装载成功: {}（{}MB）",
                                cand.display(),
                                std::fs::metadata(cand).map(|m| m.len() >> 20).unwrap_or(0)
                            );
                            loaded_path = Some(cand.clone());
                            dec_opt = Some(dec);
                            break;
                        }
                        Err(e) => {
                            eprintln!("ngram 候选跳过 {}: {e}", cand.display());
                            last_err = Some(e);
                        }
                    }
                }
                let path = match loaded_path {
                    Some(p) => p,
                    None => {
                        let e = last_err.map(|e| e.to_string()).unwrap_or_default();
                        eprintln!("整句模型后台加载失败（无可用候选）: {e}");
                        NGRAM_LOAD_BUSY.store(false, Ordering::SeqCst);
                        return;
                    }
                };
                if let Some(dec) = dec_opt {
                    {
                        let mut h = shared.lock().unwrap_or_else(|p| p.into_inner());
                        // 装载期间用户可能切方案/关整句：只在仍满足
                        // 门控时挂载，否则弃用本次结果
                        if h.engine.config.schema.current.contains("整句")
                            && h.engine.config.sentence.enabled
                        {
                            h.engine
                                .set_sentence_decoder(Some(std::sync::Arc::new(dec)));
                            // set_sentence_decoder also installs the prepared
                            // user-word snapshot; do not rebuild it twice here.
                            eprintln!(
                                "整句引擎已加载（后台 {:.1}s）: {}",
                                t0.elapsed().as_secs_f32(),
                                path.display()
                            );
                        }
                    }
                }
                if !NGRAM_LOAD_PENDING.swap(false, Ordering::SeqCst) {
                    break;
                }
                eprintln!("整句模型装载：排队中的重载请求，补跑一轮");
            }
            NGRAM_LOAD_BUSY.store(false, Ordering::SeqCst);
            }));
            if body.is_err() {
                eprintln!("整句模型装载线程 panic（已兜底，闸门已复位，可再次触发重载）");
            }
        })
        .ok();
}

/// 清 补充语料.txt 同词旧行（`词 权重` 格式；# 注释行/空行保留）。
fn rewrite_supplement_lines(path: &std::path::Path, word: &str) {
    if let Ok(content) = std::fs::read_to_string(path) {
        let kept: Vec<&str> = content
            .lines()
            .filter(|l| {
                let t = l.trim();
                if t.is_empty() || t.starts_with('#') {
                    return true;
                }
                let first = t.split_whitespace().next().unwrap_or("");
                first != word
            })
            .collect();
        let mut s = kept.join("\n");
        if !s.is_empty() {
            s.push('\n');
        }
        let _ = std::fs::write(path, s.as_bytes());
        // 【审计】行数变化落 adj-audit.log（与 用户调整.txt 同款抓现场）
        if let Some(dir) = path.parent() {
            use std::io::Write;
            if let Ok(mut a) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("adj-audit.log"))
            {
                let _ = writeln!(
                    a,
                    "[server supplement] {word} 前={} 后={}",
                    content.lines().count(),
                    kept.len() + 1
                );
            }
        }
    }
}

/// 加词落盘（Web 设置页与 Linux 原生对话框共用）：写当前方案
/// `用户调整.txt`，同码同词旧行先清；`pos` 是选重位（0=置顶，1-99=固定
/// 第 N 候选，现有占位符先删再插）。成功后热重载用户数据。
pub(crate) fn add_user_word(
    host: &mut Host,
    code: &str,
    text: &str,
    pos: i64,
) -> Result<(), String> {
    let code = code.trim();
    let text = text.trim();
    if code.is_empty() || text.is_empty() {
        return Err("编码与词不能为空".into());
    }
    if !(0..=99).contains(&pos) {
        return Err("选重位须在 0-99".into());
    }
    // 隐私词（任意码）拒绝前台加词：{添加} 会随导出带走。
    if host.engine.schema.personal_has_text(text) {
        return Err(
            "「个人存储表」里的词不进用户调整（会随导出泄漏）——请直接编辑方案目录的 个人存储表.txt"
                .into(),
        );
    }
    let file = host.engine.schema.dir.join("用户调整.txt");
    rewrite_keep_lines(&file, code, text);
    // 第 pos 位现有候选恰是占位词（③④…）→ 先删它再添加（原位替换）。
    let del_line = if pos >= 1 {
        host.engine
            .placeholder_at_pos(code, pos as usize)
            .filter(|ph| ph != text)
            .map(|ph| format!("{{删除}}{code}\t{ph}\n"))
    } else {
        None
    };
    let line = if pos >= 1 {
        format!("{{添加}}{code}\t{text}\tp{pos}\n")
    } else {
        format!("{{添加}}{code}\t{text}\n")
    };
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .map_err(|e| format!("写入失败: {e}"))?;
    if let Some(dl) = del_line {
        f.write_all(dl.as_bytes())
            .map_err(|e| format!("写入失败: {e}"))?;
    }
    f.write_all(line.as_bytes())
        .map_err(|e| format!("写入失败: {e}"))?;
    host.engine.reload_user_data();
    Ok(())
}

/// 加权落盘（`/jq` 与 Web `/api/user_word/weight` 共用）：写当前方案
/// `补充语料.txt` 的 `词 权重`（同词旧行先清），并后台重载整句模型。
/// 个人存储表里的隐私词拒绝——不得进入补充语料明文/导出。
pub(crate) fn add_user_weight(host: &mut Host, text: &str, weight: i64) -> Result<(), String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("词不能为空".into());
    }
    if !(1..=1_000_000_000).contains(&weight) {
        return Err("权重须为正整数".into());
    }
    if host.engine.schema.personal_has_text(text) {
        return Err(
            "「个人存储表」里的词不受前台加权——请直接编辑方案目录的 个人存储表.txt".into(),
        );
    }
    let file = host.engine.schema.dir.join("补充语料.txt");
    rewrite_supplement_lines(&file, text);
    let line = format!("{text} {weight}\n");
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .map_err(|e| format!("写入失败: {e}"))?;
    f.write_all(line.as_bytes())
        .map_err(|e| format!("写入失败: {e}"))?;
    // 补充语料只在模型装载时生效：后台重载，期间旧模型继续服务。
    if let Some(h) = HOST_HANDLE.get() {
        spawn_sentence_reload(h.clone(), true);
    }
    Ok(())
}

/// 打开当前方案的个人存储表（隐私词库）。文件由方案目录模板提供；
/// 不存在时提示先切一次方案（Host 启动会补模板）。
pub(crate) fn open_personal(host: &Host) -> Result<(), String> {
    let path = host.engine.schema.dir.join("个人存储表.txt");
    if !path.is_file() {
        return Err("个人存储表不存在（切一次方案或重载码表后会生成模板）".into());
    }
    platform::open_path(&path);
    Ok(())
}

/// 【格式统一 2026-09-06】清 用户调整.txt 中同码同词旧行（四种标记
/// 行+旧 TSV 词行一起清——写入端只留最新操作，文件不膨胀且回放
/// 语义与追加日志等价）。
fn rewrite_keep_lines(path: &std::path::Path, code: &str, text: &str) {
    if let Ok(content) = std::fs::read_to_string(path) {
        let kept: Vec<&str> = content
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                let body = ["{置顶}", "{添加}", "{删除}", "{加权}"]
                    .iter()
                    .find_map(|m| t.strip_prefix(m))
                    .unwrap_or(t);
                let mut it = body.split('\t');
                let c = it.next().unwrap_or("").trim();
                let w = it.next().unwrap_or("").trim();
                !(c == code && w == text)
            })
            .collect();
        let mut s = kept.join("\n");
        if !s.is_empty() {
            s.push('\n');
        }
        let _ = std::fs::write(path, s.as_bytes());
    }
}

/// 【音效包 2026-10-30】四类事件 tag（pipe op 与 HTTP /api/sound 共用白名单）。
pub const SOUND_TAGS: [&str; 4] = ["key", "select", "commit", "page"];

/// 包名合法性：不含路径分隔符/..:/控制字符（防目录穿越），长度 ≤64。
pub fn sound_pack_name_ok(pack: &str) -> bool {
    !pack.is_empty()
        && !pack.contains(['\\', '/', ':'])
        && !pack.contains("..")
        && pack.chars().all(|c| !c.is_control())
        && pack.len() <= 64
}

/// tag → wav 路径：音效包优先（数据\音效\<pack>\<tag>.wav），包缺失/非法
/// 名回退根目录平铺（数据\音效\<tag>.wav，旧模式/自定义）。tag 须已过白名单。
pub fn sound_wav_path(data_dir: &std::path::Path, pack: &str, tag: &str) -> std::path::PathBuf {
    let root = data_dir.join("音效");
    let pack = pack.trim();
    if sound_pack_name_ok(pack) {
        let p = root.join(pack).join(format!("{tag}.wav"));
        if p.is_file() {
            return p;
        }
    }
    root.join(format!("{tag}.wav"))
}

/// 音效包目录列表：数据\音效\ 下四件（key/select/commit/page.wav）齐全的
/// 子目录才算包（半成品目录不进下拉）。排序稳定。
pub fn sound_pack_list(data_dir: &std::path::Path) -> Vec<String> {
    let root = data_dir.join("音效");
    let mut out: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&root) {
        for e in rd.flatten() {
            if !e.path().is_dir() {
                continue;
            }
            let Some(name) = e.file_name().to_str().map(|s| s.to_string()) else {
                continue;
            };
            if !sound_pack_name_ok(&name) {
                continue;
            }
            let complete = SOUND_TAGS
                .iter()
                .all(|t| e.path().join(format!("{t}.wav")).is_file());
            if complete {
                out.push(name);
            }
        }
    }
    out.sort();
    out
}

/// 预览图 Content-Type（按扩展名；未知回 octet-stream 让浏览器下载判定）。
/// 【审计 P3 2026-11-05】扩展名只做初筛，内容魔数终判：伪图片（改了
/// 扩展名的任意文件）不再被当 image/* 下发浏览器 <img>/GDI+ 解码——
/// 攻击面落系统解码器的通道被掐断。魔数不识别一律 octet-stream。
fn image_content_type(p: &std::path::Path, body: &[u8]) -> &'static str {
    let sniffed = if body.len() >= 8 && body[..8] == *b"\x89PNG\r\n\x1a\n" {
        Some("image/png")
    } else if body.len() >= 3 && body[..3] == *b"\xff\xd8\xff" {
        Some("image/jpeg")
    } else if body.len() >= 6 && (body[..6] == *b"GIF87a" || body[..6] == *b"GIF89a") {
        Some("image/gif")
    } else if body.len() >= 2 && body[..2] == *b"BM" {
        Some("image/bmp")
    } else if body.len() >= 12 && &body[..4] == b"RIFF" && &body[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    };
    if let Some(ct) = sniffed {
        return ct;
    }
    match p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        // 扩展名声称图片但魔数不匹配 → octet-stream（浏览器不渲染）
        Some("png") | Some("jpg") | Some("jpeg") | Some("gif") | Some("bmp") | Some("webp") => {
            "application/octet-stream"
        }
        _ => "application/octet-stream",
    }
}

/// 【SSF 真渲染】原生 helper 加载生产 DLL 的
/// hufu_test_skin_dump（连本进程拉当前皮肤真渲染）→ BMP。锁外执行
///（route 顶部提前分发）。
fn ssf_render_endpoint() -> Response {
    ssf_render_inner(None)
}

/// 【渲染预热 2026-10-16】30s 节流的后台预热：对全部 ssf 皮肤各渲一次
/// 填热 RENDER_CACHE（串行——渲染子进程经 pipe 拉皮肤，并发会互相等
/// 锁白抢 CPU）。已热的指纹命中直跳（40ms 内一个）。
static RENDER_WARM_LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn warm_render_cache_throttled() {
    // 没有渲染小助手就整体跳过：旧实现会对每个 ssf 皮肤各拉一次 PowerShell
    // 降级驱动，开机时满屏 PowerShell 进程（用户实锤）。
    if render_helper_path().is_none() {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let last = RENDER_WARM_LAST.load(std::sync::atomic::Ordering::Relaxed);
    if now.saturating_sub(last) < 30 {
        return;
    }
    RENDER_WARM_LAST.store(now, std::sync::atomic::Ordering::Relaxed);
    let Some(dir) = DATA_DIR.get() else { return };
    for e in crate::ssf::list_ssf(dir) {
        if e.error.is_some() {
            continue; // 坏皮不预热（渲染也会失败）
        }
        let id = e.id;
        let _ = ssf_render_inner(Some(&id));
    }
}

/// 【SSF 真渲染 2026-10-16】
/// `query_id`：要渲染的 ssf 皮肤 id（设置页传正在编辑的皮肤；None=
/// 当前上位）。经 HUFU_SKIN_DUMP_ID → DLL skin_for_render 拉指定皮肤
/// payload（含其 overrides；顶层 overlay 剥除，实时框只画候选窗本体）。
static DATA_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
/// 【渲染缓存 2026-10-16】key=皮肤 id（None=当前上位）；value=(指纹,
/// BMP)。指纹=皮肤缓存目录全部文件 stat + config.json 内容——皮肤/
/// 设置/上位变化自动失效。命中=零渲染直返（二次访问即时出图）。
static RENDER_CACHE: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, (u64, Vec<u8>)>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 渲染指纹：目录内文件 (len, mtime_ms) 序列 + config.json 内容 hash。
fn render_fingerprint(dir: &std::path::Path, with_config: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .collect();
    entries.sort();
    for p in entries {
        if let Ok(md) = std::fs::metadata(&p) {
            p.to_string_lossy().hash(&mut h);
            md.len().hash(&mut h);
            md.modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0)
                .hash(&mut h);
        }
    }
    if with_config {
        if let Some(root) = DATA_DIR.get() {
            if let Ok(c) = std::fs::read(root.join("config.json")) {
                c.hash(&mut h);
            }
        }
    }
    h.finish()
}

/// Resolve both files from the same verified package/generation.
fn render_helper_path() -> Option<std::path::PathBuf> {
    render_paths::resolve().map(|p| p.helper)
}

fn log_render_helper_missing() {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "实时预览不可用：安装目录/SystemIME 均无 hufu-render-helper.exe（不再回退 PowerShell，符合产品要求）"
        );
    }
}

fn render_output_path() -> PathBuf {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("hufu-ssf-render-{}-{stamp}-{sequence}.bmp", std::process::id()))
}

/// Bound cleanup as well: an OS termination failure must not turn a render
/// timeout back into an unbounded wait on the HTTP worker.
fn terminate_render_helper(child: &mut std::process::Child) -> std::io::Result<()> {
    let kill_error = child.kill().err();
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Err(error) => return Err(error),
            Ok(None) => {}
        }
        if started.elapsed() >= std::time::Duration::from_millis(500) {
            return Err(kill_error.unwrap_or_else(|| std::io::Error::new(
                std::io::ErrorKind::TimedOut, "终止渲染助手后仍未确认退出",
            )));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Poll and terminate the native helper with bounded render/cleanup budgets.
fn wait_render_helper(
    child: &mut std::process::Child,
    budget: std::time::Duration,
) -> std::io::Result<std::process::ExitStatus> {
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(error) => {
                if let Err(cleanup) = terminate_render_helper(child) {
                    eprintln!("渲染助手回收失败: {cleanup}");
                }
                return Err(error);
            }
        }
        let Some(remaining) = budget.checked_sub(started.elapsed()).filter(|d| !d.is_zero()) else {
            let detail = match terminate_render_helper(child) {
                Ok(()) => "皮肤渲染超过时间限制".to_string(),
                Err(cleanup) => {
                    eprintln!("渲染助手超时后回收失败: {cleanup}");
                    format!("皮肤渲染超过时间限制；回收失败: {cleanup}")
                }
            };
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, detail));
        };
        std::thread::sleep(remaining.min(std::time::Duration::from_millis(20)));
    }
}

fn ssf_render_inner(query_id: Option<&str>) -> Response {
    // 【渲染缓存 2026-10-16】命中直返（皮肤/设置/上位未变时零渲染）。
    // None（当前上位）→ 读 config 定位皮肤目录 + config 内容进指纹；
    // 指定 id → 皮肤目录 stat 即指纹（payload 的 overrides 就存那）。
    let cache_key = query_id.unwrap_or("__current__").to_string();
    let skin_dir_for_fp: Option<std::path::PathBuf> = if query_id.is_some() {
        DATA_DIR.get().map(|d| crate::ssf::ssf_cache_root(d).join(query_id.unwrap()))
    } else {
        // 当前上位：config.json 的 skin/skin_kind（非 ssf 上位不缓存）
        DATA_DIR.get().and_then(|d| {
            std::fs::read(d.join("config.json")).ok().and_then(|b| {
                serde_json::from_slice::<serde_json::Value>(&b).ok().and_then(|v| {
                    let kind = v.pointer("/appearance/skin_kind").and_then(|x| x.as_str())?.to_string();
                    if kind != "ssf" {
                        return None;
                    }
                    let id = v.pointer("/appearance/skin").and_then(|x| x.as_str())?.to_string();
                    Some(crate::ssf::ssf_cache_root(d).join(id))
                })
            })
        })
    };
    let source_fingerprint = skin_dir_for_fp.as_ref().map(|dir| render_fingerprint(dir, query_id.is_none()));
    if let Some(fp) = source_fingerprint {
        if let Some((c_fp, bmp)) = RENDER_CACHE.lock().unwrap().get(&cache_key) {
            if *c_fp == fp {
                return Response { status: 200, content_type: "image/bmp".into(), body: bmp.clone() };
            }
        }
    }
    // Resolve the selected package manifest or registered SystemIME generation.
    let Some(render_paths::RenderPaths { helper, dll }) = render_paths::resolve() else {
        log_render_helper_missing();
        return Response::err(501, "实时预览不可用：未找到有效且匹配的渲染组件（请重新运行安装程序）");
    };
    // Concurrent HTTP requests must never read or remove each other's output.
    let out = render_output_path();
    // 【2026-11-05 去 PowerShell】实时预览只走原生 hufu-render-helper.exe。
    // 旧实现 helper 缺失/失败会回退「写 .ps1 + powershell.exe」驱动：开机
    // 预热全部 ssf 皮肤时每个皮肤一个 PowerShell 进程（用户实锤），且与
    // 「产品运行时绝不拉起 PowerShell」的既定要求冲突。现在缺 helper 直接
    // 501、预热直接跳过，绝不再拉起 PowerShell。
    let rendered = {
        let mut cmd = std::process::Command::new(helper); // zi-ok: helper=同目录 hufu-render-helper.exe（非解释器）
        cmd.arg(&out).arg(&dll);
        if let Some(id) = query_id {
            cmd.env("HUFU_SKIN_DUMP_ID", id);
        }
        cmd.env("HUFU_SKIN_DUMP_V2", "1")
            .env("HUFU_TSF_SMOKE", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        cmd.spawn().and_then(|mut child| wait_render_helper(&mut child, std::time::Duration::from_secs(10)))
    };
    if rendered.as_ref().is_err_and(|error| error.kind() == std::io::ErrorKind::TimedOut) {
        let _ = std::fs::remove_file(&out);
        return Response::err(504, "皮肤渲染超时，请重试或更换皮肤");
    }
    let ok = rendered.map(|status| status.success()).unwrap_or(false);
    if !ok || !out.is_file() {
        let _ = std::fs::remove_file(&out);
        return Response::err(500, "渲染失败（hufu-render-helper 未产出图像）");
    }
    match std::fs::read(&out) {
        Ok(b) => {
            let _ = std::fs::remove_file(&out);
            store_render_cache(&skin_dir_for_fp, query_id.is_none(), source_fingerprint, &cache_key, &b);
            Response { status: 200, content_type: "image/bmp".into(), body: b }
        }
        Err(_) => Response::err(500, "渲染输出读取失败"),
    }
}

/// Cache only a stable source snapshot. A finished old render must not be
/// labelled with the newer fingerprint after an edit during rendering.
fn store_render_cache(
    skin_dir: &Option<std::path::PathBuf>,
    with_config: bool,
    source_fingerprint: Option<u64>,
    key: &str,
    bmp: &[u8],
) {
    if let (Some(dir), Some(source_fingerprint)) = (skin_dir, source_fingerprint) {
        let fp = render_fingerprint(dir, with_config);
        if fp != source_fingerprint {
            return;
        }
        RENDER_CACHE
            .lock()
            .unwrap()
            .insert(key.to_string(), (fp, bmp.to_vec()));
    }
}

#[cfg(test)]
mod render_cache_tests {
    use super::*;

    #[test]
    fn concurrent_render_outputs_have_distinct_paths() {
        let workers: Vec<_> = (0..8).map(|_| std::thread::spawn(|| {
            (0..128).map(|_| render_output_path()).collect::<Vec<_>>()
        })).collect();
        let paths: std::collections::HashSet<_> = workers.into_iter()
            .flat_map(|worker| worker.join().unwrap()).collect();
        assert_eq!(paths.len(), 1024);
    }

    #[test]
    fn changed_source_is_not_cached_under_new_fingerprint() {
        let root = render_output_path().with_extension("cache-test");
        std::fs::create_dir_all(&root).unwrap();
        let key = root.to_string_lossy().into_owned();
        let dir = Some(root.clone());
        std::fs::write(root.join("skin.json"), b"old").unwrap();
        let before = render_fingerprint(&root, false);
        std::fs::write(root.join("skin.json"), b"newer skin").unwrap();
        store_render_cache(&dir, false, Some(before), &key, b"old bitmap");
        assert!(!RENDER_CACHE.lock().unwrap().contains_key(&key));
        let current = render_fingerprint(&root, false);
        store_render_cache(&dir, false, Some(current), &key, b"current bitmap");
        let cached = RENDER_CACHE.lock().unwrap().remove(&key).unwrap();
        assert_eq!(cached, (current, b"current bitmap".to_vec()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Only the explicitly selected child test sleeps; no product executable or
    // interpreter is started and no production service is contacted.
    #[test]
    fn native_helper_fixture() {
        if std::env::var_os("HUFU_RENDER_WAIT_TEST_SLEEP").is_some() {
            std::thread::sleep(std::time::Duration::from_secs(3));
        }
    }

    #[test]
    fn native_helper_deadline_reaps_child_and_preserves_success() {
        let spawn = |sleep: bool| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap()); // zi-ok: 测试自重入 current_exe（非解释器）
            command.args(["--exact", "render_cache_tests::native_helper_fixture"])
                .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            if sleep { command.env("HUFU_RENDER_WAIT_TEST_SLEEP", "1"); }
            command.spawn().unwrap()
        };
        let mut normal = spawn(false);
        assert!(wait_render_helper(&mut normal, std::time::Duration::from_secs(3)).unwrap().success());
        let mut hanging = spawn(true);
        let started = std::time::Instant::now();
        let error = wait_render_helper(&mut hanging, std::time::Duration::from_millis(100)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(hanging.try_wait().unwrap().is_some(), "timed out helper was left alive");
    }
}

/// 【导出红线 2026-10-29】剥除导出件中的主权/敏感节：①config.sentence
/// 整节（整句模型参数——与 settings_import 的主权闸构成双向闸，导入导出
/// 对模型参数零改动）；②config 根下 sync/webdav/password/passphrase 类键
///（云同步凭据结构性兜底——凭据本只存 数据\同步.json，Config 无此节，
/// 剥除防未来结构演进/手改件漏进导出）。
fn strip_export_sensitive(bundle: &mut serde_json::Value) {
    if let Some(cfg) = bundle.get_mut("config").and_then(|x| x.as_object_mut()) {
        cfg.remove("sentence");
        for k in ["sync", "webdav", "password", "passphrase"] {
            cfg.remove(k);
        }
    }
}

/// 【C-1 2026-11-01】UI 构建指纹：内嵌 /next index.html 的 sha256 前
/// 16 hex，随 /api/about 返回（ui_build 字段）。对 exe 内嵌内容计算而
/// 非磁盘 dist——指纹恒等于本进程实际服务的那份 /next；「dist ↔ exe」
/// 是否漂移由比对现场 dist 的同口径 sha256 检出（验收报告 C-1：此前
/// 只能人工逐字节比对）。进程内只算一次（OnceLock）。dist 未内嵌
///（NEXT_INDEX 空）时返回空串。
fn ui_build_fp() -> &'static str {
    static FP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    FP.get_or_init(|| {
        if NEXT_INDEX.is_empty() {
            return String::new();
        }
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(NEXT_INDEX.as_bytes());
        h.finalize()
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect()
    })
}

fn next_static(path: &str) -> Option<Response> {
    if path == "/next" || path == "/next/" {
        if NEXT_INDEX.is_empty() {
            return None;
        }
        return Some(Response {
            status: 200,
            content_type: "text/html; charset=utf-8",
            body: NEXT_INDEX.as_bytes().to_vec(),
        });
    }
    NEXT_ASSETS
        .iter()
        .find(|(p, _, _)| *p == path)
        .map(|(_, body, content_type)| Response {
            status: 200,
            content_type: *content_type,
            body: body.to_vec(),
        })
}

/// 【P1-8 2026-11-04】检查更新（锁前分发）：只读 exe 同目录 version.txt +
/// 外网请求，不读 Host 状态，因此可在每连接线程里直接跑。旧实现放在
/// Host 大锁内的 route 分支里：manifest 8s / GitHub 5s 的超时窗口内，
/// 按键、候选轮询、设置页全部排队（用户观感=打字卡死）。
/// 失败返回 ok:false + error（前端如实展示），不装样子。
///
/// 【2026-11-07 六小时核查】结果缓存：成功 60s / 失败 10s——设置页
/// 概览+关于页打开时各查一次（每次外网 0.5-8s），无缓存时同一次浏览
/// 反复付外网等待；外网断网时每次打开都吃满 8s 超时。?fresh=1 绕过
/// 缓存（前端「检查更新」按钮强制真查）。
static UPDATE_CHECK_CACHE: std::sync::OnceLock<
    std::sync::Mutex<Option<(std::time::Instant, bool, crate::http::Response)>>,
> = std::sync::OnceLock::new();

fn update_check(fresh: bool) -> Response {
    let cell = UPDATE_CHECK_CACHE
        .get_or_init(|| std::sync::Mutex::new(None));
    if !fresh {
        let guard = cell.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, ok, cached)) = guard.as_ref() {
            let ttl = if *ok { 60 } else { 10 };
            if at.elapsed().as_secs() < ttl {
                return cached.clone();
            }
        }
    }
    let r = update_check_inner();
    // 网络/解析失败也以 HTTP 200 + {ok:false} 返回，不能误用成功的 60s TTL。
    let ok = r.status == 200
        && serde_json::from_slice::<serde_json::Value>(&r.body)
            .ok()
            .and_then(|v| v.get("ok").and_then(|x| x.as_bool()))
            == Some(true);
    let mut guard = cell.lock().unwrap_or_else(|p| p.into_inner());
    *guard = Some((std::time::Instant::now(), ok, r.clone()));
    r
}

fn update_check_inner() -> Response {
    // 【关于页检查更新 2026-11-01 用户需求】真实检查：请求 GitHub
    // releases/latest 拿最新 tag，与本机版本（version.txt 同源）比对。
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_default();
    let current = std::fs::read_to_string(exe_dir.join("version.txt"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}（开发版）", env!("CARGO_PKG_VERSION")));
    // 【云同步同款 TLS 挂法】ureq2 native-tls 需显式 tls_connector
    // （sync.rs build_agent 同款；裸 AgentBuilder 报 no TLS backend）
    let mut agent_b = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(8))
        .timeout_connect(std::time::Duration::from_secs(5));
    #[cfg(windows)]
    {
        if let Ok(c) = ureq::native_tls::TlsConnector::new() {
            agent_b = agent_b.tls_connector(std::sync::Arc::new(c));
        }
    }
    let agent = agent_b.build();

    // 【更新源 2026-11-03】国内直连 GitHub 只有几十 KB/s，
    // 先读自建清单（Gitee raw 免登录、实测 2 MB/s、不占 GitHub 的
    // 60 次/小时限流）；清单不可达再退回 GitHub API（原逻辑）。
    // 清单格式：latest/min/page_url/sha256/size/sources[]。
    let manifest_url = std::env::var("HUFU_UPDATE_MANIFEST").unwrap_or_else(|_| {
        "https://gitee.com/leafHW/hufu-updates/raw/master/update.json".to_string()
    });
    let manifest = agent
        .get(&manifest_url)
        .set("User-Agent", "hufu-ime-update-check")
        .call()
        .ok()
        .and_then(|r| r.into_string().ok())
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
    if let Some(m) = manifest.as_ref() {
        let latest = m
            .get("latest")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .trim_start_matches('v');
        if !latest.is_empty() {
            let page = m
                .get("page_url")
                .and_then(|v| v.as_str())
                .unwrap_or("https://www.hufuime.top/releases/");
            let sources = m
                .get("sources")
                .cloned()
                .unwrap_or_else(|| serde_json::json!([]));
            // 首选源 = sources[0]（当前是 Gitee 直链；下载器内部多源回退）
            let download_url = sources
                .as_array()
                .and_then(|a| a.first())
                .and_then(|s| s.get("url"))
                .and_then(|u| u.as_str())
                .map(|s| s.to_string());
            let cur_ver = current.split_whitespace().next().unwrap_or("");
            return Response::json(&serde_json::json!({
                "ok": true,
                "current": current,
                "latest": latest,
                "has_update": newer_than(latest, cur_ver),
                "page_url": page,
                "download_url": download_url,
                "sha256": m.get("sha256").cloned().unwrap_or(serde_json::Value::Null),
                "size": m.get("size").cloned().unwrap_or(serde_json::Value::Null),
                "sources": sources,
                "source": "manifest",
            }));
        }
    }

    let resp = agent
        .get("https://api.github.com/repos/LeafHW/hufu-ime-rust/releases/latest")
        .set("User-Agent", "hufu-ime-update-check")
        .set("Accept", "application/vnd.github+json")
        .call();
    match resp {
        Ok(r) => match r
            .into_string()
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        {
            Some(v) => {
                let tag = v.get("tag_name").and_then(|t| t.as_str()).unwrap_or("");
                let page = v
                    .get("html_url")
                    .and_then(|u| u.as_str())
                    .unwrap_or("https://github.com/LeafHW/hufu-ime-rust/releases/latest");
                let latest = tag.trim_start_matches('v');
                // 【直接下载 2026-11-01】从 assets 里挑 .exe 安装包直链，
                // 前端「直接下载安装包」用；无 exe 资产时回退 page_url（进网页）。
                let download_url = v
                    .get("assets")
                    .and_then(|a| a.as_array())
                    .and_then(|arr| {
                        arr.iter()
                            .filter_map(|x| x.get("browser_download_url"))
                            .filter_map(|u| u.as_str())
                            .find(|u| u.to_ascii_lowercase().ends_with(".exe"))
                    })
                    .map(|s| s.to_string());
                // 当前版本串可能带「（开发版）」后缀，取首段空白前的纯版本
                let cur_ver = current.split_whitespace().next().unwrap_or("");
                let has = newer_than(latest, cur_ver);
                Response::json(&serde_json::json!({
                    "ok": true,
                    "current": current,
                    "latest": latest,
                    "has_update": has,
                    "page_url": page,
                    "download_url": download_url,
                }))
            }
            None => Response::json(&serde_json::json!({
                "ok": false, "current": current, "error": "响应解析失败：GitHub 返回内容无法解析",
            })),
        },
        Err(e) => Response::json(&serde_json::json!({
            "ok": false, "current": current, "error": format!("网络请求失败：{e}"),
        })),
    }
}

// ── 【更新下载 2026-11-06】进度可见 / 可取消 / 完成后打开 ────────────────
// 用户反馈（v1.9.9.3 实测）：点「下载安装包」后界面只有一句静态「下载中…」，
// 没有百分比、不知道存到哪、下完也只回一行文字，既不打开安装包也不开目录。
// 根因：旧实现是一个最长 10 分钟的阻塞 GET（/api/update/download），前端在
// 响应回来之前拿不到任何中间状态。现改为「后台任务 + 轮询快照」：
//   POST /api/update/download/start   启动（单飞；已有任务 409 并带当前快照）
//   GET  /api/update/download/status  快照（阶段/已下/总量/落点/耗时/错误）
//   POST /api/update/download/cancel  取消（流式读每 64KB 检查一次）
//   POST /api/update/open             运行安装包 / 在资源管理器定位
// 校验闸不变：sha256 必须存在且比对通过才落盘；边下边写 .part + 增量哈希，
// 通过后 rename 成正式文件名（写盘失败/中断/校验不符都删 .part）。
// 状态放进程级静态：设置页关掉重开、切到别的页再回来都能接着看进度。

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum DlPhase {
    #[default]
    Idle,
    Preparing,
    Downloading,
    Verifying,
    Done,
    Error,
    Cancelled,
}

impl DlPhase {
    fn as_str(self) -> &'static str {
        match self {
            DlPhase::Idle => "idle",
            DlPhase::Preparing => "preparing",
            DlPhase::Downloading => "downloading",
            DlPhase::Verifying => "verifying",
            DlPhase::Done => "done",
            DlPhase::Error => "error",
            DlPhase::Cancelled => "cancelled",
        }
    }
    fn active(self) -> bool {
        matches!(
            self,
            DlPhase::Preparing | DlPhase::Downloading | DlPhase::Verifying
        )
    }
}

#[derive(Default)]
struct UpdateDl {
    phase: DlPhase,
    latest: String,
    file: String,
    dest: String,
    dir: String,
    total: u64,
    downloaded: u64,
    started: Option<std::time::Instant>,
    ended: Option<std::time::Instant>,
    error: String,
    sha_expect: String,
    sha_got: String,
    /// 多源回退：当前正在尝试第几个下载源（1 起；0=单源/尚未开始）。
    attempt: usize,
}

static UPDATE_DL: std::sync::OnceLock<std::sync::Mutex<UpdateDl>> = std::sync::OnceLock::new();
static UPDATE_DL_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static UPDATE_DL_CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn update_dl_lock() -> std::sync::MutexGuard<'static, UpdateDl> {
    UPDATE_DL
        .get_or_init(|| std::sync::Mutex::new(UpdateDl::default()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// 落盘产物是否还在（用户在资源管理器里删掉/移走/替换过）。
/// 只认「文件存在且大小 == 下载时字节数」；stat 一次，成本可忽略。
fn update_dl_artifact_ok(st: &UpdateDl) -> bool {
    if st.dest.is_empty() || st.downloaded == 0 {
        return false;
    }
    match std::fs::metadata(&st.dest) {
        Ok(m) => m.is_file() && m.len() == st.downloaded,
        Err(_) => false,
    }
}

/// 快照 → JSON（调用方持锁期间构造，避免二次加锁死锁）。
fn update_dl_json(st: &UpdateDl) -> serde_json::Value {
    // 【2026-11-06 用户实测】下完没装、手动删掉安装包后，就当没下过：
    // 快照时校验落盘产物（存在 + 大小一致），不在了直接报 idle——前端
    // 不渲染任何下载卡片，恢复成「发现新版本 + 下载安装包」。不能一直
    // 挂一张「已就绪 / 已不在」的卡（用户原话：删掉了就没有这个东西）。
    let artifact_ok = st.phase != DlPhase::Done || update_dl_artifact_ok(st);
    let phase = if st.phase == DlPhase::Done && !artifact_ok {
        DlPhase::Idle
    } else {
        st.phase
    };
    let elapsed_ms = match (st.started, st.ended) {
        (Some(s), Some(e)) => e.saturating_duration_since(s).as_millis() as u64,
        (Some(s), None) => s.elapsed().as_millis() as u64,
        _ => 0,
    };
    serde_json::json!({
        "ok": true,
        "phase": phase.as_str(),
        "artifact_ok": artifact_ok,
        "latest": st.latest,
        "file": st.file,
        "dest": st.dest,
        "dir": st.dir,
        "total": st.total,
        "downloaded": st.downloaded,
        "elapsed_ms": elapsed_ms,
        "error": st.error,
        "sha256_expect": st.sha_expect,
        "sha256_got": st.sha_got,
        "attempt": st.attempt,
        "active": phase.active(),
    })
}

fn update_dl_current() -> serde_json::Value {
    update_dl_json(&update_dl_lock())
}

/// 进度快照的 HTTP 响应（/status、/cancel、/start 成功均回同一结构）。
fn update_dl_response() -> Response {
    Response::json(&update_dl_current())
}

/// 真实「下载」文件夹（FOLDERID_Downloads）；取不到回退 %USERPROFILE%\Downloads。
fn update_download_dir() -> std::path::PathBuf {
    #[cfg(windows)]
    {
        if let Some(d) = unsafe { sys_win::known_downloads_dir() } {
            return d;
        }
    }
    std::env::var_os("USERPROFILE")
        .map(std::path::PathBuf::from)
        .map(|p| p.join("Downloads"))
        .or_else(|| {
            std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join("Downloads"))
        })
        .unwrap_or_else(std::env::temp_dir)
}

/// URL 尾段 → 安全文件名：只保留 ASCII 字母数字与 `._-`，必须 .exe 结尾。
/// 不合法一律退回 HuFuSetup.exe（绝不把 URL 里的路径分隔符带进落盘名）。
fn update_file_name(url: &str) -> String {
    let name = url
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    let safe: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .collect();
    if safe.to_ascii_lowercase().ends_with(".exe") && safe.len() < 100 {
        safe
    } else {
        "HuFuSetup.exe".to_string()
    }
}

fn update_download_start() -> Response {
    use std::sync::atomic::Ordering::SeqCst;
    // 单飞：原子量先占坑。已有任务时返回 409 + 当前快照，前端据此直接接力
    // 轮询（而不是弹一条「已在下载」的死文案）。
    if UPDATE_DL_RUNNING.swap(true, SeqCst) {
        let mut body = update_dl_current();
        body["ok"] = serde_json::json!(false);
        body["error"] = serde_json::json!("已有下载任务进行中");
        return Response::json(&body).with_status(409);
    }
    UPDATE_DL_CANCEL.store(false, SeqCst);
    let dir = update_download_dir();
    let _ = std::fs::create_dir_all(&dir);
    {
        let mut st = update_dl_lock();
        *st = UpdateDl::default();
        st.phase = DlPhase::Preparing;
        st.dir = dir.to_string_lossy().to_string();
    }
    std::thread::spawn(update_download_worker);
    // 立刻回快照（含下载目录）：用户点下去就能看到「保存到哪」。
    update_dl_response()
}

fn update_download_status() -> Response {
    update_dl_response()
}

fn update_download_cancel() -> Response {
    use std::sync::atomic::Ordering::SeqCst;
    if UPDATE_DL_RUNNING.load(SeqCst) {
        UPDATE_DL_CANCEL.store(true, SeqCst);
    }
    update_dl_response()
}

fn update_download_worker() {
    use std::sync::atomic::Ordering::SeqCst;
    let result = update_download_run();
    let mut st = update_dl_lock();
    st.ended = Some(std::time::Instant::now());
    match result {
        Ok(()) => st.phase = DlPhase::Done,
        Err(e) => {
            if UPDATE_DL_CANCEL.load(SeqCst) {
                st.phase = DlPhase::Cancelled;
                st.error = String::new();
            } else {
                st.phase = DlPhase::Error;
                st.error = e;
            }
        }
    }
    UPDATE_DL_RUNNING.store(false, SeqCst);
}

/// 后台下载主体：拉清单 → 多源回退（见 download_from_source）→ 校验 → 改名。
/// 全部错误转中文短句回前端；路径内无 unwrap（worker 崩了会卡在 active，
/// 所以这里宁可多写 match 也不 panic）。
/// 【P3-5 修复 2026-11-07】清单失败时的 GitHub 直链源合成：取
/// api.github latest 的 .exe 资产（browser_download_url + digest
/// sha256 + size）拼成最小清单，交给多源下载机照常跑。digest 缺失
/// （老资产无摘要）返回 Err——与主清单「无 sha256 拒绝」同款供应链
/// 纪律，不静默降级。
fn github_fallback_manifest(agent: &ureq::Agent) -> Result<serde_json::Value, String> {
    let resp = agent
        .get("https://api.github.com/repos/LeafHW/hufu-ime-rust/releases/latest")
        .set("User-Agent", "hufu-ime-update-download")
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("GitHub 不可达：{e}"))?
        .into_string()
        .map_err(|e| format!("GitHub 响应读取失败：{e}"))?;
    let v: serde_json::Value =
        serde_json::from_str(&resp).map_err(|e| format!("GitHub 响应解析失败：{e}"))?;
    let tag = v
        .get("tag_name")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    let asset = v
        .get("assets")
        .and_then(|a| a.as_array())
        .ok_or_else(|| "GitHub 无资产列表".to_string())?
        .iter()
        .find(|x| {
            x.get("browser_download_url")
                .and_then(|u| u.as_str())
                .map(|u| u.to_ascii_lowercase().ends_with(".exe"))
                .unwrap_or(false)
        })
        .ok_or_else(|| "GitHub 资产中无 .exe 安装包".to_string())?;
    let url = asset
        .get("browser_download_url")
        .and_then(|u| u.as_str())
        .unwrap_or("")
        .to_string();
    let digest = asset
        .get("digest")
        .and_then(|d| d.as_str())
        .unwrap_or("");
    let sha = digest
        .strip_prefix("sha256:")
        .map(|s| s.trim().to_ascii_lowercase())
        .ok_or_else(|| {
            "GitHub 资产无 sha256 摘要（供应链纪律：无哈希拒绝下载，请用浏览器直链）".to_string()
        })?;
    let size = asset.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
    Ok(serde_json::json!({
        "latest": tag.trim_start_matches('v'),
        "sha256": sha,
        "size": size,
        "sources": [ { "name": "GitHub", "url": url } ],
    }))
}

fn update_download_run() -> Result<(), String> {
    use std::sync::atomic::Ordering::SeqCst;

    let dir = update_download_dir();

    let mut agent_b = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(8))
        .timeout_read(std::time::Duration::from_secs(30))
        .timeout_write(std::time::Duration::from_secs(30));
    #[cfg(windows)]
    {
        if let Ok(c) = ureq::native_tls::TlsConnector::new() {
            agent_b = agent_b.tls_connector(std::sync::Arc::new(c));
        }
    }
    let agent = agent_b.build();
    let manifest_url = std::env::var("HUFU_UPDATE_MANIFEST").unwrap_or_else(|_| {
        "https://gitee.com/leafHW/hufu-updates/raw/master/update.json".to_string()
    });
    let m: serde_json::Value = (|| -> Result<serde_json::Value, String> {
        let text = agent
            .get(&manifest_url)
            .set("User-Agent", "hufu-ime-update-download")
            .call()
            .map_err(|e| format!("更新清单不可达：{e}"))?
            .into_string()
            .map_err(|e| format!("更新清单读取失败：{e}"))?;
        serde_json::from_str(&text).map_err(|e| format!("更新清单解析失败：{e}"))
    })()
    .or_else(|e| {
        // 【P3-5 修复 2026-11-07】清单不可达/损坏——正是 check 走
        // GitHub 回退分支的场景（前端能看到新版+直链，下载按钮却必败
        // 的契约断层）。下载器同源回退 github_fallback_manifest（.exe
        // 直链 + digest sha256 + size 合成单源清单），多源机照常跑；
        // digest 缺失按主清单同款供应链纪律拒绝（无哈希不下载）。
        match github_fallback_manifest(&agent) {
            Ok(fm) => {
                eprintln!("[update] {e}；已回退 GitHub 直链源");
                Ok(fm)
            }
            Err(fe) => Err(format!("{e}；GitHub 回退亦不可用：{fe}")),
        }
    })?;
    if UPDATE_DL_CANCEL.load(SeqCst) {
        return Err("已取消".to_string());
    }
    // 【多源回退 2026-11-07】清单 sources 按序全试：单源 404/网络中断/
    // 哈希不符即换下一源（Gitee CDN 键粘死事故教训：单源=国内更新全断）；
    // 取消/磁盘类错误不换源（见 download_from_source 的 retryable 标注）。
    let urls: Vec<String> = m
        .get("sources")
        .and_then(|s| s.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|s| s.get("url").and_then(|u| u.as_str()))
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    if urls.is_empty() {
        return Err("更新清单未提供下载地址".to_string());
    }
    // sha256 必须存在：清单可信而镜像/传输损坏由它兜住；无哈希即拒绝（不静默降级）。
    let sha_expect = m
        .get("sha256")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .ok_or_else(|| "清单未提供 sha256，已拒绝下载（防供应链）".to_string())?;
    let size_hint = m.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
    let latest = m
        .get("latest")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .trim_start_matches('v')
        .to_string();
    let fname = update_file_name(&urls[0]);
    let dest = dir.join(&fname);
    {
        let mut st = update_dl_lock();
        st.latest = latest;
        st.file = fname.clone();
        st.dest = dest.to_string_lossy().to_string();
        st.dir = dir.to_string_lossy().to_string();
        st.total = size_hint;
        st.sha_expect = sha_expect.clone();
    }

    let mut last_err = String::new();
    let n_sources = urls.len();
    for (si, url) in urls.iter().enumerate() {
        if UPDATE_DL_CANCEL.load(SeqCst) {
            return Err("已取消".to_string());
        }
        if si > 0 {
            // 换源重试：进度归零、阶段回 preparing、清上一源的失败文案；
            // 快照带 attempt 供前端提示「正在换源」
            let mut st = update_dl_lock();
            st.downloaded = 0;
            st.total = size_hint;
            st.phase = DlPhase::Preparing;
            st.attempt = si + 1;
            st.error = String::new();
        }
        match download_from_source(&agent, url, &dir, &fname, &dest, &sha_expect, size_hint) {
            Ok(()) => {
                // 最终成功：清掉换源过程中留下的失败文案，避免 Done 快照带旧错
                update_dl_lock().error = String::new();
                return Ok(());
            }
            Err((msg, retryable)) => {
                if !retryable || UPDATE_DL_CANCEL.load(SeqCst) {
                    return Err(msg);
                }
                last_err = msg;
                update_dl_lock().error =
                    format!("下载源 {}/{} 失败：{}；改试下一源", si + 1, n_sources, last_err);
            }
        }
    }
    Err(format!("全部 {n_sources} 个下载源均失败；最后错误：{last_err}"))
}

/// 单源下载 → 校验 → 落盘。Err = (中文错误文案, 是否可换源重试)。
/// 可换源：网络/HTTP/内容异常/哈希不符（CDN 键粘死正是靠换源绕过）；
/// 不可换源：取消/磁盘写失败/超上限（换源不会有不同结果）。
fn download_from_source(
    agent: &ureq::Agent,
    url: &str,
    dir: &std::path::Path,
    fname: &str,
    dest: &std::path::Path,
    sha_expect: &str,
    size_hint: u64,
) -> Result<(), (String, bool)> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};
    use std::sync::atomic::Ordering::SeqCst;

    let cleanup = |p: &std::path::Path| {
        let _ = std::fs::remove_file(p);
    };
    let resp = agent
        .get(url)
        .set("User-Agent", "hufu-ime-update-download")
        .call()
        .map_err(|e| (format!("下载失败：{e}"), true))?;
    if resp.status() != 200 {
        return Err((format!("下载失败：HTTP {}", resp.status()), true));
    }
    // 总量优先用响应头（真实字节数），缺失再用清单 size；都没有=不确定进度。
    let clen = resp
        .header("Content-Length")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let total = if clen > 0 { clen } else { size_hint };
    {
        let mut st = update_dl_lock();
        st.total = total;
        st.phase = DlPhase::Downloading;
        st.started = Some(std::time::Instant::now());
    }

    let tmp = dir.join(format!(".{fname}.part"));
    let mut file =
        std::fs::File::create(&tmp).map_err(|e| (format!("无法写入下载目录：{e}"), false))?;
    let mut reader = resp.into_reader();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut got: u64 = 0;
    loop {
        if UPDATE_DL_CANCEL.load(SeqCst) {
            drop(file);
            cleanup(&tmp);
            return Err(("已取消".to_string(), false));
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Err(e) = file.write_all(&buf[..n]) {
                    drop(file);
                    cleanup(&tmp);
                    return Err((format!("写入下载文件失败：{e}"), false));
                }
                hasher.update(&buf[..n]);
                got += n as u64;
                if got > 64 * 1024 * 1024 {
                    drop(file);
                    cleanup(&tmp);
                    return Err(("安装包超上限（64MiB），已中止".to_string(), false));
                }
                update_dl_lock().downloaded = got;
            }
            Err(e) => {
                drop(file);
                cleanup(&tmp);
                return Err((format!("下载中断：{e}"), true));
            }
        }
    }
    if got < 1024 {
        drop(file);
        cleanup(&tmp);
        return Err((
            "下载内容异常（过小，疑似错误页），已丢弃".to_string(),
            true,
        ));
    }
    if total > 0 && got != total {
        drop(file);
        cleanup(&tmp);
        return Err((format!("下载不完整（{got}/{total} 字节），已丢弃"), true));
    }
    update_dl_lock().phase = DlPhase::Verifying;
    let sha_got = format!("{:x}", hasher.finalize());
    update_dl_lock().sha_got = sha_got.clone();
    if sha_got != sha_expect {
        drop(file);
        cleanup(&tmp);
        return Err((
            format!("sha256 校验不符，已拒绝保存（期望 {sha_expect}，实际 {sha_got}）"),
            true,
        ));
    }
    let _ = file.sync_all();
    drop(file);
    std::fs::rename(&tmp, dest).map_err(|e| {
        cleanup(&tmp);
        (format!("保存失败（目标可能被占用）：{e}"), false)
    })?;
    Ok(())
}

/// 打开刚下载的安装包 / 在资源管理器定位它。
/// 路径只取 server 自己的下载状态（不接受前端传任意路径），防越权执行。
fn update_download_open(req: &Request) -> Response {
    let target = req
        .json()
        .get("target")
        .and_then(|x| x.as_str())
        .unwrap_or("folder")
        .to_string();
    let (dest, dir) = {
        let st = update_dl_lock();
        (st.dest.clone(), st.dir.clone())
    };
    if dest.is_empty() {
        return Response::err(409, "还没有下载完成的安装包");
    }
    let p = std::path::PathBuf::from(&dest);
    match target.as_str() {
        "installer" => {
            if !p.is_file() {
                return Response::err(404, "安装包已不在原位置（可能被移动或删除）");
            }
            // 安装程序带 UAC：ShellExecute 可能阻塞到用户点「是」，放独立
            // 线程执行，HTTP 立即返回，设置页不会卡在 15s 超时误报失败。
            let p2 = p.clone();
            std::thread::spawn(move || {
                if !update_open_installer(&p2) {
                    eprintln!("打开安装包失败：{}", p2.display());
                }
            });
            Response::json(&serde_json::json!({"ok": true, "path": dest}))
        }
        "folder" => {
            if p.is_file() {
                if update_reveal(&p) {
                    Response::json(&serde_json::json!({"ok": true, "path": dest}))
                } else {
                    Response::err(500, "打开资源管理器失败")
                }
            } else {
                // 文件被移走但下载目录还在：退化为打开目录，别让按钮变死键。
                let d = std::path::PathBuf::from(&dir);
                if d.is_dir() {
                    let _ = update_reveal(&d);
                    Response::json(&serde_json::json!({"ok": true, "path": dir}))
                } else {
                    Response::err(404, "安装包已不在原位置（可能被移动或删除）")
                }
            }
        }
        _ => Response::err(400, "target 只能是 installer / folder"),
    }
}

#[cfg(windows)]
fn update_reveal(p: &std::path::Path) -> bool {
    unsafe {
        // Shell/COM 调用前初始化 APARTMENTTHREADED（重复初始化返回
        // RPC_E_CHANGED_MODE，无害，忽略返回值）。
        sys_win::co_init_apartment();
    }
    sys_win::reveal_in_explorer(p)
}

#[cfg(not(windows))]
fn update_reveal(p: &std::path::Path) -> bool {
    crate::platform::open_path(p);
    true
}

#[cfg(windows)]
fn update_open_installer(p: &std::path::Path) -> bool {
    unsafe {
        sys_win::co_init_apartment();
    }
    sys_win::open_path_default(p)
}

#[cfg(not(windows))]
fn update_open_installer(p: &std::path::Path) -> bool {
    crate::platform::open_path(p);
    true
}

/// 【检查更新 2026-11-01】语义化版本比较：a 是否严格大于 b（"1.9.10" > "1.9.9"）。
/// 任一段解析失败按 0 处理；长度不齐缺段按 0。
fn newer_than(a: &str, b: &str) -> bool {
    let seg = |s: &str| -> Vec<u32> {
        s.split('.')
            .map(|p| p.trim().parse::<u32>().unwrap_or(0))
            .collect()
    };
    let (sa, sb) = (seg(a), seg(b));
    let n = sa.len().max(sb.len());
    for i in 0..n {
        let x = sa.get(i).copied().unwrap_or(0);
        let y = sb.get(i).copied().unwrap_or(0);
        if x != y {
            return x > y;
        }
    }
    false
}

/// 【审计 P2-C 2026-11-05】Host 头精确本机判定：剥端口后与 loopback
/// 精确等值。此前 `starts_with("127.0.0.1")` 前缀匹配可被
/// `127.0.0.1.evil.com` / `localhost.evil.com`（A 记录指回本机）绕过
/// ——该形态下浏览器视为同源，全部 GET 读端点可达。
fn host_is_local(h: &str) -> bool {
    let h = h.trim().to_lowercase();
    // 剥端口：IPv6 字面量带方括号（[::1]:4390），IPv4/主机名用最后一个
    // 冒号且其后必须全数字（防误剥）。
    let host = if h.starts_with('[') {
        match h.find(']') {
            Some(i) => {
                // 【F6 复审修复】`[::1]evil` 这类 ]-后缀必须拒——
                // 余部只能为空（无端口）或 :数字（端口）。
                let rest = &h[i + 1..];
                if rest.is_empty()
                    || (rest.starts_with(':')
                        && !rest[1..].is_empty()
                        && rest[1..].bytes().all(|b| b.is_ascii_digit()))
                {
                    &h[..=i]
                } else {
                    return false;
                }
            }
            None => return false,
        }
    } else {
        match h.rfind(':') {
            Some(i) if !h[i + 1..].is_empty() && h[i + 1..].bytes().all(|b| b.is_ascii_digit()) => &h[..i],
            _ => h.as_str(),
        }
    };
    host == "127.0.0.1" || host == "localhost" || host == "[::1]"
}

/// 【P0-1 2026-11-03】本机请求判定：跨源 Origin 必须是 loopback，Host 必须
/// 是本机名（防 DNS rebinding）。POST/DELETE 与会执行子进程的
/// `GET /api/skin/ssf-render` 共用。
fn request_is_local(req: &Request) -> bool {
    if let Some(origin) = req.headers.get("origin").filter(|o| !o.is_empty()) {
        let local = origin.starts_with("http://127.0.0.1:")
            || origin.starts_with("http://localhost:")
            || origin.starts_with("http://[::1]:");
        if !local {
            return false;
        }
    }
    // 【F3 复审修复 2026-11-05】no-cors GET（<img>/no-cors fetch/链接导航）
    // 不带 Origin，Origin+Host 双查拦不住跨站页面。现代浏览器对这类请求也带
    // Sec-Fetch-Site：same-origin（设置页自身）/same-site/none（地址栏/书签）
    // 放行，cross-site 一律拒——有副作用端点（如 /api/update/download/start）不再
    // 可被任意本地网页触发。无此头的老浏览器维持原双查口径（读取端点仍受
    // CORS 保护）。
    if let Some(sfs) = req.headers.get("sec-fetch-site").filter(|s| !s.is_empty()) {
        if sfs != "same-origin" && sfs != "same-site" && sfs != "none" {
            return false;
        }
    }
    if let Some(h) = req.headers.get("host").filter(|h| !h.is_empty()) {
        if !host_is_local(h) {
            return false;
        }
    }
    true
}

/// 皮肤 id 白名单：只用于拼缓存目录名（中文皮肤 id 必须可用），拒绝
/// 路径分隔符/控制字符/上跳，长度封顶。`鲸鱼娘` 通过，
/// `../config`、`a'b`、`x\n...` 拒绝。
fn valid_skin_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.contains("..")
        && !id
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\' || c == '\0')
}

/// 【T2-4 2026-11-07】从 Host::list_skins_with_palette 抽出的锁外版：
/// 只依赖 data_dir，GET /api/skins 快照路径后在 Host 锁外调用（皮肤
/// 枚举是 MB 级盘活，不能占打字关键区）。
fn list_skins_with_palette_at(
    data_dir: &std::path::Path,
) -> Vec<(String, String, String, String)> {
    fn hex(c: [u8; 4]) -> String {
        format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
    }
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(data_dir.join("皮肤")) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map(|x| x == "json").unwrap_or(false) {
                let id = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                match hufu_skin::Skin::load(&p) {
                    Ok(s) => out.push((
                        id,
                        s.name.clone(),
                        hex(s.colors.back_color.0),
                        hex(s.colors.hilited_candidate_back_color.0),
                    )),
                    Err(_) => out.push((
                        id.clone(),
                        id,
                        "#2E323A".into(),
                        "#E7B75C".into(),
                    )),
                }
            }
        }
    }
    if out.is_empty() {
        out.push((
            "hufu-default".into(),
            "迷雾（内置）".into(),
            "#202022".into(),
            "#E7B75C".into(),
        ));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn route(host: &Mutex<Host>, req: &Request) -> Response {
    // 【浏览器源加固 2026-09-11】所有副作用端点（POST，及 2026-12 新增
    // DELETE /api/skin）拒绝跨源网页：
    // 浏览器跨源 POST 必带 Origin 头且值非本站（页面 JS 无法伪造）；
    // 本机原生调用方（设置页同源 fetch、托盘、管道 DLL）要么同源
    // 要么无 Origin。恶意网页 fetch no-cors POST 直达 127.0.0.1:4390
    // 杀 server（/api/shutdown 无鉴权审计项）由此封死；Host 白名单
    // 同时防 DNS rebinding（外域域名解析到 127.0.0.1 的请求 Host
    // 不是本机名）。
    if req.method == "POST" || req.method == "DELETE" || req.path.starts_with("/api/") {
        // 【审计 P2-C 2026-11-05】闸门扩大到全部 /api/*（含 GET）：此前
        // GET /api/config、/api/export（全部用户词）等读端点无源校验，
        // 配合 Host 前缀绕过（127.0.0.1.evil.com）可被同源网页读取。
        // 页面与静态资产（/、/next、/assets）不在此列，浏览器直开不受影响。
        if !request_is_local(req) {
            return Response::err(403, "跨源请求被拒绝");
        }
    }
    // File edits serialize independently of Host. In particular overlay-purge
    // drops Host while scanning files; a concurrent save/font wheel waits here
    // before it can hold the engine lock, preserving edit order without key lag.
    let _skin_edit = if (req.method == "POST" || req.method == "DELETE")
        && (req.path.starts_with("/api/skin") || req.path == "/api/settings_import")
    {
        Some(skin_files::edit_lock())
    } else {
        None
    };
    if req.path.starts_with("/api/trainer/") {
        return trainer::route(host, req);
    }
    // 【新设置页 2026-10-31】静态资源先于 Host 锁分发；GET only。
    if req.method == "GET" {
        if let Some(resp) = next_static(req.path.as_str()) {
            return resp;
        }
    }
    // 【云同步 2026-10-28】/api/sync/* 锁外分发：test 含网络 IO（连接
    // 8s/读 30s 超时），绝不能持 Host 锁阻塞打字；status/save 只碰同步
    // 模块自身状态。POST 仍受上方 Origin/Host 校验保护。
    if req.path.starts_with("/api/sync/") {
        return match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/api/sync/status") => Response::json(&sync::status_value()),
            ("POST", "/api/sync/save") => {
                let v = req.json();
                let g = |k: &str| {
                    v.get(k)
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string()
                };
                match sync::save_settings(&g("url"), &g("user"), &g("pass"), &g("device")) {
                    Ok(()) => Response::json(&serde_json::json!({"ok": true})),
                    Err(e) => Response::err(500, &e),
                }
            }
            ("POST", "/api/sync/test") => Response::json(&sync::test_connection()),
            ("GET", "/api/sync/tutorial") => match sync::tutorial_image() {
                Some(b) => Response {
                    status: 200,
                    content_type: "image/png".into(),
                    body: b,
                },
                None => Response::err(404, "未找到 同步教程.png（放 安装目录\\数据\\ 或桌面）"),
            },
            ("POST", "/api/sync/now") => {
                sync::notify("手动");
                Response::json(&serde_json::json!({"ok": true}))
            }
            //【云同步 v3 2026-10-30】方案勾选/管理面板/回收站
            ("GET", "/api/sync/schemes") => Response::json(&sync::schemes_overview()),
            ("POST", "/api/sync/select") => {
                let v = req.json();
                let sel: Vec<String> = v
                    .get("selected")
                    .and_then(|x| x.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                match sync::save_selection(&sel) {
                    Ok(()) => Response::json(&serde_json::json!({"ok": true})),
                    Err(e) => Response::err(500, &e),
                }
            }
            ("POST", "/api/sync/enable") => {
                let v = req.json();
                let on = v.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true);
                match sync::set_enabled(on) {
                    Ok(()) => Response::json(&serde_json::json!({"ok": true, "enabled": on})),
                    Err(e) => Response::err(500, &e),
                }
            }
            ("GET", "/api/sync/cloud") => Response::json(&sync::cloud_summary()),
            ("GET", "/api/sync/backup") => Response::json(&sync::backup_summary()),
            ("POST", "/api/sync/cloud/delete") => {
                // 【SY-02 2026-11-01】删除改为同步等待（30s 超时）：旧版
                // 丢后台线程立即返回 200，前端 toast「已删除」后刷新拿到的
                // 仍是删除前清单（谎报成功）。/api/sync/* 本就锁外分发
                //（每连接一线程），阻塞等待不影响打字路径。
                let v = req.json();
                let scheme = v.get("scheme").and_then(|x| x.as_str()).map(String::from);
                let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();
                std::thread::spawn(move || {
                    let r = sync::delete_cloud(scheme.as_deref());
                    let _ = tx.send(r);
                });
                match rx.recv_timeout(std::time::Duration::from_secs(30)) {
                    Ok(Ok(msg)) => {
                        eprintln!("同步管理：{msg}");
                        Response::json(&serde_json::json!({"ok": true, "msg": msg}))
                    }
                    Ok(Err(e)) => {
                        eprintln!("同步管理删除失败：{e}");
                        Response::err(500, &e)
                    }
                    Err(_) => {
                        // 超时：后台线程继续跑（结果丢弃，完成与否以下次
                        // 面板刷新为准）；202 + pending 让前端如实提示。
                        eprintln!("同步管理：云端删除超 30s 未完成，仍在后台执行");
                        Response::json(&serde_json::json!({
                            "ok": true, "pending": true,
                            "msg": "删除仍在进行（超 30s），稍候刷新查看"
                        }))
                        .with_status(202)
                    }
                }
            }
            ("POST", "/api/sync/logout") => match sync::logout() {
                Ok(msg) => Response::json(&serde_json::json!({"ok": true, "msg": msg})),
                Err(e) => Response::err(500, &e),
            },
            ("GET", "/api/sync/trash") => Response::json(&sync::trash_list()),
            ("POST", "/api/sync/trash/restore") => {
                let v = req.json();
                let g = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                match sync::trash_restore(&g("scheme"), &g("trash")) {
                    Ok(msg) => Response::json(&serde_json::json!({"ok": true, "msg": msg})),
                    Err(e) => Response::err(500, &e),
                }
            }
            ("POST", "/api/sync/trash/clear") => match sync::trash_clear() {
                Ok(msg) => Response::json(&serde_json::json!({"ok": true, "msg": msg})),
                Err(e) => Response::err(500, &e),
            },
            _ => Response::err(404, "not found"),
        };
    }
    // 【锁序修复 2026-10-16】ssf-render 必须在 Host 锁之前处理：渲染
    // 子进程里 DLL 经 pipe 拉皮肤需要同一把锁——锁内等子进程=自我死
    // 锁（PS 退出 0 但 DLL 拉皮肤死等，BMP 永不落盘的根因）。
    // ?id= 渲染指定 ssf 皮肤（设置页编辑中的那个）。
    if req.method == "GET" && req.path == "/api/skin/ssf-render" {
        // 【P0-1 2026-11-03】该 GET 会拉起 PowerShell/渲染子进程，同样
        // 做本机来源校验；id 先过白名单（只用于缓存目录名）。
        if !request_is_local(req) {
            return Response::err(403, "跨源请求被拒绝");
        }
        let rid = req.query.get("id").cloned();
        if let Some(id) = rid.as_deref() {
            if !valid_skin_id(id) {
                return Response::err(400, "非法皮肤 id");
            }
        }
        return ssf_render_inner(rid.as_deref());
    }
    // 【P1-8 2026-11-04】检查更新要走外网（manifest 8s / GitHub 5s 超时），
    // 绝不能在 Host 大锁内做；【更新下载 2026-11-06】改为后台任务 + 轮询快照，
    // 启动/查进度/取消/打开全部锁前分发（长下载绝不持 Host 锁）。
    if req.path.starts_with("/api/update/") {
        if !request_is_local(req) {
            return Response::err(403, "跨源请求被拒绝");
        }
        return match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/api/update/check") => update_check(
                req.query.get("fresh").map(|v| v == "1").unwrap_or(false),
            ),
            ("POST", "/api/update/download/start") => update_download_start(),
            ("GET", "/api/update/download/status") => update_download_status(),
            ("POST", "/api/update/download/cancel") => update_download_cancel(),
            ("POST", "/api/update/open") => update_download_open(req),
            _ => Response::err(404, "not found"),
        };
    }
    // 【T2-4 2026-11-07】保留锁引用：下方 guard 会遮蔽参数名，两段式
    // 路由（drop 锁外干重活后）需要它重新取锁。
    let host_cell: &Mutex<Host> = host;
    let mut host = host.lock().unwrap_or_else(|p| p.into_inner());
    let method = req.method.as_str();
    let path = req.path.as_str();

    match (method, path) {
        ("GET", "/") => Response {
            status: 200,
            content_type: "text/html; charset=utf-8",
            body: INDEX_HTML.as_bytes().to_vec(),
        },
        // 【打赏码 2026-10-26】关于页打赏码（exe 内嵌，见 DONATE_PNG）。
        ("GET", "/donate.png") => Response {
            status: 200,
            content_type: "image/png",
            body: DONATE_PNG.to_vec(),
        },
        ("GET", "/api/state") => {
            let state = host.engine.state(&host.session);
            // 【三十六修】与装载计划（host.rs load_plan）/模型监视线同
            // 口径：配置路径不存在时回退「模型\ 目录探测任意 .bin」——
            // 旧版只查 config 路径，新装机拖模型进目录后整句实际可用、
            // 设置页却显示「未安装」弹补装指引（两条判定口径不一致）。
            // 无模型小包 2026-09-07 语义（设置页「整句模型」页判断用）
            // 不变，仅补探测回退。json! 值须是表达式——先算后引。
            let cfg_path = hufu_engine::Engine::resolve_data_sub(
                &host.data_dir,
                &host.engine.config.sentence.ngram_path,
            );
            let model_present = if cfg_path.exists() {
                true
            } else {
                let model_dir =
                    hufu_engine::Engine::resolve_data_sub(&host.data_dir, "模型");
                std::fs::read_dir(&model_dir)
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e.ok())
                    .any(|e| {
                        e.path()
                            .extension()
                            .map(|x| x.eq_ignore_ascii_case("bin"))
                            .unwrap_or(false)
                    })
            };
            Response::json(&serde_json::json!({
                "state": state,
                "schemas": host.engine.schemas,
                "current_schema": host.engine.config.schema.current,
                "sentence_active": host.engine.sentence_active(),
                "model_present": model_present,
            }))
        }
        ("POST", "/api/key") => {
            let key = match parse_key(&req.json()) {
                Some(k) => k,
                None => return Response::err(400, "按键描述无效"),
            };
            host.session.line_end_hint = req
                .json()
                .get("line_end")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Response::json(&host.process_key(key))
        }
        ("POST", "/api/reset") => {
            host.session = hufu_engine::Session::new(true);
            let state = host.engine.state(&host.session);
            Response::json(&serde_json::json!({ "state": state }))
        }
        ("GET", "/api/config") => {
            // 【P1-15 2026-11-04】配置快照带 rev（CAS 令牌）。rev 是顶层
            // 附加字段：老前端把整个对象原样拿来合并/回存也无感（Config
            // 反序列化忽略未知字段），新前端据此判断「读后有没有被别人写」。
            let mut v = serde_json::to_value(&host.engine.config)
                .unwrap_or(serde_json::Value::Null);
            if let Some(o) = v.as_object_mut() {
                o.insert("rev".to_string(), serde_json::json!(config_rev()));
            }
            Response::json(&v)
        }
        ("GET", "/api/platform") => Response::json(&serde_json::json!({
            // 平台标识（设置页据此隐藏平台无关项：Linux 不用引擎自带中英切换）
            "os": std::env::consts::OS,
        })),
        ("GET", "/api/about") => {
            // 【关于页 2026-10-16 用户需求】版本号读 exe 同目录
            // version.txt（安装包唯一版本源，pack 时写入）；开发目录
            // 无此文件 → 回退 crate 版本并标「开发版」。目录信息一并
            // 给（设置页只读展示，方便报障时定位安装/数据位置）。
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                .unwrap_or_default();
            let version = std::fs::read_to_string(exe_dir.join("version.txt"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{}（开发版）", env!("CARGO_PKG_VERSION")));
            Response::json(&serde_json::json!({
                "version": version,
                "github": "https://github.com/LeafHW/hufu-ime-rust",
                "build": BUILD_TAG,
                "exe_dir": exe_dir.to_string_lossy(),
                "data_dir": host.data_dir.to_string_lossy(),
                // 【C-1】内嵌新版设置页 index.html 指纹（sha256 前 16 hex）
                "ui_build": ui_build_fp(),
            }))
        }
        ("GET", "/api/sentence/models") => {
            // 【模型真名 2026-11-01】设置页「整句模型」页显示实际装载的
            // 模型文件名。装载口径：config 路径存在→首选；否则「模型\」
            // 下全部 .bin 按 mtime 新→旧逐个试读（sentence_load_plan 同款）。
            // 重排 resolve_rerank_model 已含 GGUF 魔数校验，直接给 picked。
            // 旧版前端只显示 config 字面量（固定默认名），用户拖任意名
            // 模型进来页面显示错名字。
            let cfg_path = hufu_engine::Engine::resolve_data_sub(
                &host.data_dir,
                &host.engine.config.sentence.ngram_path,
            );
            let model_dir = hufu_engine::Engine::resolve_data_sub(&host.data_dir, "模型");
            let mut ngram_candidates: Vec<String> = Vec::new();
            if cfg_path.exists() {
                ngram_candidates.push(cfg_path.to_string_lossy().into_owned());
            }
            let mut bins: Vec<(std::time::SystemTime, std::path::PathBuf)> =
                std::fs::read_dir(&model_dir)
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| {
                        p.extension()
                            .map(|x| x.eq_ignore_ascii_case("bin"))
                            .unwrap_or(false)
                    })
                    .filter_map(|p| {
                        let mt = std::fs::metadata(&p).and_then(|m| m.modified()).ok()?;
                        Some((mt, p))
                    })
                    .collect();
            bins.sort_by(|a, b| b.0.cmp(&a.0)); // 新→旧，与装载计划同序
            for (_, p) in bins {
                let s = p.to_string_lossy().into_owned();
                if !ngram_candidates.contains(&s) {
                    ngram_candidates.push(s);
                }
            }
            Response::json(&serde_json::json!({
                "model_dir": model_dir.to_string_lossy(),
                "ngram_candidates": ngram_candidates,
                // 首个候选 = 装载端将试读的第一个（实际生效优先级）
                "ngram_active": ngram_candidates.first().cloned(),
                "rerank_model": host
                    .resolve_rerank_model()
                    .map(|p| p.to_string_lossy().into_owned()),
            }))
        }
        ("GET", "/api/schemas") => {
            // 方案列表 = 码表目录的子目录名（实时列目录）。
            // 【2026-09-06】码表目录一级布局：优先安装根\码表，回退 数据\码表
            // （resolve_data_sub 与引擎同源判定）。
            let dir = hufu_engine::Engine::resolve_data_sub(
                &host.data_dir,
                &host.engine.config.schema.dir,
            );
            let mut names: Vec<String> = std::fs::read_dir(&dir)
                .map(|rd| {
                    rd.flatten()
                        // 注意：码表子目录多为 junction，DirEntry::file_type() 对
                        // 链接点返回 reparse（非目录）——用 path().is_dir() 跟随判定
                        .filter(|e| e.path().is_dir())
                        .filter_map(|e| e.file_name().into_string().ok())
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            Response::json(&serde_json::json!({ "schemas": names }))
        }
        // 【2026-09-06 大统一】全局资源清单：拼音反查方案（数据\拼音反查\*.txt）
        // 与拆分方案（数据\拆分\*.拆分）——设置页下拉实时数据源。
        ("GET", "/api/assets") => {
            let list = |dir: &str, ext: &str| -> Vec<String> {
                let mut v: Vec<String> = std::fs::read_dir(host.data_dir.join(dir))
                    .map(|rd| {
                        rd.flatten()
                            .filter(|e| e.path().is_file())
                            .filter(|e| {
                                e.path()
                                    .extension()
                                    .and_then(|x| x.to_str())
                                    .map(|x| x == ext)
                                    .unwrap_or(false)
                            })
                            .filter_map(|e| {
                                e.path()
                                    .file_stem()
                                    .and_then(|s| s.to_str())
                                    .map(|s| s.to_string())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                v.sort();
                v
            };
            let reverse = list("拼音反查", "txt");
            // 【反查瘦身 2026-10-18】自然码/小鹤双拼表不随包发行（装载期
            // 规则派生）：全拼基表在场即把两个双拼方案补进下拉，设置页
            // 数据源无感切换；用户自带同名 txt 在场时以实文件为准。
            let mut reverse = reverse;
            if host.data_dir.join("拼音反查").join("全拼.txt").exists() {
                for n in ["自然码", "小鹤双拼"] {
                    if !reverse.iter().any(|x| x == n) {
                        reverse.push(n.to_string());
                    }
                }
                reverse.sort();
            }
            let split = list("拆分", "拆分");
            Response::json(&serde_json::json!({ "reverse": reverse, "split": split }))
        }
        ("POST", "/api/config") => {
            let v = req.json();
            // 【P1-15 2026-11-04】乐观并发（CAS）：
            // - 带 rev 且与服务端不一致 → 409 + 最新配置（前端提示
            //   「其他页面已改，重载/覆盖」）；不再静默覆盖别人的写入。
            // - 不带 rev → 老设置页/第三方脚本，保持旧行为接受，但记日志
            //   （否则旧客户端全挂；兼容优先）。
            // rev 作为顶层字段不参与 Config 反序列化（Config 未开
            // deny_unknown_fields，未知字段被忽略）。
            if let Some(client_rev) = v.get("rev").and_then(|x| x.as_u64()) {
                let cur = config_rev();
                if client_rev != cur {
                    eprintln!(
                        "配置 CAS 冲突：客户端 rev={client_rev}，当前 rev={cur}；返回 409"
                    );
                    let mut latest = serde_json::to_value(&host.engine.config)
                        .unwrap_or(serde_json::Value::Null);
                    if let Some(o) = latest.as_object_mut() {
                        o.insert("rev".to_string(), serde_json::json!(cur));
                    }
                    return Response::json(&serde_json::json!({
                        "error": "配置已被其他页面修改（请重载后再改，或确认覆盖）",
                        "conflict": true,
                        "rev": cur,
                        "config": latest,
                    }))
                    .with_status(409);
                }
            } else {
                eprintln!("配置写入未带 rev（旧客户端/脚本），按覆盖处理并放行");
            }
            let client_rev = v.get("rev").and_then(|x| x.as_u64());
            let cfg: hufu_config::Config = match serde_json::from_value(v) {
                Ok(c) => c,
                Err(e) => return Response::err(400, &format!("配置无效: {e}")),
            };
            let appearance_changed = cfg.appearance != host.engine.config.appearance;
            // 【流畅度二批 2026-11-07】schema 变更段锁外预装载：原
            // apply_config 锁内装载 0.05-2s 顶全机键（设置页保存/云同步
            // 归并都走这里）。CAS 前查与解析仍在锁内；仅当整包带方案
            // 切换时放锁装载，回锁后二次验 rev（装载窗口内他页又保存
            // → 仍给 409，不覆盖）。
            let need_load = cfg.schema.current != host.engine.config.schema.current
                || cfg.schema.dir != host.engine.config.schema.dir;
            let pre = if host.config_needs_preparation(&cfg) {
                let data_dir = host.data_dir.clone();
                let orig_current = host.engine.config.schema.current.clone();
                drop(host);
                let loaded = Host::prepare_config(&data_dir, orig_current, &cfg, need_load);
                host = host_cell.lock().unwrap_or_else(|p| p.into_inner());
                // 二次 CAS：装载窗口内他页已保存 → 409（与开头同款响应）
                if let Some(cr) = client_rev {
                    let cur = config_rev();
                    if cr != cur {
                        eprintln!(
                            "配置 CAS 冲突（预装载后）：客户端 rev={cr}，当前 rev={cur}；返回 409"
                        );
                        let mut latest = serde_json::to_value(&host.engine.config)
                            .unwrap_or(serde_json::Value::Null);
                        if let Some(o) = latest.as_object_mut() {
                            o.insert("rev".to_string(), serde_json::json!(cur));
                        }
                        return Response::json(&serde_json::json!({
                            "error": "配置已被其他页面修改（请重载后再改，或确认覆盖）",
                            "conflict": true,
                            "rev": cur,
                            "config": latest,
                        }))
                        .with_status(409);
                    }
                }
                Some(loaded)
            } else {
                None
            };
            // CAS 验证与提交共用当前 guard。只在装载方案时释放一次，
            // 回锁后二次验证便直接提交；普通保存全程不重入锁，也不给
            // 其他写入插到「CAS 通过」和 apply_config 之间的窗口。
            match host.apply_config(cfg, pre) {
                Ok((need_sentence, teardown)) => {
                    // 【逐候选字号 2026-10】外观节变化（开关/比例）推进皮肤
                    // 版本：DLL poll 见版本变化立即重拉载荷，免等 2.5s 轮询。
                    if appearance_changed {
                        host.skin_ver += 1;
                    }
                    if need_sentence {
                        // 【卡死修复】后台重建整句（旧 setup_sentence 持锁
                        // 载 546MB 模型秒级卡全机打字）
                        reload_sentence_bg(teardown, true);
                    }
                    // 【云同步 2026-10-28】配置变化触发同步（防抖后上传）
                    sync::notify("配置变化");
                    // 【P1-15】写入成功推进版本：后续带旧 rev 的写请求
                    // 会得到 409，而不是覆盖本条刚生效的配置。
                    let rev = config_rev();
                    Response::json(&serde_json::json!({"ok": true, "rev": rev}))
                }
                Err(e) => Response::err(500, &format!("应用失败: {e}")),
            }
        }
        ("GET", "/api/skins") => {
            // 【SSF 双类型皮肤 2026-12】JSON 皮肤 + .ssf 皮肤合并列表：
            // 每项带 kind 徽标；ssf 项带 author / 解析错误 / 预览可用性 /
            // warnings。旧字段（skins[].id/name、current）形状不变——老
            // UI 无感（回归红线）。ssf 项解析失败也列出（error 带原因），
            // name 回退文件名。
            let cur = host.engine.config.appearance.skin.clone();
            let cur_kind = host.engine.config.appearance.skin_kind.clone();
            // 【T2-4 2026-11-07】皮肤枚举/解析（JSON 皮逐张 parse、ssf
            // unbundle）是 MB 级盘活且只依赖 data_dir——快照后放锁，
            // 打字帧不再被设置页拉列表牵连。
            let data_dir = host.data_dir.clone();
            drop(host);
            /* 【2026-11-03 图标一致性】JSON 皮肤列表带两个代表色：设置页概览
               「当前皮肤」和皮肤列表缩略图共用同一套配色，避免两处图标不一样。 */
            let mut list: Vec<serde_json::Value> = list_skins_with_palette_at(&data_dir)
                .into_iter()
                .map(|(id, name, swatch, accent)| {
                    serde_json::json!({
                        "id": id, "kind": "json", "name": name,
                        "swatch": swatch, "accent": accent,
                    })
                })
                .collect();
            for e in crate::ssf::list_ssf(&data_dir) {
                let mut it = serde_json::json!({
                    "id": e.id,
                    "kind": "ssf",
                    "name": e.name,
                    "author": e.author,
                });
                if let Some(err) = &e.error {
                    it["error"] = serde_json::json!(err);
                }
                if e.error.is_none() && e.preview {
                    it["preview"] = serde_json::json!(true);
                }
                if !e.warnings.is_empty() {
                    it["warnings"] = serde_json::json!(e.warnings);
                }
                list.push(it);
            }
            // 【列表标注】当前 ssf 皮肤源文件已删（会话中缓存降级渲染）：
            // 文件枚举已见不到它，补一条带 error 的标注项让设置页可见现状。
            if cur_kind == "ssf"
                && !list
                    .iter()
                    .any(|x| x["kind"] == "ssf" && x["id"].as_str() == Some(cur.as_str()))
            {
                let name = crate::ssf::bundle_for(&data_dir, &cur)
                    .map(|b| {
                        if b.def.name.is_empty() {
                            cur.clone()
                        } else {
                            b.def.name.clone()
                        }
                    })
                    .unwrap_or_else(|_| cur.clone());
                list.push(serde_json::json!({
                    "id": cur,
                    "kind": "ssf",
                    "name": name,
                    "error": "源 .ssf 文件已删除（当前会话使用缓存渲染）",
                }));
            }
            // 【渲染预热 2026-10-16】用户实锤「切皮肤/导入时实时框显示
            // 慢」——冷渲 ~570ms（spawn+DLL init+渲染），缓存命中 ~40ms。
            // 列表端点返回后后台串行预热全部 ssf 皮肤渲染缓存（30s 节
            // 流）：设置页切到哪个都是热缓存秒出。失败静默（预热尽力）。
            std::thread::spawn(warm_render_cache_throttled);
            Response::json(&serde_json::json!({
                "skins": list,
                "current": cur,
                "current_kind": cur_kind,
            }))
        }
        ("GET", "/api/skin") => {
            let id = req
                .query
                .get("id")
                .cloned()
                .unwrap_or_else(|| host.engine.config.appearance.skin.clone());
            // 【审计 P2-B 2026-11-05】id 拼 skins_dir 前必须过闸（此前仅
            // ssf-render 一处校验，此处 ?id=..\.. 可穿越读任意 .json）。
            if !valid_skin_id(&id) {
                return Response::err(400, "非法皮肤 id");
            }
            let p = host.skins_dir().join(format!("{id}.json"));
            drop(host);
            match hufu_skin::Skin::load(&p) {
                Ok(mut s) => {
                    // 【id 不变量】返回体 id 强制=请求 id（文件名）。皮肤
                    // json 内 id 曾批量写错（gen5 模板 id 未换）——设置页
                    // 按 GET 的 id 回存 POST，若放行错 id 会把 A 皮肤写进
                    // B 文件（墨岩被暮山紫顶掉的事故链）。
                    s.id = id.clone();
                    Response::json(&serde_json::to_value(&s).unwrap())
                }
                Err(e) => {
                    // 【A-2 2026-11-01】带 id 请求失败（文件缺失/损坏）一律
                    // 404：旧版回 Skin::default()（id=hufu-default=官方「迷
                    // 雾」皮），前端不校验 id 就回存 POST 会覆盖官方皮肤
                    //（验收实测 ?id=__nope__ → 返回迷雾）。不带 id（=当前
                    // 皮肤）保持旧回退默认，旧调用方兼容。
                    let had_id = req.query.contains_key("id");
                    eprintln!("皮肤 {id} 加载失败: {e}");
                    if had_id {
                        return Response::err(404, &format!("皮肤 {id} 不存在或已损坏: {e}"));
                    }
                    eprintln!("（未带 id，回退默认皮肤）");
                    let s = hufu_skin::Skin::default();
                    Response::json(&serde_json::to_value(&s).unwrap())
                }
            }
        }
        ("POST", "/api/skin/select") => {
            // 仅切换当前皮肤：不写皮肤文件（POST /api/skin 是「保存」语义，
            // 误发 {id:...} 会把目标皮肤覆盖成全默认——曾经的静默毁档事故）
            // 【SSF 扩展 2026-12】body {id, kind:"json"|"ssf"}；kind 缺省
            // =json（老 UI 无感）。kind=ssf 先校验能解包成功才切换（坏皮
            // 绝不上位）；写 appearance.skin + skin_kind。
            let v = req.json();
            let id = v
                .get("id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if id.is_empty() {
                return Response::err(400, "缺少 id");
            }
            // 【复审 P3-1 2026-11-07】id 拼 skins/ssf 目录并写回 config 前
            // 过闸（与 GET /api/skin 等路由同款；select 的两分支此前漏闸，
            // 穿越串可写进 appearance.skin）。
            if !valid_skin_id(&id) {
                return Response::err(400, "非法皮肤 id");
            }
            let kind = v
                .get("kind")
                .and_then(|x| x.as_str())
                .unwrap_or("json")
                .to_string();
            let prev_kind = host.engine.config.appearance.skin_kind.clone();
            if kind == "ssf" {
                let p = host.ssf_skins_dir().join(format!("{id}.ssf"));
                if !p.exists() {
                    return Response::err(404, &format!("皮肤 {id} 不存在"));
                }
                // 坏 .ssf（损坏/超预算/不支持的容器）→ 400 带原因，不切换
                if let Err(e) = host.ssf_bundle(&id) {
                    return Response::err(400, &format!("皮肤不可用: {e}"));
                }
                host.engine.config.appearance.skin = id.clone();
                host.engine.config.appearance.skin_kind = "ssf".into();
                let _ = host.persist_config();
                // 皮肤版本 +1：DLL poll 立即强制重拉（不靠 2.5s 过期）
                host.skin_ver += 1;
                Response::json(&serde_json::json!({"ok": true, "id": id, "kind": "ssf"}))
            } else {
                let p = host.skins_dir().join(format!("{id}.json"));
                if !p.exists() {
                    return Response::err(404, &format!("皮肤 {id} 不存在"));
                }
                host.engine.config.appearance.skin = id.clone();
                host.engine.config.appearance.skin_kind = "json".into();
                let _ = host.persist_config();
                // json→json 与旧行为一致（不 bump，靠 DLL 2.5s 过期+指纹
                // 变化重拉）；仅形态切换（ssf→json）时强制重拉。
                if prev_kind != "json" {
                    host.skin_ver += 1;
                }
                Response::json(&serde_json::json!({"ok": true, "id": id}))
            }
        }
        // 【独立皮肤设置 2026-10-16】.ssf 皮肤的 per-skin 用户覆盖读写
        //（设置页·独立皮肤分页）。GET ?id= 返回 overrides + 皮肤原值
        //（UI 显示占位/还原基准）；POST {id, overrides} 写盘 + skin_ver
        // 推进（DLL 立即重拉生效）。
        ("GET", "/api/skin/ssf-settings") => {
            let id = req.query.get("id").cloned().unwrap_or_default();
            if !crate::ssf::valid_id(&id) {
                return Response::err(400, "非法皮肤 id");
            }
            let cache_dir = crate::ssf::ssf_cache_root(&host.data_dir).join(&id);
            if !cache_dir.exists() {
                return Response::err(404, &format!("皮肤 {id} 缓存不存在"));
            }
            let ov = crate::ssf::SsfOverrides::load(&cache_dir);
            // 皮肤原值（还原基准）：bundle 里 display
            let base = match host.ssf_bundle(&id) {
                Ok(b) => serde_json::json!({
                    "font_pt": 16.0,
                    "font_face": b.def.display.font_ch,
                    "code_color": crate::ssf::argb_to_rgba_hex(b.def.display.code_color),
                    "first_color": crate::ssf::argb_to_rgba_hex(b.def.display.first_color),
                    "text_color": crate::ssf::argb_to_rgba_hex(b.def.display.text_color),
                    "annotation_color": crate::ssf::argb_to_rgba_hex(b.def.display.annotation_color),
                }),
                Err(_) => serde_json::json!({}),
            };
            Response::json(&serde_json::json!({"id": id, "overrides": ov, "base": base}))
        }
        ("POST", "/api/skin/ssf-settings") => {
            let v = req.json();
            let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
            // 【审计 P2-B 2026-11-05】join(&id) 前过闸（此前可向任意已
            // 存在目录写 overrides.json）。
            if !crate::ssf::valid_id(&id) {
                return Response::err(400, "非法皮肤 id");
            }
            let Some(ovv) = v.get("overrides") else {
                return Response::err(400, "缺少 overrides");
            };
            let ov: crate::ssf::SsfOverrides =
                match serde_json::from_value(ovv.clone()) {
                    Ok(o) => o,
                    Err(e) => return Response::err(400, &format!("overrides 非法: {e}")),
                };
            let cache_dir = crate::ssf::ssf_cache_root(&host.data_dir).join(&id);
            if !cache_dir.exists() {
                return Response::err(404, &format!("皮肤 {id} 缓存不存在"));
            }
            match ov.save(&cache_dir) {
                Ok(()) => {
                    host.skin_ver += 1;
                    Response::json(&serde_json::json!({"ok": true}))
                }
                Err(e) => Response::err(500, &e),
            }
        }
        ("POST", "/api/preview") => {
            // 【实机预览锚点 2026-09-08】设置页报来自己窗口的屏幕坐标
            //（浏览器 window.screenX/outerWidth 可得），2.5s 有效期内
            // pipe state 携带 → DLL 预览候选窗弹在设置窗中心而非陈旧
            // 光标处（用户实测「弹在屏幕中间位置不对」的修复）。
            let v = req.json();
            let x = v.get("x").and_then(|x| x.as_i64()).unwrap_or(0);
            let y = v.get("y").and_then(|x| x.as_i64()).unwrap_or(0);
            host.preview_anchor = Some((
                (x, y),
                std::time::Instant::now() + std::time::Duration::from_millis(2500),
            ));
            Response::json(&serde_json::json!({"ok": true}))
        }
        ("POST", "/api/skin/reset") => {
            // 【每皮肤恢复默认 2026-09-08】官方皮肤按 id 恢复各自出厂
            // （内嵌 official-skins 整文件写回）；非官方 id（用户自建）
            // 返回 404，UI 回退统一出厂常量。返回恢复后的皮肤全量 JSON。
            let id = req
                .json()
                .get("id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if id.is_empty() {
                return Response::err(400, "缺少 id");
            }
            match host.reset_official_skin(&id) {
                Some(s) => {
                    let _ = host.persist_config();
                    //【皮肤参数云同步 2026-10-31】恢复出厂重写文件 → 触发同步
                    crate::sync::notify("皮肤");
                    Response::json(&serde_json::to_value(&s).unwrap())
                }
                None => Response::err(404, &format!("皮肤 {id} 非官方皮肤（无出厂配置）")),
            }
        }
        ("POST", "/api/skin") => {
            let v = req.json();
            // 【P0-1 后端半 2026-11-01】请求体可选字段 select（缺省=true
            // 旧兼容）：select=false 只保存皮肤文件，不再「设为当前」
            // （旧版无条件 appearance.skin=skin.id + skin_kind=json，
            // 保存任意皮=顺带切皮/改形态，验收 A-4/P0-1）。皮肤文件的
            // 写盘、skin_ver 推进、云同步通知照旧——保存当前皮调参仍
            // 即时生效。serde 不拒绝未知字段，Skin 结构无感。
            let select = v
                .get("select")
                .and_then(|x| x.as_bool())
                .unwrap_or(true);
            let skin: hufu_skin::Skin = match serde_json::from_value(v) {
                Ok(s) => s,
                Err(e) => return Response::err(400, &format!("皮肤无效: {e}")),
            };
            // 【审计 P2-B 2026-11-05】skin.id 落盘前过闸（此前 id 含 ..\
            // 可任意路径写 .json——全端点里唯一的穿越写面）。
            if !valid_skin_id(&skin.id) {
                return Response::err(400, "非法皮肤 id");
            }
            let p = host.skins_dir().join(format!("{}.json", skin.id));
            match skin.save(&p) {
                Ok(()) => {
                    if select {
                        host.engine.config.appearance.skin = skin.id.clone();
                        // 【SSF 扩展 2026-12】保存的必是 JSON 皮肤——形态字段
                        // 同步归位（此前若停在 ssf 形态，保存 JSON 会留下悬空
                        // kind=ssf 指向不存在的 .ssf）。
                        host.engine.config.appearance.skin_kind = "json".into();
                        let _ = host.persist_config();
                    }
                    // 皮肤版本 +1：DLL poll 发现变化即强制重拉（绕过
                    // 2.5s 缓存）——设置页调参实机预览即时生效
                    host.skin_ver += 1;
                    //【皮肤参数云同步 2026-10-31】自带皮调参写盘 → 触发
                    // 同步轮（notify 无锁，持 host 锁调用安全）
                    crate::sync::notify("皮肤");
                    Response::json(&serde_json::json!({
                        "ok": true, "id": skin.id, "selected": select
                    }))
                }
                Err(e) => Response::err(500, &format!("保存失败: {e}")),
            }
        }
        // 【挂件图跨皮肤清扫 2026-10-18 用户拍板】删除挂件图时按原图内容
        // 扫全部皮肤（矢量 *.json 深层 + SSF overrides.json）：同一张动图
        // 常在各皮肤各存一份 base64（现场 640KB×3 皮），只删当前皮 →
        // 导出/盘上仍带残图。命中副本就地置 null（与「删除图片」按钮同
        // 语义，含兄弟 proc）。调用方先存当前皮再清扫 → 结果只列其余皮。
        ("POST", "/api/skin/overlay-purge") => {
            let v = req.json();
            let img = v.get("image").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if !img.starts_with("data:") || img.len() < 1024 {
                return Response::err(400, "image 缺失或过小（只清扫 ≥1KB 的贴图 data-URL）");
            }
            let data_dir = host.data_dir.clone();
            drop(host);
            let mut vector = Vec::new();
            for (id, name, _, _) in list_skins_with_palette_at(&data_dir) {
                let p = data_dir.join("皮肤").join(format!("{id}.json"));
                let Ok(txt) = std::fs::read_to_string(&p) else { continue };
                let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&txt) else { continue };
                let n = overlay_purge::purge_widget_image(&mut val, &img);
                if n > 0 {
                    if let Ok(t) = serde_json::to_string_pretty(&val) {
                        if skin_files::write_atomic(&p, t.as_bytes()).is_ok() {
                            vector.push(serde_json::json!({ "skin": id, "name": name, "count": n }));
                        }
                    }
                }
            }
            let mut ssf = Vec::new();
            for e in crate::ssf::list_ssf(&data_dir) {
                let p = crate::ssf::ssf_cache_root(&data_dir)
                    .join(&e.id)
                    .join("overrides.json");
                let Ok(txt) = std::fs::read_to_string(&p) else { continue };
                let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&txt) else { continue };
                let n = overlay_purge::purge_widget_image(&mut val, &img);
                if n > 0 {
                    if let Ok(t) = serde_json::to_string_pretty(&val) {
                        if skin_files::write_atomic(&p, t.as_bytes()).is_ok() {
                            ssf.push(serde_json::json!({ "skin": e.id, "name": e.name, "count": n }));
                        }
                    }
                }
            }
            if !vector.is_empty() || !ssf.is_empty() {
                let mut host = host_cell.lock().unwrap_or_else(|p| p.into_inner());
                host.skin_ver += 1; // DLL poll 发现皮肤版本变化即重拉
            }
            Response::json(&serde_json::json!({ "ok": true, "vector": vector, "ssf": ssf }))
        }
        ("POST", "/api/weasel_import") => {
            // body: { "id": "...", "colors": { weasel 字段 } }
            let v = req.json();
            let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("imported");
            match hufu_skin::Skin::from_weasel_colors(id, v.get("colors").unwrap_or(&v)) {
                Some(skin) => Response::json(&serde_json::to_value(&skin).unwrap()),
                None => Response::err(400, "导入失败"),
            }
        }
        // 【SSF 皮肤 2026-12】导入 .ssf：body=原始 .ssf 字节
        //（Content-Type: application/octet-stream；极简 HTTP 不校验 CT，
        // 按字节流收）。?name=xxx.ssf 可选，缺省用皮肤内 skin_name 消毒。
        // 存 皮肤\{name}.ssf → 解包建缓存 → {ok, id, warnings}；不自动
        // 切换（UI 需要时另调 /api/skin/select）。
        ("POST", "/api/skin/import_ssf") => {
            // 【T2-4 2026-11-07】解包/建缓存/写盘是 MB 级慢活且不依赖
            // Host 状态（只需 data_dir）——移出 Host 锁，打字帧不排队。
            let data_dir = host.data_dir.clone();
            drop(host);
            let qname = req.query.get("name").map(|s| s.as_str());
            match ssf::import_ssf(&data_dir, &req.body, qname) {
                Ok((id, warnings)) => Response::json(&serde_json::json!({
                    "ok": true,
                    "id": id,
                    "warnings": warnings,
                })),
                Err(e) => Response::err(400, &e),
            }
        }
        // 【SSF 皮肤 2026-12】预览图：manifest.preview 指向的缓存文件字节。
        // 仅 kind=ssf（JSON 参数化皮肤无预览图概念）；无预览/缺失 → 404。
        ("GET", "/api/skin/preview") => {
            let kind = req.query.get("kind").map(|s| s.as_str()).unwrap_or("ssf");
            if kind != "ssf" {
                return Response::err(400, "仅 ssf 皮肤支持预览图");
            }
            let id = req.query.get("id").cloned().unwrap_or_default();
            if id.is_empty() {
                return Response::err(400, "缺少 id");
            }
            match ssf::preview_file(&host.data_dir, &id) {
                Some(p) => match std::fs::read(&p) {
                    Ok(b) => Response {
                        status: 200,
                        content_type: image_content_type(&p, &b),
                        body: b,
                    },
                    Err(_) => Response::err(404, "预览图读取失败"),
                },
                None => Response::err(404, "该皮肤无预览图"),
            }
        }
        // 【SSF 真渲染 2026-10-16】实时框终极方案：spawn PowerShell P/Invoke
        // 生产 DLL 的 hufu_test_skin_dump（连本进程 HTTP 拉当前皮肤真渲染）
        // → BMP 回传。UI <img> 直接吃。慢（~2-3s）但所见即打字所得（九宫
        // 格/字体/颜色/横竖排/序号全真）。锁前处理（见 route 顶部注释）。
        ("GET", "/api/skin/ssf-render") => ssf_render_endpoint(),
        // 【JSON 皮肤真机候选帧 2026-10-31】用 server 的 candwin.rs 同一套
        // 渲染公式（皮肤 JSON + GDI 文字 + 预乘 BGRA），输出 PNG 给设置页
        // 做「真机预览」；SSF 皮肤仍走 /api/skin/ssf-render。
        ("GET", "/api/skin/preview_frame") => {
            // 【流畅度二批 2026-11-07】渲染+PNG 编码（10-40ms，scale=2
            // 更糟）移出 Host 锁——皮肤页实时预览轮询期间打字键周期性
            // 被顶的现行贡献源。锁内只取默认皮肤 id 与皮肤目录。
            let (default_id, skins_dir) = {
                let d = host.engine.config.appearance.skin.clone();
                let s = host.skins_dir();
                (d, s)
            };
            drop(host);
            let id = req.query.get("id").cloned().unwrap_or(default_id);
            // 【审计 P2-B 2026-11-05】同 GET /api/skin：拼路径前过闸。
            if !valid_skin_id(&id) {
                return Response::err(400, "非法皮肤 id");
            }
            let path = skins_dir.join(format!("{id}.json"));
            let raw = match std::fs::read(&path) {
                Ok(b) => b,
                Err(_) => return Response::err(404, &format!("皮肤 {id} 不是 JSON 皮肤")),
            };
            let skin: serde_json::Value = match serde_json::from_slice(&raw) {
                Ok(v) => v,
                Err(e) => return Response::err(400, &format!("皮肤无效: {e}")),
            };
            let mut skin = skin;
            if req.query.get("horizontal").map(|v| v == "1").unwrap_or(false) {
                if let Some(layout) = skin.get_mut("layout").and_then(|v| v.as_object_mut()) {
                    layout.insert("horizontal".to_string(), serde_json::Value::Bool(true));
                }
            }
            if req.query.get("opaque").map(|v| v == "1").unwrap_or(false) {
                if let Some(mat) = skin.get_mut("material").and_then(|v| v.as_object_mut()) {
                    mat.insert("master_alpha".to_string(), serde_json::json!(1.0));
                    mat.insert("hilite_alpha".to_string(), serde_json::json!(1.0));
                }
            }
            let scale = req
                .query
                .get("scale")
                .and_then(|s| s.parse::<f32>().ok())
                .unwrap_or(1.0)
                .clamp(0.5, 3.0);
            let raw_text = req
                .query
                .get("raw")
                .cloned()
                .unwrap_or_else(|| "tuja".to_string());
            let items: Vec<(String, String)> = req
                .query
                .get("items")
                .map(|s| {
                    s.split('\n')
                        .filter(|line| !line.is_empty())
                        .take(8)
                        .map(|line| {
                            let mut parts = line.splitn(2, '|');
                            let text = parts.next().unwrap_or("").to_string();
                            let comment = parts.next().unwrap_or("").to_string();
                            (text, comment)
                        })
                        .collect()
                })
                .unwrap_or_else(|| {
                    vec![
                        ("我们".to_string(), "wo men".to_string()),
                        ("我".to_string(), "wo".to_string()),
                        ("我车".to_string(), "wo che".to_string()),
                        ("War".to_string(), String::new()),
                        ("晚".to_string(), "wan".to_string()),
                    ]
                });
            #[cfg(windows)]
            let rendered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::candwin::render_preview(skin, items, &raw_text, 0, scale)
            }));
            #[cfg(not(windows))]
            let rendered: Result<(i32, i32, Vec<u8>, i32), Box<dyn std::any::Any + Send>> = {
                let _ = (&skin, &items, &raw_text, scale);
                Err(Box::new("真机渲染仅 Windows"))
            };
            let (w, h, bgra, _margin) = match rendered {
                Ok(v) => v,
                Err(_) => return Response::err(500, "真机渲染失败"),
            };
            let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for px in bgra.chunks_exact(4) {
                let b = px[0] as u32;
                let g = px[1] as u32;
                let r = px[2] as u32;
                let a = px[3] as u32;
                let (r, g, b) = if a == 0 {
                    (0, 0, 0)
                } else {
                    ((r * 255 / a).min(255), (g * 255 / a).min(255), (b * 255 / a).min(255))
                };
                rgba.extend_from_slice(&[r as u8, g as u8, b as u8, a as u8]);
            }
            let Some(img) = image::RgbaImage::from_raw(w as u32, h as u32, rgba) else {
                return Response::err(500, "真机渲染尺寸无效");
            };
            let mut out = Vec::new();
            let encoder = image::codecs::png::PngEncoder::new(&mut out);
            if image::ImageEncoder::write_image(
                encoder,
                img.as_raw(),
                w as u32,
                h as u32,
                image::ExtendedColorType::Rgba8,
            )
            .is_err()
            {
                return Response::err(500, "PNG 编码失败");
            }
            Response { status: 200, content_type: "image/png".into(), body: out }
        }
        // 【SSF mock 元数据 2026-10-16】设置页「真实候选窗」实时框：
        // 九宫格背景（border-image）+ 预览文字（display 四色/字号/间距
        // + overrides merge）——与 DLL 渲染同参数。?id=&horizontal=0|1。
        ("GET", "/api/skin/ssf-mock") => {
            let id = req.query.get("id").cloned().unwrap_or_default();
            let horizontal = req.query.get("horizontal").map(|s| s == "1").unwrap_or(false);
            if id.is_empty() {
                return Response::err(400, "缺少 id");
            }
            match ssf::mock_meta(&host.data_dir, &id, horizontal) {
                Ok(v) => Response::json(&v),
                Err(e) => Response::err(404, &e),
            }
        }
        // 【SSF 图片字节 2026-10-16】缓存目录图片（九宫格背景用）。
        // 白名单=该皮肤 used_images（防路径穿越读任意文件）。
        ("GET", "/api/skin/ssf-image") => {
            let id = req.query.get("id").cloned().unwrap_or_default();
            let f = req.query.get("f").cloned().unwrap_or_default();
            if id.is_empty() || f.is_empty() {
                return Response::err(400, "缺少 id/f");
            }
            match ssf::image_file(&host.data_dir, &id, &f) {
                Some(p) => match std::fs::read(&p) {
                    Ok(b) => Response {
                        status: 200,
                        content_type: image_content_type(&p, &b),
                        body: b,
                    },
                    Err(_) => Response::err(404, "图片读取失败"),
                },
                None => Response::err(404, "图片不在该皮肤白名单内"),
            }
        }
        // 【SSF 皮肤 2026-12】删除 .ssf 源文件 + 缓存目录（.ssf 用户自
        // 管理、可删除；JSON 皮肤保持现状不动——无此删除通道）。删的是
        // 当前皮肤时回退默认 JSON 皮肤。
        ("DELETE", "/api/skin") => {
            let kind = req.query.get("kind").map(|s| s.as_str()).unwrap_or("json");
            if kind != "ssf" {
                return Response::err(400, "JSON 皮肤不支持删除（仅 .ssf）");
            }
            let id = req.query.get("id").cloned().unwrap_or_default();
            if id.is_empty() {
                return Response::err(400, "缺少 id");
            }
            match ssf::remove_ssf(&host.data_dir, &id) {
                Ok(()) => {
                    if host.engine.config.appearance.skin == id
                        && host.engine.config.appearance.skin_kind == "ssf"
                    {
                        let fallback = hufu_config::AppearanceSection::default().skin;
                        host.engine.config.appearance.skin = fallback;
                        host.engine.config.appearance.skin_kind = "json".into();
                        let _ = host.persist_config();
                        host.skin_ver += 1; // 强制 DLL 立即重拉回默认皮
                    }
                    Response::json(&serde_json::json!({"ok": true}))
                }
                Err(e) => Response::err(500, &e),
            }
        }
        ("POST", "/api/sentence_test") => {
            let raw = req
                .json()
                .get("raw")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let dec = host.engine.sentence_decoder().cloned();
            drop(host);
            match dec {
                Some(d) => {
                    let cands = d.decode(&raw);
                    let texts: Vec<String> = cands.iter().map(|c| c.text.clone()).collect();
                    Response::json(&serde_json::json!({"candidates": texts}))
                }
                None => Response::err(400, "整句引擎未加载"),
            }
        }
        ("GET", "/api/user_words") => {
            let ud = &host.engine.schema.user_dict;
            let words: Vec<serde_json::Value> = ud
                .entries
                .iter()
                .map(|e| serde_json::json!({"code": e.code, "text": e.text}))
                .collect();
            Response::json(&serde_json::json!({"words": words}))
        }
        ("GET", "/api/code_preview") => {
            // /jc 加词窗「编码框」实时预览：该编码当前最终候选序
            //（码表 + 调整回放 + 用户词含选重位——所见即所得），供
            // 用户参考着填选重位。?code=xxx，限前 10。
            let code = req.query.get("code").cloned().unwrap_or_default();
            let texts: Vec<String> = host
                .engine
                .schema
                .candidates(&code)
                .iter()
                .take(10)
                .map(|e| e.text.clone())
                .collect();
            Response::json(&serde_json::json!({"texts": texts}))
        }
        ("GET", "/api/word_code") => {
            // 【加词自动填码 2026-10-08】?text=词 → 编码提示：词典反查
            // 最优码，新词按通用组词规则生成（虎爪/虎娘同款体验：只打
            // 词+选重位，少数情况改编码）。词框变动且编码框空时预填。
            // 【码长截断 2026-10-09】按方案 max_code_length 截断（4 定
            // 方案 4 字词曾生成 dhrtf 5 码没法打——用户实锤）。
            let text = req.query.get("text").cloned().unwrap_or_default();
            let max = host.engine.config.input.max_code_length.max(2) as usize;
            let code = host.engine.schema.word_code_hint_capped(&text, max);
            Response::json(&serde_json::json!({"code": code}))
        }
        ("GET", "/api/fonts") => {
            // 【字体下拉改系统字体 2026-10-09】用户定调：下拉=电脑里装了
            // 什么就列什么（GDI 枚举 charset=936 简中族），不再维护
            // 数据\字体 文件夹（文件夹字体在真实候选窗里从未生效过，
            // 整条链路已删）。另带「默认字体」推荐：族名带「霞鹜」优先
            // （用户各机霞鹜版本名不完全一致，只按关键字匹配），没有
            // 霞鹜回微软雅黑——设置页空选/重置时自动落到它。
            // 【流畅度二批 2026-11-07】GDI 枚举（首次 10-100ms）无 Host
            // 依赖——放锁执行，字体页打开不再顶打字键。
            drop(host);
            let mut families: Vec<String> = fontinfo::gdi_list_families_gb();
            let default = families
                .iter()
                .find(|f| f.contains("霞鹜"))
                .cloned()
                .or_else(|| families.iter().find(|f| *f == "微软雅黑").cloned())
                .unwrap_or_default();
            families.sort_by(|a, b| {
                let ka = a.contains("霞鹜") || a == "微软雅黑";
                let kb = b.contains("霞鹜") || b == "微软雅黑";
                kb.cmp(&ka).then_with(|| a.cmp(b))
            });
            let items: Vec<serde_json::Value> = families
                .into_iter()
                .map(|fam| serde_json::json!({"family": fam, "source": "system"}))
                .collect();
            Response::json(&serde_json::json!({"fonts": items, "default": default}))
        }
        ("GET", "/api/font_preview") => {
            // 【字体样张 2026-10-09】?family=族名 → GDI 渲染样张 BMP。
            // 设置页选中即看真实字形——遍黑体/宋体/雅黑肉眼难辨的字重
            // 微差与衬线差异，一张图说清（渲染前 ensure_private_gdi_fonts
            // 已在启动时装载，文件夹字体族名直出）。
            // 【流畅度二批 2026-11-07】GDI 样张渲染无 Host 依赖——放锁
            // 执行（同 /api/fonts）。
            drop(host);
            let family = req.query.get("family").cloned().unwrap_or_default();
            if family.is_empty() {
                return Response::err(400, "family 缺失");
            }
            match fontinfo::render_font_preview_bmp(&family, "永国专虎符 Aa01") {
                Some(bmp) => Response {
                    status: 200,
                    content_type: "image/bmp",
                    body: bmp,
                },
                None => Response::err(500, "样张渲染失败"),
            }
        }
        // 【Shift+符号预览 2026-10-09】?base=1 → 内置输出/自定义覆盖。
        // 自定义按键页「Shift+符号」页签点键即问即显。
        ("GET", "/api/shift_symbol") => {
            let base = req.query.get("base").cloned().unwrap_or_default();
            let r = base
                .chars()
                .next()
                .and_then(|c| host.engine.shift_symbol_preview(c));
            Response::json(&match r {
                Some((builtin, custom)) => {
                    serde_json::json!({"builtin": builtin, "custom": custom})
                }
                None => serde_json::json!({"builtin": null, "custom": null}),
            })
        }
        ("POST", "/api/user_word/add") => {
            let v = req.json();
            let code = v.get("code").and_then(|x| x.as_str()).unwrap_or("").trim();
            let text = v.get("text").and_then(|x| x.as_str()).unwrap_or("").trim();
            // 选重位（/jc 第三框「第 N 选」）：≥1 时词固定第 N 候选
            //（不足 N 个则排最后）；0/缺省=原置顶行为。
            let pos = v.get("pos").and_then(|x| x.as_i64()).unwrap_or(0);
            if code.is_empty() || text.is_empty() {
                return Response::err(400, "编码与词不能为空");
            }
            if !(0..=99).contains(&pos) {
                return Response::err(400, "选重位须在 1-99");
            }
            // 【个人存储表防泄漏 2026-10-16】隐私词（任意码）拒绝前台
            // 加词：{添加} 落 用户调整.txt 会随导出带走（同词不同码也是
            // 泄漏）。唯一修改通道=直接编辑 个人存储表.txt。
            if host.engine.schema.personal_has_text(text) {
                return Response::err(
                    400,
                    "「个人存储表」里的词不进用户调整（会随导出泄漏）——请直接编辑方案目录的 个人存储表.txt",
                );
            }
            // 【格式统一 2026-09-06】统一 用户调整.txt：{添加}码\t词[\tpN]。
            // 同码同词旧行全清（含 {删除}——加词=明确想要它，修复加词
            // 被旧删除行屏蔽的问题）后追加。
            let file = host.engine.schema.dir.join("用户调整.txt");
            rewrite_keep_lines(&file, code, text);
            // 【占位符位加词=替换 2026-10-09】第 pos 位现有候选恰是占位
            // 词（③④…）→ 先删它再添加——原位替换、其余候选不动
            //（用户规格：d=「中 哪个 ③ ④ ⑤ …」加「都」@p4 →
            // 「中 哪个 ③ 都 ⑤ …」，而不是整体挪位）。{删除}行写在
            // {添加} 前，回放同效。
            let del_line = if pos >= 1 {
                host.engine
                    .placeholder_at_pos(code, pos as usize)
                    .filter(|ph| ph != text)
                    .map(|ph| format!("{{删除}}{code}\t{ph}\n"))
            } else {
                None
            };
            let line = if pos >= 1 {
                format!("{{添加}}{code}\t{text}\tp{pos}\n")
            } else {
                format!("{{添加}}{code}\t{text}\n")
            };
            use std::io::Write;
            let mut f = match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file)
            {
                Ok(f) => f,
                Err(e) => return Response::err(500, &format!("写入失败: {e}")),
            };
            if let Some(dl) = del_line {
                if let Err(e) = f.write_all(dl.as_bytes()) {
                    return Response::err(500, &format!("写入失败: {e}"));
                }
            }
            if let Err(e) = f.write_all(line.as_bytes()) {
                return Response::err(500, &format!("写入失败: {e}"));
            }
            host.engine.reload_user_data();
            Response::json(&serde_json::json!({"ok": true}))
        }
        ("POST", "/api/user_word/weight") => {
            // 【/jq→补充语料 2026-09-06 用户拍板】词+权重 → 写当前方案
            // 的 补充语料.txt：`词 权重`（同词旧行先清）——/jq 的语义
            // 是「提升整句里这个词的概率」，这正是补充语料的职责
            //（ngram 词图注入，奖励 = 9+2·ln(权重/1000)，上限 32）。
            // 补充语料只在模型装载时生效 → 写完后台重载整句引擎
            //（~2s，期间旧模型继续服务）。不再写 用户调整.txt 的
            // {加权} 行（旧行回放兼容保留）。
            let v = req.json();
            let text = v
                .get("text")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let weight = v.get("weight").and_then(|x| x.as_i64()).unwrap_or(1000);
            if text.is_empty() {
                return Response::err(400, "词不能为空");
            }
            if !(1..=1_000_000_000).contains(&weight) {
                return Response::err(400, "权重须为正整数");
            }
            // 【个人存储表防泄漏 2026-10-16】隐私词不进补充语料明文
            //（同加词口径——/jq 也是前台通道，个人存储表不归它管）。
            if host.engine.schema.personal_has_text(&text) {
                return Response::err(
                    400,
                    "「个人存储表」里的词不受前台加权——请直接编辑方案目录的 个人存储表.txt",
                );
            }
            let file = host.engine.schema.dir.join("补充语料.txt");
            rewrite_supplement_lines(&file, &text);
            let line = format!("{text} {weight}\n");
            use std::io::Write;
            let mut f = match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file)
            {
                Ok(f) => f,
                Err(e) => return Response::err(500, &format!("写入失败: {e}")),
            };
            if let Err(e) = f.write_all(line.as_bytes()) {
                return Response::err(500, &format!("写入失败: {e}"));
            }
            // 后台重载整句模型（刷新补充语料快照→重载 ngram→热挂）
            if let Some(h) = HOST_HANDLE.get() {
                spawn_sentence_reload(h.clone(), true);
            }
            Response::json(&serde_json::json!({"ok": true}))
        }
        ("POST", "/api/user_word/remove") => {
            let v = req.json();
            let code = v
                .get("code")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let text = v
                .get("text")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            // 硬删用户词条：清同码同词全部行（词行+调整行）
            let file = host.engine.schema.dir.join("用户调整.txt");
            if file.exists() {
                rewrite_keep_lines(&file, &code, &text);
                host.engine.reload_user_data();
            }
            Response::json(&serde_json::json!({"ok": true}))
        }
        ("POST", "/api/candidate/pin") => {
            let v = req.json();
            let code = v
                .get("code")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let text = v
                .get("text")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if code.is_empty() || text.is_empty() {
                return Response::err(400, "编码与词不能为空");
            }
            host.engine.adjust_pin(&code, &text);
            host.session.clear();
            Response::json(&serde_json::json!({"ok": true}))
        }
        ("POST", "/api/candidate/hide") => {
            let v = req.json();
            let code = v
                .get("code")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let text = v
                .get("text")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if code.is_empty() || text.is_empty() {
                return Response::err(400, "编码与词不能为空");
            }
            host.engine.adjust_hide(&code, &text);
            host.session.clear();
            Response::json(&serde_json::json!({"ok": true}))
        }
        ("GET", "/api/sound") => {
            // 音效预览：?tag=key|select|commit|page[&pack=包名] → audio/wav
            // 【音效包 2026-10-30】pack 参数可覆盖当前配置（设置页选中未
            // 保存即试听该包）；缺省走 config.sound.pack（包优先/回退根目录）
            let tag = req.query.get("tag").cloned().unwrap_or_default();
            let safe = crate::SOUND_TAGS;
            if !safe.contains(&tag.as_str()) {
                return Response::err(400, "未知音效");
            }
            let pack = match req.query.get("pack") {
                Some(p) => p.trim().to_string(),
                None => host.engine.config.sound.pack.trim().to_string(),
            };
            let p = crate::sound_wav_path(&host.data_dir, &pack, &tag);
            match std::fs::read(&p) {
                Ok(bytes) => Response {
                    status: 200,
                    content_type: "audio/wav",
                    body: bytes,
                },
                Err(_) => Response::err(404, "音效文件不存在"),
            }
        }
        ("GET", "/api/sound_packs") => {
            // 音效包清单：{packs: [...], current: "..."}（设置页下拉数据源）
            Response::json(&serde_json::json!({
                "packs": crate::sound_pack_list(&host.data_dir),
                "current": host.engine.config.sound.pack.trim(),
            }))
        }
        ("GET", "/api/export") => {
            // 全量用户数据快照：配置 + 当前方案用户词 + 调整日志
            let schema_dir = host.engine.schema.dir.clone();
            let read = |name: &str| -> String {
                std::fs::read_to_string(schema_dir.join(name)).unwrap_or_default()
            };
            let stamp = {
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                format!("{}-{secs}", hufu_engine::dynamic::date_string_iso())
            };
            Response::json(&serde_json::json!({
                "schema": host.engine.schema.name,
                "exported_at_unix": std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs()).unwrap_or(0),
                "config": host.engine.config,
                "user_words_txt": read("用户词.txt"),
                "adjust_txt": read("用户调整.txt"),
                "stamp": stamp,
            }))
        }
        ("POST", "/api/schema") => {
            let name = req
                .json()
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            // 【治本 2026-11-07】两段式锁：装载（MB 级读盘解析，大方案
            // 0.05-1s）移到 Host 锁外——旧整段持锁时键路 1200ms 超时贴脸，
            // 撞上即闪断。锁外仅取 data_dir + 方案目录名两个不可变路径；
            // 错误文案/成功行为（session.clear + 句模型后台重建 + 落盘）
            // 与旧实现完全一致。
            let data_dir = host.data_dir.clone();
            let config = host.engine.config.clone();
            let target = SchemaWatchTarget::capture(&host);
            drop(host);
            match hufu_engine::Engine::prepare_schema_for(&data_dir, &config, &name) {
                Ok(prepared) => {
                    let mut host = host_cell.lock().unwrap_or_else(|p| p.into_inner());
                    match apply_preloaded_schema(&mut host, &target, &name, prepared) {
                        Ok(true) => {
                            // 【卡死修复】旧 setup_sentence 持锁同步载模型（秒级
                            // 卡全机）——改后台重建（先拆旧防跨方案词典串扰）
                            reload_sentence_bg(true, false);
                            let _ = host.persist_config();
                            Response::json(&serde_json::json!({"ok": true, "current": name}))
                        }
                        Ok(false) => Response::err(409, "方案或配置已变化，请重新选择"),
                        Err(e) => Response::err(500, &format!("切换失败: {e}")),
                    }
                }
                Err(e) => Response::err(500, &format!("切换失败: {e}")),
            }
        }
        // 【全部设置一文件 2026-10-10】导出=config 全量 + 皮肤目录全部
        // 皮肤 JSON（用户自定义/调过的都在内）。用户规格：设置页只留
        // 「导出 config.json / 导入 config.json」两个动作，升版本一个
        // 文件带走全部设置（含皮肤与自定义按键）。
        // 【导出瘦身 2026-10-14】挂件图等大内嵌资产按内容入池去重
        //（bundle 2）：同一张动图在 皮肤.overlay.image 与每个预设槽
        // 里各存一份 base64——现场实例 1.6MB 动图 ×5 份 = 11.2MB 导出；
        // 现导出把 ≥1KB 的 data: 字符串换成 asset: 引用、原图只在顶层
        // assets 池存一份，导入再解回内联（皮肤文件落盘格式不变）。
        // 【独立皮肤随行 2026-10-16】bundle 3：用户自弄的 .ssf（系统
        // 自带四款排除——随安装分发）base64 收进 ssf_skins；全部独立
        // 皮肤的 overrides（字体/横排/四色/挂件快照）收进 ssf_settings
        //——官方皮肤上的用户微调也带（皮肤文件不带但设置无损）。
        ("GET", "/api/settings_export") => {
            // 【治本 2026-11-07】两段式锁：导出主体是 MB 级读盘+解析
            // （皮肤 JSON / ssf 包全量读 + 官方皮语义深比较），旧实现整
            // 段持锁。锁内只取快照（config 克隆 + 目录路径），I/O 全在
            // 锁外。皮肤清单改用自由函数 list_skins_with_palette_at
            // （与 list_skins 同源读盘口径；其排序/空目录兜底条目对导出
            // 无影响——导出按 Map 收编，读不到/解析失败的条目自然跳过）。
            let config = host.engine.config.clone();
            let data_dir = host.data_dir.clone();
            let skins_dir = host.skins_dir();
            let ssf_dir = host.ssf_skins_dir();
            drop(host);
            let mut skins = serde_json::Map::new();
            for (id, _name, _c1, _c2) in list_skins_with_palette_at(&data_dir) {
                let p = skins_dir.join(format!("{id}.json"));
                // 皮肤文件内容原样收编（Skin 结构透传序列化——保留未知
                // 字段由 Skin 自身 serde 决定；读不动的跳过不拖垮导出）
                if let Ok(txt) = std::fs::read_to_string(&p) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                        // 【导出瘦身 2026-10-18】官方皮肤与内嵌版语义
                        // 相同 → 纯冗余（exe 内嵌自愈；夜桜/夜莺两张
                        // 大图皮内联 8.5MB，是「导出 15MB」的主犯）。
                        // 用户改过（配色/挂件，如湖光）= 真用户数据，
                        // 照常带。语义比较（Value 深等）——磁盘皮经
                        // 设置页保存路径重序列化，字节比对恒不等。
                        if crate::host::official_skin_unchanged(&format!("{id}.json"), &v) {
                            continue;
                        }
                        skins.insert(id, v);
                    }
                }
            }
            let mut ssf_skins = serde_json::Map::new();
            let mut ssf_settings = serde_json::Map::new();
            for e in crate::ssf::list_ssf(&data_dir) {
                if e.error.is_some() {
                    continue; // 坏皮不带（导入也过不了校验）
                }
                let cache_dir = crate::ssf::ssf_cache_root(&data_dir).join(&e.id);
                // 设置：overrides.json 原样（结构 SsfOverrides serde 校验
                // 由导入端做；这里透传——未来加字段不炸旧导出/导出端）
                if let Ok(t) = std::fs::read_to_string(cache_dir.join("overrides.json")) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                        ssf_settings.insert(e.id.clone(), v);
                    }
                }
                // 文件：系统自带排除（随安装分发；导出只带用户自弄的）。
                // 【导出瘦身 2026-10-18】从「官方名即排除」收紧为「官方
                // 名且字节未改」——用户导入过同名更新版 = 内容不同 =
                // 会随导出带走（不然迁移丢皮）。
                let file = format!("{}.ssf", e.id);
                let p = ssf_dir.join(&file);
                if let Ok(bytes) = std::fs::read(&p) {
                    if crate::host::official_ssf_unchanged(&file, &bytes) {
                        continue;
                    }
                    if let Ok(b64) = b64::encode(&bytes) {
                        ssf_skins.insert(e.id.clone(), serde_json::json!({ "ssf": b64 }));
                    }
                }
            }
            let mut bundle = serde_json::json!({
                "hufu_settings_bundle": 3,
                "exported_at": hufu_engine::dynamic::date_string_iso(),
                "config": config,
                "skins": skins,
                "ssf_skins": ssf_skins,
                "ssf_settings": ssf_settings,
            });
            // 【导出红线 2026-10-29 用户拍板】①整句模型参数（config.
            // sentence 整节）不进导出——与导入端主权闸（见 settings_import）
            // 构成双向闸，保证「导入导出对模型参数零改动」（换机/回导老
            // 配置都不会把新算法参数带回旧值）。②云同步凭据永不进导出
            //（凭据只存 数据\同步.json，Config 结构本无此节；此处对 config
            // 根做结构性兜底剥除——sync/webdav/password/passphrase 类键
            // 一律不带走，防未来手改件/结构演进漏进来）。
            strip_export_sensitive(&mut bundle);
            let pool = settings_assets_split(&mut bundle);
            if !pool.is_empty() {
                if let Some(obj) = bundle.as_object_mut() {
                    obj.insert("assets".into(), serde_json::Value::Object(pool));
                }
            }
            Response::json(&bundle)
        }
        ("POST", "/api/settings_import") => {
            // body = /api/settings_export 的产物。语义=「叠加到默认值」：
            // config 走 serde 反序列化，缺失字段自动取默认（新版新增项
            // 落默认）、未知字段忽略（老版没有的新物件不炸）——正是
            // 「新增功能按默认值来」的实现。皮肤逐张校验后落盘（id 只
            // 许 [A-Za-z0-9_-]，防路径注入），再整体应用配置。
            // bundle 1=老格式（图内联）；2=资产池引用（导入前解回内联）；
            // 3=+独立皮肤（用户自弄 .ssf 落盘 + 全部 overrides 恢复）。
            let mut v = req.json();
            // 【T2-4 2026-11-07】导入重活（JSON 解析+base64 解码+逐张写
            // 盘+ssf 解包）除「本机 sentence 节」与目录路径外不依赖
            // Host——开头快照后放锁，落盘完成再短锁 apply_config。
            let local_sentence = host.engine.config.sentence.clone();
            let schema_at_start = host.engine.config.schema.current.clone();
            let data_dir = host.data_dir.clone();
            let skins_dir = host.skins_dir();
            let ssf_dir = host.ssf_skins_dir();
            drop(host);
            let bundle_ver = v.get("hufu_settings_bundle").and_then(|x| x.as_i64());
            match bundle_ver {
                Some(1) | Some(2) | Some(3) => {}
                // 【老版裸 config 兼容 2026-10-18】无标记=「导出config.json」
                //（R22 时代）的裸 Config JSON 或「config 节但无标记」手改件：
                // 整体当 config-only 导入（皮肤等节不存在自然跳过——
                // 「叠加到默认值」语义只动配置）。结构由下方 Config serde
                // 校验兜底（缺失补默认、未知忽略——老版本导出的字段漂移
                // 不炸）。标记存在但值不识别=真不是虎符设置文件。
                None => {
                    if !v.get("config").is_some() {
                        let cfg_only = v.clone();
                        v = serde_json::Value::Object(serde_json::Map::new());
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert("config".into(), cfg_only);
                        }
                    }
                }
                _ => {
                    return Response::err(400, "不是虎符设置文件（缺少 hufu_settings_bundle 标记）")
                }
            }
            if bundle_ver == Some(2) || bundle_ver == Some(3) {
                let pool = v
                    .get("assets")
                    .and_then(|x| x.as_object())
                    .cloned()
                    .unwrap_or_default();
                if let Some(skins) = v.get_mut("skins").and_then(|x| x.as_object_mut()) {
                    for (_id, sv) in skins.iter_mut() {
                        settings_assets_merge(sv, &pool);
                    }
                }
            }
            let Some(cfg_v) = v.get("config") else {
                return Response::err(400, "设置文件缺 config 节");
            };
            let imports_trainer_enabled = cfg_v
                .get("trainer")
                .and_then(|section| section.get("enabled"))
                .is_some();
            let cfg: hufu_config::Config = match serde_json::from_value(cfg_v.clone()) {
                Ok(c) => c,
                Err(e) => return Response::err(400, &format!("config 节无效: {e}")),
            };
            let mut cfg = cfg;
            // 【模型参数主权 2026-10-29 用户红线】导入永不改动整句模型
            // 参数：无论导出件新旧（老版本导出的旧参数/手改件），本机
            // sentence 节原样保留——新算法/新调参不因导入回退。导出端
            // 已剥 sentence，本闸是双向闸的另一半（老导出件仍带 sentence）。
            cfg.sentence = local_sentence;
            let mut skins_applied = 0usize;
            if let Some(skins) = v.get("skins").and_then(|x| x.as_object()) {
                // 【P1-20 2026-11-05】两阶段：先全部校验+序列化（内存），
                // 再统一落盘——坏包导入不再产生「第 N 张坏、前 N-1 张已
                // 落盘」的半写混合状态（坏皮肤跳过、好的全量导入语义不
                // 变；仅磁盘级写错误仍逐张计数）。
                let mut staged: Vec<(std::path::PathBuf, String)> = Vec::new();
                for (id, sv) in skins {
                    if id.is_empty()
                        || !id
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                    {
                        continue; // 非法 id 跳过
                    }
                    // 结构校验（Skin serde 通过才进暂存——坏皮肤不写入）
                    if serde_json::from_value::<hufu_skin::Skin>(sv.clone()).is_err() {
                        continue;
                    }
                    if let Ok(txt) = serde_json::to_string(sv) {
                        staged.push((skins_dir.join(format!("{id}.json")), txt));
                    }
                }
                let _ = std::fs::create_dir_all(&skins_dir);
                for (p, txt) in staged {
                    // 【防回归修复(08-reg P3-1) 2026-11-07】tmp+rename 原
                    // 子替换：直写期间 pipe 皮肤重载会读到半截 JSON→解
                    // 析失败把默认皮钉进 (want_ver) 缓存槽直到下次换肤。
                    let tmp = p.with_extension("json.tmp");
                    if std::fs::write(&tmp, txt).is_ok() && std::fs::rename(&tmp, &p).is_ok() {
                        skins_applied += 1;
                    }
                }
            }
            // 【独立皮肤随行 2026-10-16】bundle 3：先落用户自弄的 .ssf
            //（逐张 parse 校验——坏文件绝不落盘，与 import_ssf 同款红
            // 线；同名覆盖=恢复用户快照语义），再对「导出里出现的全部
            // ssf 皮肤」（含系统自带——官方皮肤导入端自愈/已在，只补
            // 设置）建缓存并写 overrides.json（SsfOverrides 结构校验，
            // 坏设置跳过不拖垮整包）。
            let mut ssf_skins_applied = 0usize;
            let mut ssf_settings_applied = 0usize;
            if bundle_ver == Some(3) {
                // 【P1-20 2026-11-05】.ssf 与 overrides 同款两阶段：先全部
                // parse/serde 校验暂存（内存），再统一落盘/建缓存。
                let dir = ssf_dir.clone();
                let _ = std::fs::create_dir_all(&dir);
                let mut staged_ssf: Vec<(String, Vec<u8>)> = Vec::new();
                if let Some(m) = v.get("ssf_skins").and_then(|x| x.as_object()) {
                    for (id, ent) in m {
                        if !crate::ssf::valid_id(id) {
                            continue; // 非法 id 跳过（路径注入防线）
                        }
                        let Some(b64) = ent.get("ssf").and_then(|x| x.as_str()) else {
                            continue;
                        };
                        let Ok(bytes) = b64::decode(b64) else {
                            continue;
                        };
                        // 解析校验（坏皮/超预算不进暂存）
                        if hufu_skin::ssf::parse(&bytes).is_err() {
                            continue;
                        }
                        staged_ssf.push((id.clone(), bytes));
                    }
                }
                for (id, bytes) in staged_ssf {
                    // 【防回归修复(08-reg P3-3 同族) 2026-11-07】.ssf 同
                    // 款 tmp+rename：避免并发 select/bundle_for 撞半截 zip。
                    let final_p = dir.join(format!("{id}.ssf"));
                    let tmp = dir.join(format!("{id}.ssf.tmp"));
                    if std::fs::write(&tmp, &bytes).is_ok()
                        && std::fs::rename(&tmp, &final_p).is_ok()
                    {
                        ssf_skins_applied += 1;
                    }
                }
                let mut staged_ov: Vec<(String, serde_json::Value)> = Vec::new();
                if let Some(m) = v.get("ssf_settings").and_then(|x| x.as_object()) {
                    for (id, ov) in m {
                        if !crate::ssf::valid_id(id) {
                            continue;
                        }
                        // 结构校验（SsfOverrides serde；坏值跳过）
                        if serde_json::from_value::<crate::ssf::SsfOverrides>(ov.clone()).is_err() {
                            continue;
                        }
                        staged_ov.push((id.clone(), ov.clone()));
                    }
                }
                for (id, ov) in staged_ov {
                    // 缓存就绪（缺则解包建目录——含刚落盘的用户皮肤
                    // 与官方自带；失败跳过该皮肤设置）
                    if let Ok(b) = crate::ssf::bundle_for(&data_dir, &id) {
                        let ov_text = serde_json::to_string(&ov).unwrap_or_default();
                        // 【防回归修复(08-reg P3-1 同族)】overrides.json
                        // tmp+rename 原子替换，避免并发读半截。
                        let p = b.cache_dir.join("overrides.json");
                        let tmp = b.cache_dir.join("overrides.json.tmp");
                        if std::fs::write(&tmp, ov_text).is_ok()
                            && std::fs::rename(&tmp, &p).is_ok()
                        {
                            ssf_settings_applied += 1;
                        }
                    }
                }
            }
            // 【T2-4 2026-11-07】落盘完毕，短锁应用配置。
            // 【流畅度二批 2026-11-07】schema 变更段锁外预装载（原
            // apply_config 锁内装载 0.05-2s 顶全机键）：落盘期间运行
            // 时漂移守卫仍在锁内比对；装载放锁外，装载期间再被切走
            // Prepared-resource drift rejects the configuration write before
            // persistence; it cannot silently apply resources for an old schema.
            let mut host = host_cell.lock().unwrap_or_else(|p| p.into_inner());
            // 【防回归修复(08-reg P3-2) 2026-11-07】导入落盘期间并发的
            // 运行时改动（Ctrl+M 切方案/云恢复等）不能被整份 apply_
            // config 吞掉——回填当前 sentence；schema 若期间被改过则
            // 运行时值优先（与旧持锁串行版的最终状态一致）。
            cfg.sentence = host.engine.config.sentence.clone();
            if host.engine.config.schema.current != schema_at_start {
                cfg.schema = host.engine.config.schema.clone();
            }
            let need_load = cfg.schema.current != host.engine.config.schema.current
                || cfg.schema.dir != host.engine.config.schema.dir;
            let pre = if host.config_needs_preparation(&cfg) {
                let data_dir = host.data_dir.clone();
                let orig = host.engine.config.schema.current.clone();
                drop(host);
                let loaded = Host::prepare_config(&data_dir, orig, &cfg, need_load);
                host = host_cell.lock().unwrap_or_else(|p| p.into_inner());
                Some(loaded)
            } else {
                None
            };
            // Old backups predate the trainer switch. Preserve the current local
            // choice rather than silently re-enabling an explicitly disabled entry.
            if !imports_trainer_enabled {
                cfg.trainer = host.engine.config.trainer.clone();
            }
            match host.apply_config(cfg, pre) {
                Ok((need_sentence, teardown)) => {
                    if need_sentence {
                        reload_sentence_bg(teardown, true);
                    }
                    // 【云同步 2026-10-28】导入的配置也进同步
                    sync::notify("配置变化");
                    Response::json(&serde_json::json!({
                        "ok": true,
                        "skins_applied": skins_applied,
                        "ssf_skins_applied": ssf_skins_applied,
                        "ssf_settings_applied": ssf_settings_applied,
                    }))
                }
                Err(e) => Response::err(500, &format!("应用失败: {e}")),
            }
        }
        ("POST", "/api/open_dir") => {
            // body {kind: "data"|"exe"|"schema"|"model"}：只允许受控目录，
            // 不接受任意路径。设置页「数据与备份」的真实打开按钮。
            // 【E-1 2026-11-01】补 kind=model：整句模型目录（ngram_path 父
            // 目录，不存在回退 数据\模型）——给设置页一个合法通道，替代
            // 此前把绝对路径塞进 open_schema_dir 的穿越用法。
            let kind = req
                .json()
                .get("kind")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()));
            let dir = match kind.as_str() {
                "data" => Some(host.data_dir.clone()),
                "exe" => exe_dir,
                "schema" => Some(hufu_engine::Engine::resolve_data_sub(
                    &host.data_dir,
                    &host.engine.config.schema.dir,
                )),
                "model" => {
                    let f = hufu_engine::Engine::resolve_data_sub(
                        &host.data_dir,
                        &host.engine.config.sentence.ngram_path,
                    );
                    f.parent()
                        .filter(|p| p.is_dir())
                        .map(|p| p.to_path_buf())
                        .or_else(|| {
                            let d = hufu_engine::Engine::resolve_data_sub(
                                &host.data_dir,
                                "模型",
                            );
                            d.is_dir().then_some(d)
                        })
                }
                _ => {
                    // 非法 kind 与「目录不存在」分开报：model 分支找不到
                    // 目录返回 None 时，不得误报成 kind 不合法。
                    return Response::err(400, "kind 只能是 data / exe / schema / model");
                }
            };
            match dir {
                Some(dir) if dir.is_dir() => {
                    crate::platform::open_path(&dir);
                    Response::json(&serde_json::json!({"ok": true, "path": dir}))
                }
                // 含 model 分支目录缺失（None/不存在）→ 404，让前端走
                // 剪贴板兜底而非当成参数错误。
                _ => Response::err(404, "目录不存在"),
            }
        }
        ("POST", "/api/open_schema_dir") => {
            // body {name?}：缺省=当前方案。打开方案码表目录的资源管理器窗口。
            // 【E-1 2026-11-01】name 只当方案名用：拒绝路径分隔符/盘符/
            // 「..」（Rust Path::join 遇绝对路径会丢弃基路径——旧版可拿
            // 来打开任意目录，前端 Sentence 页曾借此传模型目录绝对路径；
            // 模型目录请改走 /api/open_dir {kind:"model"}）。
            let name = req
                .json()
                .get("name")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&host.engine.config.schema.current)
                .to_string();
            if name.contains('/')
                || name.contains('\\')
                || name.contains(':')
                || std::path::Path::new(&name)
                    .components()
                    .any(|c| matches!(
                        c,
                        std::path::Component::ParentDir | std::path::Component::CurDir
                    ))
            {
                return Response::err(400, "name 必须是方案名（不允许路径分隔符/绝对路径/..）");
            }
            let base = hufu_engine::Engine::resolve_data_sub(
                &host.data_dir,
                &host.engine.config.schema.dir,
            );
            let dir = base.join(&name);
            // 双保险：规范化后必须仍在码表基目录内（junction/符号链接跟随
            // 后也越不出去）。
            let (cbase, cdir) = (base.canonicalize().ok(), dir.canonicalize().ok());
            if let (Some(cb), Some(cd)) = (cbase, cdir) {
                if !cd.starts_with(&cb) {
                    return Response::err(400, "拒绝越出码表目录的请求");
                }
            }
            if !dir.is_dir() {
                return Response::err(404, &format!("方案目录不存在: {name}"));
            }
            crate::platform::open_path(&dir);
            Response::json(&serde_json::json!({"ok": true, "path": dir}))
        }
        ("POST", "/api/open_personal") => match open_personal(&host) {
            Ok(()) => Response::json(&serde_json::json!({"ok": true})),
            Err(e) => Response::err(400, &e),
        },
        ("POST", "/api/export_schema") => {
            // body {name?, format?, remember?, lines_only?}：name 缺省=
            // 当前方案；format 缺省/空=记忆格式或虎整句 `码 词 词`（字节
            // 级兼容旧导出）。可选 native/rime/duoduo/qq。remember=false
            // 时不记忆（默认记忆——settings 下拉选过即按方案记忆，托盘/
            // 语言栏「导出码表」取记忆格式）。lines_only=true（settings
            // 下拉 onchange 即时记忆用）：只记忆格式不真导出不弹窗。
            // 导出用户调整合并后的完整码表到
            // 数据\码表导出\<方案名>\<方案名> <时间戳>.txt。
            let name = req
                .json()
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let mut format = req
                .json()
                .get("format")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let remember = req
                .json()
                .get("remember")
                .and_then(|x| x.as_bool())
                .unwrap_or(true);
            let lines_only = req
                .json()
                .get("lines_only")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            // 【导出格式记忆 2026-11】format 为空时取该方案记忆格式
            let target_name = if name.is_empty() {
                host.engine.config.schema.current.clone()
            } else {
                name.clone()
            };
            if format.is_empty() {
                if let Some(mem) = host
                    .engine
                    .config
                    .schema
                    .export_formats
                    .get(&target_name)
                {
                    format = mem.clone();
                }
            } else if remember {
                // 显式给格式 → 记忆到该方案（托盘导出下次直接用）
                host.engine
                    .config
                    .schema
                    .export_formats
                    .insert(target_name.clone(), format.clone());
                let _ = host.persist_config();
            }
            if lines_only {
                return Response::json(&serde_json::json!({
                    "ok": true, "remembered": format, "name": target_name
                }));
            }
            // 【流畅度二批 2026-11-07】导出两段式：锁内只做快照（参数
            // 判定+运行态 clone+路径），放锁后全表格式化写盘（0.5-数
            // 秒）——旧实现全程持锁，点一次导出全机按键排队。
            let plan = match host
                .export_snapshot(if name.is_empty() { None } else { Some(&name) }, &format)
            {
                Ok(p) => p,
                Err(e) => return Response::err(500, &format!("导出失败: {e}")),
            };
            drop(host);
            match crate::host::Host::export_execute(plan) {
                Ok((path, n)) => {
                    // 导出即达：文件管理器打开导出子文件夹（码表导出\<方案名>\）
                    if let Some(dir) = std::path::Path::new(&path).parent() {
                        if dir.is_dir() {
                            crate::platform::open_path(dir);
                        }
                    }
                    Response::json(&serde_json::json!({
                        "ok": true, "path": path, "lines": n
                    }))
                }
                Err(e) => Response::err(500, &format!("导出失败: {e}")),
            }
        }
        ("POST", "/api/shutdown") => {
            // 源校验已在 route 入口完成（跨源网页 403）；此处只剩本机
            // 设置页/托盘语义的合法调用
            std::process::exit(0);
        }
        _ => Response::err(404, "not found"),
    }
}

/// Windows 原生小件：单实例互斥 + DPI 感知声明（零依赖 extern）。
#[cfg(windows)]
mod sys_win {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateMutexW(sa: *const core::ffi::c_void, initial: i32, name: *const u16) -> isize;
        fn GetLastError() -> u32;
        fn SetProcessDpiAwarenessContext(value: *mut core::ffi::c_void) -> i32;
        fn SetProcessDpiAwareness(value: u32) -> i32;
    }
    const ERROR_ALREADY_EXISTS: u32 = 183;

    /// 已有实例在跑（命名互斥体命中）→ true。句柄故意不关：进程存续
    /// 期间互斥体必须持有；退出时系统自动回收。
    pub fn already_running() -> bool {
        let name: Vec<u16> = "HuFu-IME-Server-Single-Instance\0".encode_utf16().collect();
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            // 句柄无效（极端：句柄表满）当「未命中」走老路：端口 bind 兜底
            h != 0 && GetLastError() == ERROR_ALREADY_EXISTS
        }
    }

    /// Per-Monitor V2（Win10 1703+）；旧系统回落 per-monitor v1。
    pub fn declare_per_monitor_dpi() {
        unsafe {
            // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = ((HANDLE)-4)
            let pm_v2: *mut core::ffi::c_void = -4isize as *mut core::ffi::c_void;
            if SetProcessDpiAwarenessContext(pm_v2) == 0 {
                // PROCESS_PER_MONITOR_DPI_AWARE = 2
                let _ = SetProcessDpiAwareness(2);
            }
        }
    }

    // 用系统默认关联程序打开 URL（零解释器：直调 ShellExecuteW，不拉
    // cmd/powershell 子进程——运行时零解释器铁律，AGENTS.md 2026-11-05）。
    // 返回值 >32 表示成功（ShellExecuteW 惯例）。
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: isize,
            verb: *const u16,
            file: *const u16,
            params: *const u16,
            dir: *const u16,
            show: i32,
        ) -> isize;
    }
    pub fn open_url_default(url: &str) -> bool {
        const SW_SHOWNORMAL: i32 = 1;
        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        let file: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        let r = unsafe {
            ShellExecuteW(0, verb.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL)
        };
        if r <= 32 {
            // ShellExecuteW 惯例：<=31 为错误码（27=SE_ERR_DDEFAIL 等），
            // 落 stderr 供末级兜底失败排查。
            eprintln!("ShellExecuteW 失败码 {r}（{url}）");
        }
        r > 32
    }

    // 【审计 P3 2026-11-05】MSDN：ShellExecuteW 前应初始化 COM（个别
    // 浏览器/Shell 扩展走 COM/DDE 路径）。APARTMENTTHREADED|DISABLE_OLE1DDE。
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(pvreserved: *mut core::ffi::c_void, dwcoinit: u32) -> i32;
    }
    pub unsafe fn co_init_apartment() -> i32 {
        CoInitializeEx(std::ptr::null_mut(), 0x2 | 0x4)
    }

    // 【审计 P2-D 2026-11-05】真实「下载」文件夹（FOLDERID_Downloads），
    // 校验式更新下载的落盘位置。GUID = {374DE290-123F-4565-9164-39C4925E467B}。
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const u8,
            flags: u32,
            token: isize,
            path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(pv: *mut core::ffi::c_void);
    }
    /// 返回「下载」文件夹；失败返回 None（调用方回退 %USERPROFILE%\Downloads）。
    pub unsafe fn known_downloads_dir() -> Option<std::path::PathBuf> {
        const FOLDERID_DOWNLOADS: [u8; 16] = [
            0x90, 0xE2, 0x4D, 0x37, 0x3F, 0x12, 0x65, 0x45, 0x91, 0x64, 0x39, 0xC4, 0x92, 0x5E, 0x46, 0x7B,
        ];
        let mut p: *mut u16 = std::ptr::null_mut();
        if SHGetKnownFolderPath(FOLDERID_DOWNLOADS.as_ptr(), 0, 0, &mut p) < 0 {
            return None;
        }
        if p.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *p.add(len) != 0 {
            len += 1;
        }
        let s = String::from_utf16(std::slice::from_raw_parts(p, len)).ok();
        CoTaskMemFree(p as *mut core::ffi::c_void);
        s.map(std::path::PathBuf::from)
    }

    /// 【更新下载 2026-11-06】打开任意文件/目录（ShellExecuteW "open"）。
    /// 零解释器：不经过 cmd/PowerShell，行为等同资源管理器双击。
    pub fn open_path_default(p: &std::path::Path) -> bool {
        use std::os::windows::ffi::OsStrExt;
        const SW_SHOWNORMAL: i32 = 1;
        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        let file: Vec<u16> = p.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let r = unsafe {
            ShellExecuteW(
                0,
                verb.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if r <= 32 {
            eprintln!("ShellExecuteW 失败码 {r}（{}）", p.display());
        }
        r > 32
    }

    // 【更新下载 2026-11-06】在资源管理器中打开父目录并选中该文件：
    // SHParseDisplayName 拿绝对 pidl → SHOpenFolderAndSelectItems(pidl,0,..)
    // 即「定位到该项」；失败退化为打开父目录。全程 Shell API，零子进程。
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHParseDisplayName(
            pszname: *const u16,
            pbc: *mut core::ffi::c_void,
            ppidl: *mut *mut core::ffi::c_void,
            sfgaoin: u32,
            psfgaoout: *mut u32,
        ) -> i32;
        fn SHOpenFolderAndSelectItems(
            pidlfolder: *const core::ffi::c_void,
            cidl: u32,
            apidl: *const *const core::ffi::c_void,
            dwflags: u32,
        ) -> i32;
    }
    pub fn reveal_in_explorer(p: &std::path::Path) -> bool {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = p.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        unsafe {
            let mut pidl: *mut core::ffi::c_void = std::ptr::null_mut();
            let hr = SHParseDisplayName(
                wide.as_ptr(),
                std::ptr::null_mut(),
                &mut pidl,
                0,
                std::ptr::null_mut(),
            );
            if hr >= 0 && !pidl.is_null() {
                let hr2 = SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0);
                CoTaskMemFree(pidl as *mut core::ffi::c_void);
                if hr2 >= 0 {
                    return true;
                }
                eprintln!("SHOpenFolderAndSelectItems 失败 HRESULT={hr2:#x}");
            } else {
                eprintln!("SHParseDisplayName 失败 HRESULT={hr:#x}");
            }
            match p.parent() {
                Some(d) => open_path_default(d),
                None => false,
            }
        }
    }

    // ── 设置窗口（Chromium --app）居中参数 ──
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetSystemMetrics(nindex: i32) -> i32;
        fn SystemParametersInfoW(
            action: u32,
            size: u32,
            param: *mut core::ffi::c_void,
            winini: u32,
        ) -> i32;
        fn MonitorFromPoint(pt: Point, flags: u32) -> isize;
    }

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    /// 设置窗口期望 DIP 尺寸（900×800 用户定稿；逻辑像素，与屏幕缩放无关）。
    const SETTINGS_W: i32 = 900;
    const SETTINGS_H: i32 = 800;

    // 动态解析小件（shcore/user32 的 DPI API 老系统没有——静态导入拒载）
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> isize;
        fn GetProcAddress(h: isize, name: *const u8) -> *const core::ffi::c_void;
    }

    /// 主屏**当前**有效 DPI（实时缩放，Chromium 同口径）。
    ///
    /// 【GetDpiForSystem 失效修复】GetDpiForSystem 给的是登录时锁定的系统
    /// DPI——用户登录后改缩放（Win10 1703+ 免注销立即生效）它不跟随，
    /// 改完再开设置窗仍按旧缩放算坐标（实机复测「跟没改一样」）。
    /// 改用 shcore!GetDpiForMonitor(主屏, MDT_EFFECTIVE_DPI) 拿实时值，
    /// 失败再退 GetDpiForSystem、96 倍数反推。GetDpiForMonitor/GetDpiForSystem
    /// 都动态解析：老系统没有这些入口，静态导入会让 exe 直接拒载。
    fn primary_dpi() -> u32 {
        unsafe {
            let resolve = |dll: &str, proc: &str| -> Option<*const core::ffi::c_void> {
                let mut d: Vec<u16> = dll.encode_utf16().collect();
                d.push(0);
                let mut p = proc.as_bytes().to_vec();
                p.push(0);
                let h = GetModuleHandleW(d.as_ptr());
                if h == 0 {
                    return None;
                }
                let a = GetProcAddress(h, p.as_ptr());
                if a.is_null() { None } else { Some(a) }
            };
            // 1) shcore!GetDpiForMonitor(primary, MDT_EFFECTIVE_DPI=0)；
            //    MONITOR_DEFAULTTOPRIMARY=1：主屏原点恒为 (0,0)
            if let Some(f) = resolve("shcore.dll", "GetDpiForMonitor") {
                let f: unsafe extern "system" fn(isize, i32, *mut u32, *mut u32) -> i32 =
                    std::mem::transmute(f);
                let mon = MonitorFromPoint(Point { x: 0, y: 0 }, 1);
                let (mut dx, mut dy) = (0u32, 0u32);
                // HRESULT S_OK = 0
                if mon != 0 && f(mon, 0, &mut dx, &mut dy) == 0 {
                    let d = dx.max(dy);
                    if (96..=480).contains(&d) {
                        return d;
                    }
                }
            }
            // 2) user32!GetDpiForSystem（登录系统 DPI，实时性差——兜底）
            if let Some(f) = resolve("user32.dll", "GetDpiForSystem") {
                let f: unsafe extern "system" fn() -> u32 = std::mem::transmute(f);
                let d = f();
                if (96..=480).contains(&d) {
                    return d;
                }
            }
            // 3) 极老系统：主屏宽恰为 96 整数倍且商在常见档位 → 反推
            let sw = GetSystemMetrics(0);
            if sw > 0 && sw % 96 == 0 {
                let f = sw / 96;
                if (1..=4).contains(&f) {
                    return (96 * f) as u32;
                }
            }
            96
        }
    }

    /// 主屏 DIP 工作区（去任务栏）+ 主屏当前有效 DPI。
    ///
    /// 自进程是 Per-Monitor V2，SystemParametersInfoW(SPI_GETWORKAREA) 返回
    /// 主屏物理像素；primary_dpi() 给主屏实时有效缩放（与 Edge/Chrome
    /// manifest 的缩放口径一致）。折算成 96 基准 DIP——即 Chromium
    /// --window-size/--window-position 的解释空间。
    /// 返回 ((原点x, 原点y, 宽, 高), dpi)：原点非 (0,0)（任务栏在上/左）时
    /// 居中要以它为基准。
    fn work_area_and_dpi() -> ((i32, i32, i32, i32), u32) {
        unsafe {
            let mut wa = Rect { left: 0, top: 0, right: 0, bottom: 0 };
            // SPI_GETWORKAREA = 0x0030；仅主屏，不含副屏
            SystemParametersInfoW(0x30, 0, &mut wa as *mut Rect as *mut core::ffi::c_void, 0);
            (
                (wa.left, wa.top, wa.right - wa.left, wa.bottom - wa.top),
                primary_dpi(),
            )
        }
    }

    /// 设置窗口的 `--window-size` / `--window-position` 参数（DIP 空间）。
    /// 【尺寸定稿】固定 900×800 DIP（用户定稿：按工作区占比缩 DIP 会让
    /// 高缩放下窗口变小、内容挤在一起——实寸恒定的代价不划算，放弃）。
    /// 尺寸 clamp 到 DIP 工作区（小屏不溢出），工作区 DIP 中心居中
    ///（任务栏在上/左的原点同样成立）。DPI 取实时值（primary_dpi），
    /// 登录后改缩放不注销也能算对坐标。
    pub fn settings_window_args() -> (String, String) {
        let ((wa_x, wa_y, wa_w, wa_h), dpi) = work_area_and_dpi();
        let scale = dpi as f64 / 96.0;
        // 物理像素 → DIP（96 基准）；四舍五入 ±1 DIP 无感
        let to_dip = |v: i32| (v as f64 / scale).round() as i32;
        let (wa_x, wa_y, wa_w, wa_h) = (to_dip(wa_x), to_dip(wa_y), to_dip(wa_w), to_dip(wa_h));
        let w = SETTINGS_W.min(wa_w.max(0));
        let h = SETTINGS_H.min(wa_h.max(0));
        let x = wa_x + (wa_w - w) / 2;
        let y = wa_y + (wa_h - h) / 2;
        (
            format!("--window-size={w},{h}"),
            format!("--window-position={x},{y}"),
        )
    }

    // ── 【设置窗唯一性 2026-10-10】已开设置窗的发现与前置 ──
    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(lpenumfunc: isize, lparam: isize) -> i32;
        fn GetWindowTextW(hwnd: isize, lpstring: *mut u16, cchmax: i32) -> i32;
        fn GetClassNameW(hwnd: isize, lpclassname: *mut u16, cchmax: i32) -> i32;
        fn IsWindowVisible(hwnd: isize) -> i32;
        fn IsIconic(hwnd: isize) -> i32;
        fn ShowWindow(hwnd: isize, ncmdshow: i32) -> i32;
        fn SetForegroundWindow(hwnd: isize) -> i32;
        fn keybd_event(bvk: u8, bscan: u8, dwflags: u32, dwextrainfo: usize);
    }

    /// 找到设置窗（--app 窗口标题=页面 <title>「虎符 HuFu · 设置」，
    /// 专属 Profile 实例不会与其他窗口撞标题）并弹到最前。返回是否
    /// 找到并前置——调用方（Ctrl+Alt+H/托盘）据此决定要不要开新窗
    ///（用户规格：唯一性——一直按不再一直弹出）。
    pub unsafe fn raise_settings_window() -> bool {
        // EnumWindows 回调只收 HWND；结果放 thread-local 风格静态原子
        //（回调在同线程执行，窗口枚举期间独占）。
        static FOUND: std::sync::atomic::AtomicIsize =
            std::sync::atomic::AtomicIsize::new(0);
        FOUND.store(0, std::sync::atomic::Ordering::SeqCst);
        unsafe extern "system" fn cb(hwnd: isize, _lparam: isize) -> i32 {
            if IsWindowVisible(hwnd) == 0 {
                return 1; // 继续枚举
            }
            let mut buf = [0u16; 64];
            let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
            if n <= 0 {
                return 1;
            }
            let title = String::from_utf16_lossy(&buf[..n as usize]);
            // 只认新壳的窗口类，避免把标题里带「虎符/设置」的浏览器/聊天窗口
            // 当成设置窗（2026-10-31 实测 DSH 会话标题会命中）。
            let mut cbuf = [0u16; 64];
            let cn = GetClassNameW(hwnd, cbuf.as_mut_ptr(), cbuf.len() as i32);
            if cn <= 0 {
                return 1;
            }
            let class = String::from_utf16_lossy(&cbuf[..cn as usize]);
            if class != "HufuSettingsWnd" {
                return 1;
            }
            if title.contains("虎符") && title.contains("设置") {
                FOUND.store(hwnd, std::sync::atomic::Ordering::SeqCst);
                return 0; // 找到即停
            }
            1
        }
        // 【lint 2026-10-26】函数项先转函数指针再转整数（直转告警）。
        EnumWindows(cb as unsafe extern "system" fn(isize, isize) -> i32 as isize, 0);
        let hwnd = FOUND.load(std::sync::atomic::Ordering::SeqCst);
        if hwnd == 0 {
            return false;
        }
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, 9); // SW_RESTORE
        }
        // 【前台锁定绕行】后台进程直接 SetForegroundWindow 常被系统
        // 降级为任务栏闪烁：合成一记 Alt 按抬（经典手法）解锁前台权，
        // 再置顶。keybd_event 与真实输入同管线，对应用无副作用。
        const KEYEVENTF_KEYUP: u32 = 0x2;
        keybd_event(0x12, 0, 0, 0); // VK_MENU down
        let _ = SetForegroundWindow(hwnd);
        keybd_event(0x12, 0, KEYEVENTF_KEYUP, 0); // VK_MENU up
        true
    }
}

/// Unix 原生小件：flock 单实例（零依赖 extern）。Linux 适配 2026-09-19。
#[cfg(unix)]
mod sys_unix {
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const LOCK_EX: i32 = 2; // 排他锁
    const LOCK_NB: i32 = 4; // 非阻塞

    /// 数据目录 `.lock` 文件排他锁；已被占用 → true。
    /// 成功时故意不关 fd（`mem::forget`）：进程存续期间锁必须持有，
    /// 退出时由内核自动释放。开不了锁文件时不拦（HTTP 端口 bind 兜底）。
    pub fn already_running(data_dir: &Path) -> bool {
        let f = match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(data_dir.join(".lock"))
        {
            Ok(f) => f,
            Err(_) => return false,
        };
        let r = unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) };
        if r != 0 {
            return true;
        }
        std::mem::forget(f);
        false
    }
}

// ── 设置导出 base64【独立皮肤随行 2026-10-16】────────────────────────
// .ssf 是二进制（1-3MB），进 JSON 得文本编码。标准字母表+padding 手写
// （零依赖；engine 无 base64 crate，为此引依赖不值）。编解码对称、
// 拒绝非法字符（导入文件可能是用户手改过的）。
mod b64 {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn encode(data: &[u8]) -> Result<String, ()> {
        let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
        for chunk in data.chunks(3) {
            let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
            let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
            out.push(TBL[(n >> 18) as usize & 63] as char);
            out.push(TBL[(n >> 12) as usize & 63] as char);
            out.push(if chunk.len() > 1 { TBL[(n >> 6) as usize & 63] as char } else { '=' });
            out.push(if chunk.len() > 2 { TBL[n as usize & 63] as char } else { '=' });
        }
        Ok(out)
    }

    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    pub fn decode(s: &str) -> Result<Vec<u8>, ()> {
        let s = s.trim();
        if s.is_empty() {
            return Ok(Vec::new());
        }
        if s.len() % 4 != 0 {
            return Err(());
        }
        let bytes = s.as_bytes();
        // 每 4 字符 → 3 字节；末组 padding 只许 =（0/1/2 个且只居末尾）
        let mut out = Vec::with_capacity(s.len() / 4 * 3);
        for (ci, chunk) in bytes.chunks(4).enumerate() {
            let last = ci == bytes.len() / 4 - 1;
            let pad = chunk.iter().rev().take_while(|&&c| c == b'=').count();
            if pad > 0 && !last {
                return Err(()); // = 只许出现在最后一组
            }
            if pad > 2 || chunk[..4 - pad].iter().any(|&c| c == b'=') {
                return Err(()); // _= _=_ 等中间带 = 非法
            }
            let mut n: u32 = 0;
            for &c in &chunk[..4 - pad] {
                n = (n << 6) | val(c).ok_or(())?;
            }
            n <<= pad * 6;
            out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8][..3 - pad]);
        }
        Ok(out)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn roundtrip() {
            for len in 0..64 {
                let data: Vec<u8> = (0..len as u8).map(|i| i.wrapping_mul(37).wrapping_add(len as u8)).collect();
                let e = encode(&data).unwrap();
                assert_eq!(decode(&e).unwrap(), data, "len={len}");
            }
            // RFC 4648 向量
            assert_eq!(encode(b"").unwrap(), "");
            assert_eq!(encode(b"f").unwrap(), "Zg==");
            assert_eq!(encode(b"fo").unwrap(), "Zm8=");
            assert_eq!(encode(b"foo").unwrap(), "Zm9v");
            assert_eq!(decode("Zm9v").unwrap(), b"foo");
            // 非法输入拒绝
            assert!(decode("A").is_err());
            assert!(decode("====").is_err());
            assert!(decode("AB!C").is_err());
        }
    }
}

// ── 设置导出资产池【导出瘦身 2026-10-14】─────────────────────────────
// 挂件图（overlay.image 与每个预设槽的 image）在皮肤 JSON 里各存一份
// base64：现场实测同一张 1.6MB 动图 ×5 份 = 11.2MB 导出。导出把
// ≥1KB 的 data: 字符串换成 asset:img-<hash>-<len> 引用、原图只在顶层
// assets 池存一份；导入解回内联（皮肤文件落盘格式不变，运行时零影响）。
// 纯函数、递归遍历任意嵌套（未来其他大内嵌字段自动受益）。
mod settings_assets {
    use serde_json::Value;

    /// 引用键：内容哈希 + 长度（防碰撞双保险）。DefaultHasher::new()
    /// 固定键、进程间确定——键只需在同一份导出文件内自洽即可。
    fn asset_key(data_uri: &str) -> String {
        use std::hash::Hasher;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        h.write(data_uri.as_bytes());
        format!("asset:img-{:016x}-{}", h.finish(), data_uri.len())
    }

    /// 递归把 v 里 ≥1KB 的 data: 字符串替换为 asset: 引用，原图收入池
    ///（同图只存一份）。返回池（可能为空）。
    pub fn split(v: &mut Value) -> serde_json::Map<String, Value> {
        let mut pool = serde_json::Map::new();
        fn walk(v: &mut Value, pool: &mut serde_json::Map<String, Value>) {
            match v {
                Value::String(s) => {
                    if s.starts_with("data:") && s.len() >= 1024 && !s.starts_with("asset:") {
                        let key = asset_key(s);
                        pool.entry(key.clone())
                            .or_insert_with(|| Value::String(s.clone()));
                        *s = key;
                    }
                }
                Value::Object(m) => {
                    for (_k, vv) in m.iter_mut() {
                        walk(vv, pool);
                    }
                }
                Value::Array(a) => {
                    for vv in a.iter_mut() {
                        walk(vv, pool);
                    }
                }
                _ => {}
            }
        }
        walk(v, &mut pool);
        pool
    }

    /// 递归把 asset: 引用解回池里的原图；池里没有的引用置空串（文件
    /// 残缺时不炸、皮肤其余部分照常——image="" 是合法态）。
    pub fn merge(v: &mut Value, pool: &serde_json::Map<String, Value>) {
        match v {
            Value::String(s) => {
                if s.starts_with("asset:") {
                    *s = pool
                        .get(s.as_str())
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                }
            }
            Value::Object(m) => {
                for (_k, vv) in m.iter_mut() {
                    merge(vv, pool);
                }
            }
            Value::Array(a) => {
                for vv in a.iter_mut() {
                    merge(vv, pool);
                }
            }
            _ => {}
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// 真实结构的缩样：皮肤.overlay.image + presets 槽各一份同图。
        #[test]
        fn split_dedupes_and_merge_restores() {
            let img = format!("data:image/gif;base64,{}", "A".repeat(2048));
            let orig = serde_json::json!({
                "overlay": {
                    "image": img,
                    "enabled": true,
                    "presets": [
                        { "image": img, "base_height": 60 },
                        { "image": img, "base_height": 45 },
                    ],
                },
                "colors": { "bg": "#fff" },
            });
            let mut v = orig.clone();
            let pool = split(&mut v);
            // 3 份同图 → 池 1 条、3 处引用同键
            assert_eq!(pool.len(), 1, "同图只入池一份");
            let key = pool.keys().next().unwrap().clone();
            assert_eq!(v["overlay"]["image"].as_str().unwrap(), key);
            assert_eq!(v["overlay"]["presets"][0]["image"].as_str().unwrap(), key);
            assert_eq!(v["overlay"]["presets"][1]["image"].as_str().unwrap(), key);
            // 体积坍缩：3 份图变 1 份 + 3 个短键
            let before = orig.to_string().len();
            let after =
                v.to_string().len() + pool.values().map(|x| x.to_string().len()).sum::<usize>();
            assert!(after * 2 < before, "至少省一半: {after} vs {before}");
            // 解回 = 逐字节等价（round-trip 无损）
            let mut back = v.clone();
            merge(&mut back, &pool);
            assert_eq!(back, orig, "merge 后与原 JSON 等价");
        }

        #[test]
        fn small_and_non_data_untouched() {
            let mut v = serde_json::json!({
                "a": "data:image/png;base64,SHORT",
                "b": "普通文本 data: 前缀不在开头",
                "c": 42,
            });
            let pool = split(&mut v);
            assert!(pool.is_empty(), "小图/非 data: 不进池");
            assert_eq!(v["a"].as_str().unwrap(), "data:image/png;base64,SHORT");
        }

        #[test]
        fn missing_ref_blanks_not_panics() {
            let mut v = serde_json::json!({ "overlay": { "image": "asset:img-deadbeef-9" } });
            merge(&mut v, &serde_json::Map::new());
            assert_eq!(v["overlay"]["image"].as_str().unwrap(), "");
        }
    }
}
use settings_assets::{merge as settings_assets_merge, split as settings_assets_split};

#[cfg(test)]
mod export_import_redline {
    use super::*;

    /// 导出剥除：sentence（模型参数）与凭据类键不进导出，普通节保留。
    #[test]
    fn export_strips_model_params_and_creds() {
        let mut bundle = serde_json::json!({
            "hufu_settings_bundle": 3,
            "config": {
                "sentence": { "enabled": true, "rerank": { "enabled": true } },
                "sync": { "pass": "x" },
                "webdav": { "url": "https://dav.example" },
                "password": "p", "passphrase": "q",
                "input": { "tab_clear": true },
                "candidates": { "page_size": 4 }
            },
            "skins": {}
        });
        strip_export_sensitive(&mut bundle);
        let c = &bundle["config"];
        assert!(c.get("sentence").is_none(), "模型参数整节不进导出");
        for k in ["sync", "webdav", "password", "passphrase"] {
            assert!(c.get(k).is_none(), "凭据键 {k} 不进导出");
        }
        assert!(c.get("input").is_some() && c.get("candidates").is_some(), "普通设置照常保留");
    }

    /// round-trip 红线：导出（无 sentence）→ 导入（serde 补默认 → 主权闸
    /// 覆盖为本机值），模型参数零改动；老版本导出件自带 sentence 同样
    /// 被主权闸压回本机值。
    #[test]
    fn export_then_import_model_params_untouched() {
        let machine = hufu_config::Config::default();
        // 新导出件：sentence 已被剥除
        let mut bundle = serde_json::json!({ "config": serde_json::to_value(&machine).unwrap() });
        strip_export_sensitive(&mut bundle);
        assert!(bundle["config"].get("sentence").is_none());
        let mut cfg: hufu_config::Config =
            serde_json::from_value(bundle["config"].clone()).unwrap();
        cfg.sentence = machine.sentence.clone();
        assert_eq!(cfg.sentence, machine.sentence, "新导出件 round-trip 零改动");

        // 老导出件：仍带旧 sentence 参数
        let mut stale = serde_json::to_value(&machine).unwrap();
        stale["sentence"]["early_need"] = serde_json::json!(99);
        stale["sentence"]["rerank"]["enabled"] = serde_json::json!(!machine.sentence.rerank.enabled);
        let mut cfg2: hufu_config::Config = serde_json::from_value(stale).unwrap();
        cfg2.sentence = machine.sentence.clone();
        assert_eq!(cfg2.sentence, machine.sentence, "老导出件导入后模型参数仍是本机值");
        assert_ne!(cfg2.sentence.early_need, 99);
    }
}

// ── 挂件图跨皮肤清扫【2026-10-18 用户拍板】─────────────────────────────
// 「删除图片」只清当前编辑的皮肤；同一张动图往往存进了多张皮肤（即存
// 管线只写当前皮，各存一份 base64）。残图让导出/皮肤目录背着死重量
//（现场：640KB 图 ×3 皮 → 「已删仍 600KB 导出」）。本模块按原图内容
// 字符串递归清扫（overlay.image/预设槽/SSF overrides 深层全覆盖），
// 命中置 null（与「删除图片」按钮同语义），键名 image 时顺带清兄弟
// proc（裁剪/抠图参数属图）。纯函数，供 /api/skin/overlay-purge 用。
mod overlay_purge {
    use serde_json::Value;

    pub fn purge_widget_image(v: &mut Value, target: &str) -> usize {
        match v {
            Value::Object(m) => {
                let mut hits = 0usize;
                let keys: Vec<String> = m.keys().cloned().collect();
                for k in keys {
                    let Some(vv) = m.get_mut(&k) else { continue };
                    let hit = matches!(&*vv, Value::String(s) if s.as_str() == target);
                    if hit {
                        *vv = Value::Null;
                        hits += 1;
                        if k == "image" {
                            if let Some(p) = m.get_mut("proc") {
                                *p = Value::Null;
                            }
                        }
                    } else {
                        hits += purge_widget_image(vv, target);
                    }
                }
                hits
            }
            Value::Array(a) => a.iter_mut().map(|x| purge_widget_image(x, target)).sum(),
            _ => 0,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        #[test]
        fn purge_matches_and_proc_sibling() {
            let gif = "data:image/gif;base64,AAA";
            let mut v = json!({
                "id": "hufu-chenwu",
                "overlay": { "enabled": false, "image": gif, "proc": { "tol": 30 } },
                "presets": [
                    { "name": "a", "overlay": { "image": gif, "proc": { "tol": 9 } } },
                    { "name": "b", "overlay": { "image": "data:image/png;base64,BBB" } }
                ]
            });
            let n = purge_widget_image(&mut v, gif);
            assert_eq!(n, 2, "顶层+预设槽两处命中");
            assert!(v["overlay"]["image"].is_null());
            assert!(v["overlay"]["proc"].is_null(), "image 命中时兄弟 proc 一并清");
            assert!(v["presets"][0]["overlay"]["image"].is_null());
            assert!(v["presets"][0]["overlay"]["proc"].is_null());
            assert_eq!(
                v["presets"][1]["overlay"]["image"],
                json!("data:image/png;base64,BBB"),
                "不同的图不动"
            );
            assert_eq!(v["id"], "hufu-chenwu", "其余字段原样");
            assert_eq!(v["overlay"]["enabled"], json!(false), "开关保留");
        }
    }
}

#[cfg(test)]
mod sound_pack_tests {
    use super::*;

    fn mk_data_root(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("hufu-sndpack-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let snd = dir.join("音效");
        std::fs::create_dir_all(snd.join("圣熊猫")).unwrap();
        std::fs::create_dir_all(snd.join("半成品")).unwrap();
        // 根目录四件（旧模式）
        for t in SOUND_TAGS {
            std::fs::write(snd.join(format!("{t}.wav")), [0u8, 1, 2, 3]).unwrap();
        }
        // 圣熊猫包四件（内容可区分）
        for t in SOUND_TAGS {
            std::fs::write(snd.join("圣熊猫").join(format!("{t}.wav")), [9u8, 9, 9]).unwrap();
        }
        // 半成品目录只有 key（不进列表）
        std::fs::write(snd.join("半成品").join("key.wav"), [7u8, 7]).unwrap();
        dir
    }

    #[test]
    fn sound_wav_path_pack_priority_and_fallback() {
        let dir = mk_data_root("path");
        // 包命中：读包内文件
        let p = sound_wav_path(&dir, "圣熊猫", "key");
        assert!(p.ends_with(r"音效\圣熊猫\key.wav") || p.to_string_lossy().contains("圣熊猫"), "包内优先: {p:?}");
        assert_eq!(std::fs::read(&p).unwrap(), vec![9u8, 9, 9]);
        // 包缺失：回退根目录（旧模式兼容）
        let p = sound_wav_path(&dir, "不存在的包", "key");
        assert_eq!(std::fs::read(&p).unwrap(), vec![0u8, 1, 2, 3], "包缺失回退根目录");
        // 非法包名（穿越/分隔符/空）：一律回退根目录
        for bad in ["..", "a/b", "a\\b", "  ", ""] {
            let p = sound_wav_path(&dir, bad, "key");
            assert_eq!(std::fs::read(&p).unwrap(), vec![0u8, 1, 2, 3], "非法包名[{bad}]回退根");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sound_pack_listing_complete_only() {
        let dir = mk_data_root("list");
        let list = sound_pack_list(&dir);
        assert_eq!(list, vec!["圣熊猫".to_string()], "四件齐才算包，半成品/根文件不进: {list:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sound_pack_name_ok_rules() {
        assert!(sound_pack_name_ok("圣熊猫"));
        assert!(sound_pack_name_ok("cream-nk_v2"));
        assert!(!sound_pack_name_ok(""), "空名=根目录模式，不算包");
        assert!(!sound_pack_name_ok(".."));
        assert!(!sound_pack_name_ok("a/b"));
        assert!(!sound_pack_name_ok("a\\b"));
        assert!(!sound_pack_name_ok("a:b"));
        assert!(!sound_pack_name_ok("a\nb"), "控制字符拒");
        assert!(!sound_pack_name_ok(&"x".repeat(65)), "超长拒");
    }
}

#[cfg(test)]
mod next_ui_tests {
    use super::*;

    #[test]
    fn next_ui_assets_are_embedded() {
        let index = next_static("/next").expect("NEXT_INDEX missing: build settings-app/dist first");
        let html = String::from_utf8_lossy(&index.body);
        assert!(html.contains("/assets/"), "index should reference /assets: {html}");

        let js = NEXT_ASSETS
            .iter()
            .find(|(p, _, _)| p.ends_with(".js"))
            .expect("no embedded .js asset");
        let asset = next_static(js.0).expect("embedded js route");
        assert_eq!(asset.content_type, "application/javascript; charset=utf-8");
        assert!(!asset.body.is_empty());

        assert!(next_static("/hufu-icon-q-256.png").is_some());
        assert!(next_static("/assets/does-not-exist.js").is_none());
    }

    #[test]
    fn next_ui_http_smoke() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::Arc;
        use std::time::Duration;

        // Grab a free loopback port, keep the listener, then hand it to the real HTTP loop.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind probe");
        let addr = listener.local_addr().unwrap().to_string();

        let handler = Arc::new(|req: &http::Request| -> http::Response {
            if req.method == "GET" {
                if let Some(resp) = next_static(&req.path) {
                    return resp;
                }
            }
            http::Response::err(404, "not found")
        });
        std::thread::spawn(move || {
            let _ = http::serve(listener, handler);
        });

        let mut stream = None;
        for _ in 0..40 {
            if let Ok(s) = TcpStream::connect(&addr) {
                stream = Some(s);
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let mut stream = stream.expect("test HTTP server did not start");

        let js_path = NEXT_ASSETS
            .iter()
            .find(|(p, _, _)| p.ends_with(".js"))
            .expect("embedded js")
            .0;
        for (path, expect_type) in [("/next", "text/html"), (js_path, "application/javascript")] {
            // HTTP/1.1 needs real CRLF; build the request as bytes.
            let crlf = [13u8, 10u8];
            let mut request = format!("GET {path} HTTP/1.1").into_bytes();
            request.extend_from_slice(&crlf);
            request.extend_from_slice(b"Host: 127.0.0.1");
            request.extend_from_slice(&crlf);
            request.extend_from_slice(b"Connection: close");
            request.extend_from_slice(&crlf);
            request.extend_from_slice(&crlf);
            stream.write_all(&request).expect("write request");
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).expect("read response");
            let text = String::from_utf8_lossy(&raw);
            assert!(text.starts_with("HTTP/1.1 200"), "{path}: {text}");
            assert!(text.to_ascii_lowercase().contains(expect_type), "{path}: {text}");
            if path == "/next" {
                assert!(text.contains("/assets/"), "index body should reference assets");
            }
            // Reconnect for the next request (Connection: close).
            if path != js_path {
                stream = TcpStream::connect(&addr).expect("reconnect");
            }
        }
    }
}


#[cfg(test)]
mod config_route_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    use crate::GLOBALS_TEST_MUTEX as ROUTE_TEST_MUTEX;

    fn call(addr: &str, method: &str, path: &str, value: &serde_json::Value) -> (u16, serde_json::Value) {
        let body = if method == "GET" { Vec::new() } else { serde_json::to_vec(value).unwrap() };
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&body).unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").expect("HTTP response");
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, serde_json::from_str(body).unwrap())
    }

    fn get_config(addr: &str) -> serde_json::Value {
        let (status, cfg) = call(addr, "GET", "/api/config", &serde_json::Value::Null);
        assert_eq!(status, 200);
        cfg
    }

    fn latency_fixture(tag: &str) -> (PathBuf, Host) {
        let root = std::env::temp_dir().join(format!("hufu-latency-{tag}-{}", std::process::id()));
        let data = root.join("数据");
        std::fs::create_dir_all(&data).unwrap();
        for name in ["A", "B"] {
            let dir = root.join("码表").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("main.txt"), format!("#hufu-dict v1 name={name}\na\t后\n")).unwrap();
        }
        std::fs::write(data.join("config.json"), serde_json::to_vec(&serde_json::json!({
            "schema": { "dir": "码表", "current": "A" },
            "input": { "auto_push": false, "auto_select_unique": false },
            "sentence": { "enabled": false, "rerank": { "enabled": false } },
            "user": { "auto_frequency": false, "log_adjust": false }
        })).unwrap()).unwrap();
        let host = Host::new(&data).unwrap();
        (root, host)
    }

    #[test]
    fn settings_commit_uses_prepared_schema_and_conversion_without_reading_again() {
        let _serial = ROUTE_TEST_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
        let (root, mut host) = latency_fixture("prepared-config");
        let conversion = host.data_dir.join("转换词典");
        std::fs::create_dir_all(&conversion).unwrap();
        std::fs::write(conversion.join("STCharacters.txt"), "后\t後\n").unwrap();
        let mut cfg = host.engine.config.clone();
        cfg.schema.current = "B".into();
        cfg.opencc.enabled = true;
        let prepared = Host::prepare_config(&host.data_dir, "A".into(), &cfg, true);
        std::fs::remove_dir_all(root.join("码表/B")).unwrap();
        std::fs::remove_dir_all(conversion).unwrap();
        host.apply_config(cfg, Some(prepared)).unwrap();
        assert_eq!(host.engine.config.schema.current, "B");
        let out = host.process_key(parse_key(&serde_json::json!({"key":"a"})).unwrap());
        assert_eq!(out["state"]["candidates"][0]["text"], "後");
        drop(host);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reverse_warmup_rejects_stale_generation_and_does_not_replace_a_ready_table() {
        let _serial = ROUTE_TEST_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
        let (root, mut host) = latency_fixture("reverse-warm");
        let path = host.data_dir.join("reverse-test.txt");
        std::fs::write(&path, "后\thou\n").unwrap();
        host.engine.schema.reverse = None;
        host.engine.schema.reverse_path = Some(path.clone());
        host.engine.schema.reverse_rule = None;
        let target = ReverseWarmTarget::capture(&host).unwrap();
        let table = hufu_engine::Engine::prepare_reverse_table(&path, None).unwrap();
        bump_config_rev();
        assert!(!target.apply(&mut host, table));
        let target = ReverseWarmTarget::capture(&host).unwrap();
        let table = hufu_engine::Engine::prepare_reverse_table(&path, None).unwrap();
        host.engine.set_sentence_decoder(None); // resource-generation change
        assert!(!target.apply(&mut host, table));
        let target = ReverseWarmTarget::capture(&host).unwrap();
        let table = hufu_engine::Engine::prepare_reverse_table(&path, None).unwrap();
        assert!(target.apply(&mut host, table));
        assert!(host.engine.schema.reverse.is_some());
        assert!(host.engine.schema.reverse_path.is_none());
        assert!(ReverseWarmTarget::capture(&host).is_none());
        drop(host);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sentence_preview_releases_host_while_decoder_is_busy() {
        let _serial = ROUTE_TEST_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
        struct BlockingDecoder {
            entered: std::sync::mpsc::Sender<()>,
            release: Mutex<std::sync::mpsc::Receiver<()>>,
        }
        impl hufu_engine::SentenceDecoder for BlockingDecoder {
            fn decode_rich(&self, _: &str) -> Arc<hufu_engine::SentenceDecode> {
                self.entered.send(()).unwrap();
                self.release.lock().unwrap().recv_timeout(Duration::from_secs(3)).unwrap();
                Arc::new(hufu_engine::SentenceDecode {
                    hits: Vec::new(), truncated: false, early_hits: Vec::new(), early_truncated: false,
                })
            }
        }
        let (root, mut host) = latency_fixture("preview-lock");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        host.engine.set_sentence_decoder(Some(Arc::new(BlockingDecoder {
            entered: entered_tx, release: Mutex::new(release_rx),
        })));
        let host = Arc::new(Mutex::new(host));
        let serving = host.clone();
        let worker = std::thread::spawn(move || route(&serving, &Request {
            method: "POST".into(), path: "/api/sentence_test".into(),
            query: Default::default(), body: br#"{"raw":"abc"}"#.to_vec(),
            headers: [("host".into(), "127.0.0.1:4390".into())].into_iter().collect(),
        }));
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let available = host.try_lock().is_ok();
        release_tx.send(()).unwrap();
        assert_eq!(worker.join().unwrap().status, 200);
        assert!(available, "settings preview must not block unrelated input behind Host");
        drop(host);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Real HTTP parsing, route locking, config persistence and pipe mutations;
    /// no tray, global pipe listener, keyboard injection or installed user data.
    #[test]
    fn config_cas_is_atomic_and_covers_other_writers() {
        let _serial = ROUTE_TEST_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
        let root = std::env::temp_dir().join(format!(
            "hufu-config-route-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let data = root.join("数据");
        std::fs::create_dir_all(&data).unwrap();
        for name in ["A", "B", "C"] {
            let dir = root.join("码表").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            // Large enough for the two schema-load requests to overlap.
            let mut table = String::from("#hufu-dict v1 name=test\n");
            for i in 0..8000 {
                table.push_str(&format!("a\t{name}测试{i}\n"));
            }
            std::fs::write(dir.join("main.txt"), table).unwrap();
        }
        std::fs::write(data.join("config.json"), serde_json::to_vec(&serde_json::json!({
            "schema": { "dir": "码表", "current": "A" },
            "sentence": { "enabled": false, "rerank": { "enabled": false } }
        })).unwrap()).unwrap();
        let shared = Arc::new(Mutex::new(Host::new(&data).unwrap()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let serving = shared.clone();
        std::thread::spawn(move || {
            let _ = http::serve(listener, Arc::new(move |req: &Request| route(&serving, req)));
        });

        // Ordinary saves must neither re-enter the mutex nor release it between
        // the revision check and commit: only one writer may accept a revision.
        for _ in 0..6 {
            let cfg = get_config(&addr);
            let gate = Arc::new(Barrier::new(16));
            let mut jobs = Vec::new();
            for i in 0..16 {
                let addr = addr.clone();
                let gate = gate.clone();
                let mut cfg = cfg.clone();
                cfg["sound"]["volume"] = serde_json::json!(i);
                jobs.push(std::thread::spawn(move || {
                    gate.wait();
                    call(&addr, "POST", "/api/config", &cfg).0
                }));
            }
            let statuses: Vec<_> = jobs.into_iter().map(|j| j.join().unwrap()).collect();
            assert!(statuses.iter().all(|s| *s == 200 || *s == 409), "{statuses:?}");
            assert_eq!(statuses.iter().filter(|s| **s == 200).count(), 1, "{statuses:?}");
        }

        // Both requests need lock-free schema preparation. Whichever commits
        // first invalidates the other request before it can apply its snapshot.
        let cfg = get_config(&addr);
        let gate = Arc::new(Barrier::new(2));
        let mut jobs = Vec::new();
        for name in ["B", "C"] {
            let mut cfg = cfg.clone();
            cfg["schema"]["current"] = serde_json::json!(name);
            let addr = addr.clone();
            let gate = gate.clone();
            jobs.push(std::thread::spawn(move || {
                gate.wait();
                call(&addr, "POST", "/api/config", &cfg).0
            }));
        }
        let mut statuses: Vec<_> = jobs.into_iter().map(|j| j.join().unwrap()).collect();
        statuses.sort();
        assert_eq!(statuses, vec![200, 409]);

        let stale = get_config(&addr);
        pipe::dispatch(&shared, &serde_json::json!({ "op": "sound_toggle" }), None);
        assert_eq!(call(&addr, "POST", "/api/config", &stale).0, 409, "pipe toggle invalidates HTTP snapshots");

        let stale = get_config(&addr);
        pipe::dispatch(&shared, &serde_json::json!({ "op": "set_schema", "name": "A" }), None);
        assert_eq!(call(&addr, "POST", "/api/config", &stale).0, 409, "pipe schema selection invalidates HTTP snapshots");

        let stale = get_config(&addr);
        let mut pipe_cfg = stale.clone();
        pipe_cfg["sound"]["volume"] = serde_json::json!(55);
        let result = pipe::dispatch(&shared, &serde_json::json!({ "op": "config_set", "config": pipe_cfg }), None);
        assert_eq!(result["ok"], true);
        assert_eq!(call(&addr, "POST", "/api/config", &stale).0, 409, "apply_config writers invalidate HTTP snapshots");

        let stale = get_config(&addr);
        assert_eq!(call(&addr, "POST", "/api/skin/select", &serde_json::json!({
            "id": "hufu-default", "kind": "json"
        })).0, 200);
        assert_eq!(call(&addr, "POST", "/api/config", &stale).0, 409, "skin selection invalidates HTTP snapshots");

        let cfg = get_config(&addr);
        assert_eq!(cfg["schema"]["current"], "A");
        assert_eq!(cfg["sound"]["volume"], 55);
        assert_eq!(cfg["appearance"]["skin"], "hufu-default");
        assert!(std::fs::read(data.join("config.json")).is_ok());
        // root is freshly generated directly under temp_dir, never a user path.
        let _ = std::fs::remove_dir_all(&root);
    }

    fn key(addr: &str, name: &str) -> serde_json::Value {
        let (status, result) = call(addr, "POST", "/api/key", &serde_json::json!({"key": name}));
        assert_eq!(status, 200, "key {name}: {result}");
        result
    }

    fn assert_chinese_commit(result: &serde_json::Value, expected: &str) {
        assert_eq!(result["outcome"]["consumed"], true, "{result}");
        assert_eq!(result["outcome"]["commit"].as_str(), Some(expected), "{result}");
        assert!(expected.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch)));
    }

    /// Protocol integration, including explicit Chinese commits. This exercises
    /// HTTP -> Host -> engine -> response, not TSF composition or GUI rendering.
    #[test]
    fn chinese_input_editing_mapping_and_bad_schema_http_roundtrip() {
        let _serial = ROUTE_TEST_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
        let root = std::env::temp_dir().join(format!(
            "hufu-input-route-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let data = root.join("数据");
        let schema = root.join("码表").join("Test");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&schema).unwrap();
        std::fs::write(schema.join("main.txt"),
            "#hufu-dict v1 name=Test\na\t中\na\t国\na\t文\na\t字\nab\t你好\nb\t测试\nc\t流畅\n"
        ).unwrap();
        std::fs::write(data.join("config.json"), serde_json::to_vec(&serde_json::json!({
            "schema": { "dir": "码表", "current": "Test" },
            "input": { "auto_push": false, "auto_select_unique": false },
            "candidates": { "page_size": 2 },
            "sentence": { "enabled": false, "rerank": { "enabled": false } }
        })).unwrap()).unwrap();
        let shared = Arc::new(Mutex::new(Host::new(&data).unwrap()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let serving = shared.clone();
        std::thread::spawn(move || {
            let _ = http::serve(listener, Arc::new(move |req: &Request| route(&serving, req)));
        });

        let a = key(&addr, "a");
        assert_eq!(a["state"]["raw"], "a");
        assert_eq!(a["state"]["candidates"][0]["text"], "中");
        assert_chinese_commit(&key(&addr, "space"), "中");

        key(&addr, "a");
        assert_chinese_commit(&key(&addr, "2"), "国");

        key(&addr, "a");
        let page = key(&addr, "pagedown");
        assert_eq!(page["state"]["page"], 1);
        assert_eq!(page["state"]["candidates"][0]["text"], "文");
        assert_chinese_commit(&key(&addr, "2"), "字");

        key(&addr, "a");
        assert_eq!(key(&addr, "b")["state"]["raw"], "ab");
        assert_eq!(key(&addr, "backspace")["state"]["raw"], "a");
        assert_eq!(key(&addr, "backspace")["state"]["raw"], "");
        key(&addr, "b");
        assert_chinese_commit(&key(&addr, "space"), "测试");

        assert_eq!(key(&addr, "shift")["state"]["chinese"], false);
        let english = key(&addr, "a");
        assert_eq!(english["outcome"]["consumed"], false);
        assert!(english["outcome"]["commit"].is_null());
        assert_eq!(english["state"]["raw"], "");
        assert_eq!(key(&addr, "shift")["state"]["chinese"], true);
        key(&addr, "a");
        assert_chinese_commit(&key(&addr, "space"), "中");

        let mut cfg = get_config(&addr);
        cfg["keymap"]["map"]["f8"] = serde_json::json!("select2");
        assert_eq!(call(&addr, "POST", "/api/config", &cfg).0, 200);
        key(&addr, "a");
        assert_chinese_commit(&key(&addr, "f8"), "国");
        let mut cfg = get_config(&addr);
        cfg["keymap"]["map"].as_object_mut().unwrap().remove("f8");
        assert_eq!(call(&addr, "POST", "/api/config", &cfg).0, 200);
        assert!(get_config(&addr)["keymap"]["map"].get("f8").is_none());
        key(&addr, "a");
        let unbound = key(&addr, "f8");
        assert_eq!(unbound["outcome"]["consumed"], false);
        assert!(unbound["outcome"]["commit"].is_null());
        assert_eq!(unbound["state"]["raw"], "a");
        assert_chinese_commit(&key(&addr, "space"), "中");

        let before = get_config(&addr);
        let bytes = std::fs::read(data.join("config.json")).unwrap();
        let mut invalid = before.clone();
        invalid["schema"]["current"] = serde_json::json!("missing-schema");
        let (status, error) = call(&addr, "POST", "/api/config", &invalid);
        assert_eq!(status, 500, "{error}");
        assert_eq!(get_config(&addr), before, "failed load must not change config or revision");
        assert_eq!(std::fs::read(data.join("config.json")).unwrap(), bytes, "failed load must not touch the persisted config");
        key(&addr, "c");
        assert_chinese_commit(&key(&addr, "space"), "流畅");
        // Freshly generated fixture directly under temp_dir; no installed data.
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn schema_watcher_rejects_stale_preloads_without_clearing_new_input() {
        let _serial = ROUTE_TEST_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
        let root = std::env::temp_dir().join(format!(
            "hufu-schema-watch-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let data = root.join("数据");
        std::fs::create_dir_all(&data).unwrap();
        for (dir, name, text) in [("码表", "A", "旧甲"), ("码表", "B", "乙"), ("新码表", "A", "新甲"), ("新码表", "B", "新乙")] {
            let schema = root.join(dir).join(name);
            std::fs::create_dir_all(&schema).unwrap();
            std::fs::write(schema.join("main.txt"), format!("#hufu-dict v1 name={name}\na\t{text}\n")).unwrap();
        }
        std::fs::write(data.join("config.json"), serde_json::to_vec(&serde_json::json!({
            "schema": { "dir": "码表", "current": "A" },
            "input": { "auto_push": false, "auto_select_unique": false },
            "sentence": { "enabled": false, "rerank": { "enabled": false } }
        })).unwrap()).unwrap();
        let mut host = Host::new(&data).unwrap();
        let preload = |host: &Host| {
            let target = SchemaWatchTarget::capture(host);
            let schema = hufu_engine::Engine::prepare_schema_for(
                &target.data_dir, &target.config, &target.current,
            ).unwrap();
            (target, schema)
        };

        // Deterministic scheduling of the former race: watch A -> preload A ->
        // user commits B -> old watch applies. B and its in-progress input win.
        let (target, loaded) = preload(&host);
        let mut cfg = host.engine.config.clone();
        cfg.schema.current = "B".into();
        host.apply_config(cfg, None).unwrap();
        host.session.raw = "a".into();
        let persisted = std::fs::read(&host.config_path).unwrap();
        assert!(!apply_schema_watch_reload(&mut host, &target, loaded).unwrap());
        assert_eq!(host.engine.config.schema.current, "B");
        assert_eq!(host.engine.schema.dir, root.join("码表/B"));
        assert_eq!(host.session.raw, "a");
        assert_eq!(std::fs::read(&host.config_path).unwrap(), persisted);

        let mut cfg = host.engine.config.clone();
        cfg.schema.current = "A".into();
        host.apply_config(cfg, None).unwrap();
        let (target, loaded) = preload(&host);
        for name in ["B", "A"] {
            let mut cfg = host.engine.config.clone();
            cfg.schema.current = name.into();
            host.apply_config(cfg, None).unwrap();
        }
        host.session.raw = "a".into();
        assert!(!apply_schema_watch_reload(&mut host, &target, loaded).unwrap(), "A -> B -> A invalidates the old generation");
        assert_eq!(host.session.raw, "a");

        let (target, loaded) = preload(&host);
        let mut cfg = host.engine.config.clone();
        cfg.schema.dir = "新码表".into();
        host.apply_config(cfg, None).unwrap();
        host.session.raw = "a".into();
        assert!(!apply_schema_watch_reload(&mut host, &target, loaded).unwrap(), "same name in another directory is a different schema");
        assert_eq!(host.engine.schema.dir, root.join("新码表/A"));
        assert_eq!(host.session.raw, "a");

        let (target, loaded) = preload(&host);
        let mut cfg = host.engine.config.clone();
        cfg.sound.volume = 37;
        host.apply_config(cfg, None).unwrap();
        host.session.raw = "a".into();
        assert!(!apply_schema_watch_reload(&mut host, &target, loaded).unwrap(), "a newer config save also invalidates preloading");
        assert_eq!(host.engine.config.sound.volume, 37);
        assert_eq!(host.session.raw, "a");

        // Ctrl+M only starts a background load. Until the next key applies it,
        // current/revision still match A; reload must not take that pending B.
        let mut cfg = host.engine.config.clone();
        cfg.schema.recent_pair = Some(("A".into(), "B".into()));
        host.apply_config(cfg, None).unwrap();
        let (target, loaded) = preload(&host);
        host.process_key(parse_key(&serde_json::json!({"key": "m", "modifiers": {"ctrl": true}})).unwrap());
        assert!(host.engine.schema_switch_pending());
        assert_eq!(host.engine.config.schema.current, "A");
        assert_eq!(config_rev(), target.config_rev);
        assert!(!apply_schema_watch_reload(&mut host, &target, loaded).unwrap());
        assert!(host.engine.schema_switch_pending(), "watcher must not cancel the user's in-flight switch");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while host.engine.schema_switch_pending() && std::time::Instant::now() < deadline {
            host.process_key(parse_key(&serde_json::json!({"key": "f12"})).unwrap());
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!host.engine.schema_switch_pending());
        assert_eq!(host.engine.config.schema.current, "B");
        assert_eq!(host.engine.schema.dir, root.join("新码表/B"));
        let mut cfg = host.engine.config.clone();
        cfg.schema.current = "A".into();
        host.apply_config(cfg, None).unwrap();

        // The current unchanged target still reloads and replaces the actual
        // dictionary, rather than disabling automatic reload to avoid races.
        let target = SchemaWatchTarget::capture(&host);
        std::fs::write(target.dir.join("main.txt"), "#hufu-dict v1 name=A\na\t重载成功\n").unwrap();
        let loaded = hufu_engine::Engine::prepare_schema_for(&target.data_dir, &target.config, &target.current).unwrap();
        let (stale_target, stale_loaded) = preload(&host);
        assert!(apply_schema_watch_reload(&mut host, &target, loaded).unwrap());
        assert_eq!(host.session.raw, "");
        host.session.raw = "a".into();
        assert!(!apply_schema_watch_reload(&mut host, &stale_target, stale_loaded).unwrap(),
            "a same-name reload invalidates older prepared resources even without a config save");
        assert_eq!(host.session.raw, "a");
        host.session.clear();
        host.process_key(parse_key(&serde_json::json!({"key": "a"})).unwrap());
        assert_chinese_commit(&host.process_key(parse_key(&serde_json::json!({"key": "space"})).unwrap()), "重载成功");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn explicit_schema_preloads_reject_newer_state_and_wrong_dictionary() {
        let _serial = ROUTE_TEST_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
        let root = std::env::temp_dir().join(format!(
            "hufu-schema-select-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let data = root.join("数据");
        std::fs::create_dir_all(&data).unwrap();
        for name in ["A", "B", "C"] {
            let dir = root.join("码表").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("main.txt"), format!("#hufu-dict v1 name={name}\na\t{name}词\n")).unwrap();
        }
        std::fs::write(data.join("config.json"), serde_json::to_vec(&serde_json::json!({
            "schema": { "dir": "码表", "current": "A" },
            "input": { "auto_push": false, "auto_select_unique": false },
            "sentence": { "enabled": false, "rerank": { "enabled": false } }
        })).unwrap()).unwrap();
        let mut host = Host::new(&data).unwrap();
        let prepare = |host: &Host, name: &str| {
            let target = SchemaWatchTarget::capture(host);
            let loaded = hufu_engine::Engine::prepare_schema_for(&target.data_dir, &target.config, name).unwrap();
            (target, loaded)
        };
        // HTTP and pipe now share this commit boundary. Reproduce the old race
        // deterministically: prepare B, another operation commits C, then B ends.
        let (target, loaded) = prepare(&host, "B");
        let mut cfg = host.engine.config.clone();
        cfg.schema.current = "C".into();
        host.apply_config(cfg, None).unwrap();
        host.session.raw = "a".into();
        let persisted = std::fs::read(&host.config_path).unwrap();
        let rev = config_rev();
        assert!(!apply_preloaded_schema(&mut host, &target, "B", loaded).unwrap());
        assert_eq!(host.engine.config.schema.current, "C");
        assert_eq!(host.session.raw, "a");
        assert_eq!(config_rev(), rev);
        assert_eq!(std::fs::read(&host.config_path).unwrap(), persisted);

        let (target, wrong) = prepare(&host, "A");
        assert!(!apply_preloaded_schema(&mut host, &target, "B", wrong).unwrap());
        assert_eq!(host.session.raw, "a", "wrong prepared dictionary cannot clear input");
        let (target, fresh) = prepare(&host, "B");
        assert!(apply_preloaded_schema(&mut host, &target, "B", fresh).unwrap());
        assert_eq!(host.engine.config.schema.current, "B");
        assert!(host.session.raw.is_empty());
        host.process_key(parse_key(&serde_json::json!({"key": "a"})).unwrap());
        assert_chinese_commit(&host.process_key(parse_key(&serde_json::json!({"key": "space"})).unwrap()), "B词");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn schema_watcher_detects_removed_tables_and_keeps_user_log_lightweight() {
        let base = vec![
            ("main|txt".into(), 200, 1),
            ("常用符号|txt".into(), 80, 1),
            ("用户调整|txt".into(), 20, 1),
        ];
        let without_symbols = vec![base[0].clone(), base[2].clone()];
        let changed = schema_watch_changed_files(&base, &without_symbols);
        assert_eq!(changed, vec!["常用符号|txt"]);
        assert!(!changed.iter().all(|n| n == "用户调整|txt" || n == "用户词|txt"));
        let without_main = vec![base[1].clone(), base[2].clone()];
        assert_eq!(schema_watch_changed_files(&base, &without_main), vec!["main|txt"]);
        let without_user = vec![base[0].clone(), base[1].clone()];
        let changed = schema_watch_changed_files(&base, &without_user);
        assert_eq!(changed, vec!["用户调整|txt"]);
        assert!(changed.iter().all(|n| n == "用户调整|txt" || n == "用户词|txt"));
    }

}
