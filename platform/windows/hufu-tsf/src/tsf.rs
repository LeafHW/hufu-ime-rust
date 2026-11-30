//! TSF 文本服务：按键 → 管道引擎 → 组段/上屏 + 候选窗。

use crate::candwin2::CandidateWindowV2;
use crate::ipc;
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::TextServices::*;
use windows_core::*;

/// 【四十六修】candwin2 的 tick-Shared 选择器需要按句柄比对，改
/// pub(crate)（原模块私有）。
pub(crate) type SharedRef = Arc<Mutex<Shared>>;

/// 【滚轮缩放候选框】进程级 SharedRef 锚点：candwin2 的窗口过程是静态
/// 函数拿不到 TSF 实例，WM_MOUSEWHEEL 里经此重入（取 cand2 + 上帧渲染
/// 参数立即重绘，不等皮肤缓存过期）。Activate 时 Set 一次。
/// Shared 含 HWND 等裸指针（非 Send），静态存储需显式声明跨线程安全
/// ——访问全程持 Mutex，实际串行。
pub struct GShared(pub SharedRef);
unsafe impl Send for GShared {}
unsafe impl Sync for GShared {}
pub static G_SHARED: std::sync::OnceLock<GShared> = std::sync::OnceLock::new();
// 【小窗线程 Shared 登记·二十六修】G_SHARED 只留首激活（主线程）锚
// 不漂移（刻意设计）——但小窗线程 TIP 自建实例的 Shared 因此进不了
// G_SHARED：词框渲染写的是自己的 Shared（B），而动画 tick
// （fade_tick_shared TL 分支）读 G_SHARED（A）→ last_show 永远读不
// 到 → 动画 armed 后一步不跑（实锤：写last g=1f4e2088ff8 读
// tick g=1f4cce3b378 两个实例）。小窗线程 Activate set 失败时把
// 自己的 Shared 登记线程局部，TL tick 优先取它。
thread_local! {
    static TL_SHARED: std::cell::RefCell<Option<SharedRef>> =
        const { std::cell::RefCell::new(None) };
}
/// 小窗线程的 Shared（渲染点登记；主线程/未登记返回 None）。
pub fn tl_shared() -> Option<SharedRef> {
    TL_SHARED.with(|s| s.borrow().clone())
}
/// 【全键盘按键映射 2026-11】VK 路由白名单查询：键名是否被用户映射
/// （当前 TSF 实例的 keymap 快照）。vk_to_name 的条件路由
/// 用（home/end/delete/F 区）——映射过才递引擎，未映射 None=直通。
/// 【左右 Shift 分开 2026-11】shift 查精确名（shiftleft/shiftright）
/// 外加通用名 "shift" 兜底（老配置两侧同效）。
fn keymap_has(shared: &SharedRef, name: &str) -> bool {
    // G_SHARED 永久保留首激活实例，后续标签/词框实例的映射已在自己的
    // Shared 更新，不能再用首实例的旧映射决定是否放行功能键。
    let g = shared.lock().unwrap_or_else(|e| e.into_inner());
    g.keymap.contains_key(name)
        || g.keymap_idle.contains_key(name)
        || (name == "shift"
            && (g.keymap.contains_key("shiftleft")
                || g.keymap.contains_key("shiftright")
                || g.keymap_idle.contains_key("shiftleft")
                || g.keymap_idle.contains_key("shiftright")))
}

/// 两态映射是一份配置快照：只接收完整的字符串对象，缺字段/错误响应
/// 保留上次有效配置。激活、按键和现有状态刷新共用，避免首个功能键
/// 必须先靠普通按键“喂”出映射；原始 JSON 未变时不重建 HashMap。
fn sync_keymaps(g: &mut Shared, state: &serde_json::Value) -> bool {
    if state.get("error").is_some() {
        return false;
    }
    let (Some(km_raw), Some(kmi_raw)) = (state.get("keymap"), state.get("keymap_idle"))
    else {
        return false;
    };
    let (km_changed, kmi_changed) = {
        let last = g.keymap_last_raw.lock().unwrap_or_else(|p| p.into_inner());
        (km_raw != &last.0, kmi_raw != &last.1)
    };
    let (Some(km), Some(kmi)) = (km_raw.as_object(), kmi_raw.as_object()) else {
        return false;
    };
    if !km_changed && !kmi_changed {
        g.keymap_polled_at = Some(std::time::Instant::now());
        return false;
    }
    if !km.values().chain(kmi.values()).all(serde_json::Value::is_string) {
        return false;
    }
    let parse = |o: &serde_json::Map<String, serde_json::Value>| {
        o.iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
            .collect::<std::collections::HashMap<String, String>>()
    };
    if km_changed {
        g.keymap = parse(km);
        trace(&format!("keymap 同步: {} 项", g.keymap.len()));
    }
    if kmi_changed {
        g.keymap_idle = parse(kmi);
        trace(&format!("keymap_idle 同步: {} 项", g.keymap_idle.len()));
    }
    let mut last = g.keymap_last_raw.lock().unwrap_or_else(|p| p.into_inner());
    if km_changed {
        last.0 = km_raw.clone();
    }
    if kmi_changed {
        last.1 = kmi_raw.clone();
    }
    drop(last);
    g.keymap_polled_at = Some(std::time::Instant::now());
    true
}

/// 复用已有 poll timer 的空闲配置刷新。先记尝试时刻，再发请求，失败
/// 也等满 5s；只更新所属 Shared 的映射，不发布候选投影、不重绘 UI。
fn refresh_idle_keymaps(shared: &SharedRef) {
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        if !keymap_poll_due(&mut g, std::time::Instant::now()) {
            return;
        }
    }
    if let Some(resp) = ipc::call(&serde_json::json!({"op": "state"})) {
        if let Some(state) = resp.get("state") {
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            sync_keymaps(&mut g, state);
        }
    }
}

fn keymap_poll_due(g: &mut Shared, now: std::time::Instant) -> bool {
    if g.keymap_polled_at.is_some_and(|last| now.saturating_duration_since(last) < std::time::Duration::from_secs(5)) {
        return false;
    }
    g.keymap_polled_at = Some(now);
    true
}
// 【当前 update_ui 的 Shared·二十六修】update_ui 入口登记（线程局部），
// tl_cand_show 经此取「本渲染写 last_show 的那把锁」登记进 TL_SHARED。
thread_local! {
    static CUR_UPDATE_SHARED: std::cell::RefCell<Option<SharedRef>> =
        const { std::cell::RefCell::new(None) };
}
fn tl_shared_of_update() -> Option<SharedRef> {
    CUR_UPDATE_SHARED.with(|s| s.borrow().clone())
}

// 【重入死锁防护 2026-09-09】DoEditSession 全程持 shared 锁并跨越
// SetText/GetTextExt 等宿主回调；宿主在回调链内泵消息+焦点变化会
// 同线程再触发 OnSetFocus——其 lock(shared) 重入 std::sync::Mutex
// = 死锁（WPS/多窗口切换「打不出字」多人实录）。守卫：edit session
// 期间焦点事件延迟到 session 出口回放（同线程，同套间，安全）。
thread_local! {
    static IN_EDIT_SESSION: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static DEFERRED_FOCUS: std::cell::RefCell<
        Option<(Option<ITfDocumentMgr>, Option<ITfDocumentMgr>)>,
    > = const { std::cell::RefCell::new(None) };
}
fn edit_session_enter() {
    IN_EDIT_SESSION.with(|d| d.set(d.get() + 1));
}
fn edit_session_exit() {
    IN_EDIT_SESSION.with(|d| d.set(d.get() - 1));
}
fn in_edit_session() -> bool {
    IN_EDIT_SESSION.with(|d| d.get() > 0)
}
fn take_deferred_focus() -> Option<(Option<ITfDocumentMgr>, Option<ITfDocumentMgr>)> {
    DEFERRED_FOCUS.with(|d| d.borrow_mut().take())
}

// 【线程局部 TSF 态 2026-09-12】加词/加权小窗线程独立 TSF 化后，
// ThreadMgr 与 client_id 必须 per-thread（进程级共享会把主文档会话
// 的锚错换到小窗线程：GetFocus 拿错文档、RequestEditSession 用错
// tid）。每线程 Activate 写自己的；Shared 里保留首激活（主线程）
// 的值作兼容兜底（旧路径/无 thread_local 场景）。
thread_local! {
    static THREAD_TM: std::cell::RefCell<Option<ITfThreadMgr>> =
        const { std::cell::RefCell::new(None) };
    static THREAD_TID: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}
/// 当前线程的 ThreadMgr（无则 None）。
pub fn thread_tm() -> Option<ITfThreadMgr> {
    THREAD_TM.with(|t| t.borrow().clone())
}
/// 当前线程的 TSF client id（无则 0）。
pub fn thread_tid() -> u32 {
    THREAD_TID.with(|t| t.get())
}
/// 设置当前线程的 ThreadMgr（小窗线程显式 TSF 化用；Activate 也会写）。
pub fn set_thread_tm(tm: ITfThreadMgr, tid: u32) {
    THREAD_TM.with(|t| *t.borrow_mut() = Some(tm));
    THREAD_TID.with(|t| t.set(tid));
}

// 【小窗线程专属候选窗 2026-09-12 十修】加词/加权小窗线程自己 new
// 一个 CandidateWindowV2（独立 D2D 设备/上下文/窗口），渲染/隐藏全在
// 本线程——主线程的 g.cand2 跨线程绘制=未定义行为（八修实锤：候选窗
// 画出进程内存碎片「权重（留空=1000）」）。实例随线程 TLS 存活，小窗
// 销毁线程退出自动回收。标题栏方案（八/九修）用户否决（丑），此为
// 正常独立候选窗形态。
thread_local! {
    static TL_CAND2: std::cell::RefCell<Option<CandidateWindowV2>> =
        const { std::cell::RefCell::new(None) };
}
/// candwin2 动画 tick 用的线程判定（小窗线程 → tick 只管 TL 实例）。
pub fn addword_tl_thread() -> bool {
    crate::addword::in_window_thread()
}
/// TL 实例借出/归还（fade/expand tick 线程感知路径用）。
pub fn tl_cand_take() -> Option<CandidateWindowV2> {
    TL_CAND2.with(|t| t.borrow_mut().take())
}
pub fn tl_cand_put_back(c: Option<CandidateWindowV2>) {
    TL_CAND2.with(|t| *t.borrow_mut() = c);
}
/// 小窗线程的候选窗渲染（懒创建；参数与 g.cand2.show 同构）。
/// 【皮肤原样 2026-09-12 二十一修】用户实锤「皮肤跟用的不一样、显示
/// 不全、动效没有」——此前强制竖排（覆盖横排皮肤布局）+零动效（tick
/// 接不上）都是绕跨线程问题的错误妥协。现在：皮肤原样（用户横排就
/// 横排，宽度自适应公式成熟）、动效由 fade_tick_shared 的 TL 完整
/// 步进路径驱动（同款动画体验）。
fn tl_cand_show(
    cands: &[(String, String)],
    raw: &str,
    skin: &serde_json::Value,
    anchor: Option<&RECT>,
    selected: usize,
) {
    // 【Shared 同源登记·二十六修】Activate 登记不可靠（词框 sink 实例
    // 与显式激活实例不是同一个，tick 读到的 g 与渲染写 last 的 g 不同
    // ——实锤三个实例地址）。渲染点直接登记本渲染的 Shared：tick 取
    // tl_shared 永远与最近一次写 last_show 同源。
    if let Some(sh) = tl_shared_of_update() {
        TL_SHARED.with(|s| *s.borrow_mut() = Some(sh));
    }
    TL_CAND2.with(|t| {
        let mut slot = t.borrow_mut();
        if slot.is_none() {
            *slot = CandidateWindowV2::new();
        }
        if let Some(c) = slot.as_mut() {
            // entrance_anim 已随入场长大退役，show 不再读取该字段；
            // 不为一个无消费者的注入复制整份挂件图片。
            c.show(cands, raw, skin, anchor, selected);
        }
    });
}
/// 小窗线程的候选窗隐藏。
fn tl_cand_hide() {
    TL_CAND2.with(|t| {
        if let Some(c) = t.borrow_mut().as_mut() {
            c.hide_now();
        }
    });
}

/// 线程共享状态（文本服务 / 按键接收 / 编辑会话共用）。
pub struct Shared {
    langbar: Option<crate::langbar::Registration>,
    pub thread_mgr: Option<ITfThreadMgr>,
    pub client_id: u32,
    pub composition: Option<ITfComposition>,
    /// 【T4 v3 2026-10-07】无段提交的待转正文本（两段式第一拍）。
    pub aw_pending: Option<String>,
    /// 【T4 v5 2026-10-07】推屏帧（提交+剩余编码）的尾巴——C&R 的重开
    /// 半步是重复源不能用了；尾巴段由 30ms 定时器跨泵周期后补建
    ///（RichEdit 下内联显示剩余编码）。
    pub aw_tail: Option<String>,
    /// 【六十修·熔断】Deactivate 后= true 直到下一次 Activate：期间
    /// 一切渲染入口（update_ui/轮询/焦点回放/迟到的引擎应答）一律
    /// 早退——切走后迟到的「上屏暂留帧」曾把刚藏掉的候选窗复活
    ///（trace 实锤：藏窗落地后 171ms 两次 show[入] raw=''）。
    pub ime_dead: bool,
    /// v2（DComp+Acrylic）初始化失败 → 回退 v1
    pub cand2: Option<CandidateWindowV2>,
    pub cand2_dead: bool,
    /// 【动效窗口让渡 2026-09-11】动效/展开 tick 正持有 cand2 锁外渲染
    /// ——此间 TSF 线程 is_none() 不许新建第二窗（否则双窗同屏=延伸
    /// 部分重叠感），组段收尾 take() 落空时挂 pending_cand_hide 由
    /// tick 放回时代为隐藏（否则旧窗漏藏=残留阴影，概率性时序 bug）。
    pub cand2_busy: bool,
    pub pending_cand_hide: bool,
    /// 【T3-f 2026-11-07·防回归修复(10-reg P1)】上一拍 state.keymap/
    /// keymap_idle 原始 JSON（**每实例**字段，未收到有效快照时为 Null）。原实现
    /// 是进程级 static × g.keymap 每实例 Shared——同进程 TSF 重激活/
    /// 第二输入线程的新实例首帧与进程缓存全等→跳过重建→该实例
    /// keymap 恒空表（自定义 keymap 的 F 区键/空态预判静默失效）。
    pub keymap_last_raw: std::sync::Mutex<(serde_json::Value, serde_json::Value)>,
    /// 空闲配置刷新最近一次尝试/有效快照；失败也在现有 poll 内节流。
    keymap_polled_at: Option<std::time::Instant>,
    /// v3（普通分层窗，打包宿主 SearchHost/UWP 专用——DComp 直通窗
    /// 被 DWM cloak，普通分层窗考古验证在 UWP 可见可跟光标）
    /// 沉浸式宿主（自绘窗被 DWM cloaked）→ 双通道候选：
    /// A. TSF UIElement——BeginUIElement pbShow=TRUE 即宿主愿意代画
    ///    （微软拼音同款，宿主=SearchHost 的搜索框场景）；
    /// B. server 代画——宿主拒绝时由 hufu-server 进程开窗（普通桌面
    ///    进程不受容器隐身限制；沉浸层之下仍可能被压，保底通道）。
    pub cand_ui: Option<windows::Win32::UI::TextServices::ITfCandidateListUIElement>,
    pub cand_ui_id: u32,
    pub cand_ui_active: bool,
    /// true=宿主经 UIElement 画；false=server 代画
    pub cand_ui_host_draws: bool,
    pub skin: std::sync::Arc<serde_json::Value>,
    /// 会话结束后重新拉皮肤
    pub skin_stale: bool,
    /// 【焦点代际 2026-09-09】每次 OnSetFocus（真实焦点变化）+1——
    /// 在途编辑会话执行时比对，不符即丢弃（详见 EditSession.epoch）。
    pub focus_epoch: u64,
    /// 皮肤上次拉取时刻（2.5s 自动过期：打字中改皮肤也能热生效）
    pub skin_loaded_at: std::time::Instant,
    /// 【皮肤指纹 2026-11】上次完整拉取的服务端内容指纹（文件 mtime/
    /// 长度+注入字段）。2.5s 例行重拉带上 have_fp——命中 same 则微载
    /// 荷续期，挂件大图皮肤（JSON 可达 11MB）不再每 2.5s 在打字线程
    /// 全量解析+note_skin 重哈希（QQ 抖动放大器，违「首键要快」）。
    pub skin_fp: String,
    /// 【皮肤版本 2026-09-08】server 每次保存皮肤 +1；poll 比对不一致
    /// 即强制重拉（绕 2.5s 缓存）——设置页连续调参时实机预览即时
    /// 生效（用户实测「反应慢」根因：连续拖动内缓存未过期，弹的
    /// 还是旧参数窗）。
    pub skin_ver_last: u64,
    /// 只在成功完整拉取/指纹续期后更新；失败不得把旧快照当成新版本。
    skin_ver_loaded: Option<u64>,
    skin_schema_loaded: String,
    skin_failed_at: Option<std::time::Instant>,
    /// 皮肤刚重拉、待按新皮肤重绘一次（poll 消费即清——签名未变
    /// 时的预览刷新通道；绝非常驻标志，防每 40ms 白绘）。
    pub skin_repaint: bool,
    /// 【皮肤去重推送 2026-09-11】server 代画通道已推送过的皮肤版本
    ///（u64::MAX=从未/失效→下次必带 skin）。旧实现每帧 clone 整份
    /// 皮肤 JSON 随管道全量推送（沉浸宿主逐键帧，KB 级浪费）；现仅
    /// 换肤/首推/推送失败重推时携带，server 端缓存上帧皮肤。
    pub srv_skin_ver_pushed: u64,
    /// 【方案变更兜底 2026-09-11】poll 见过的当前方案名——server state
    /// 常带 current_schema，比对变化即置皮肤失效（entrance_anim 等
    /// 方案相关字段即时跟随；覆盖设置页/langbar 等非键路径切方案）。
    pub last_schema_seen: String,
    /// 【Shift 上屏立即收窗 2026-09-16】切英文上屏编码（fire 分支带
    /// commit）时置位；update_ui 空帧分支消费——走 hide_now（真隐
    /// 藏，无 1s hold 无退场动效）。用户拍板：Shift 上屏=会话终了，
    /// 候选窗立马消失。
    pub shift_now_hide: bool,
    /// 【焦点风暴去抖 2026-09-08】上次「无组段」OnSetFocus 处理时刻——
    /// QQ 类宿主 40ms 内连发 8 次焦点事件（trace 实锤），无组段时重复
    /// 处理全是空操作（spawn+管道+锁白白与打字路径竞争），200ms 去抖。
    pub focus_idle_at: Option<std::time::Instant>,
    /// 【反查退格 2026-09-11】引擎处于反查/命令模式但无组段（仅 aux
    /// 提示态）：退格=退出模式（引擎 consumed）。TestDown 须据此声明
    /// 吞键——否则宿主直接吃掉退格删前字、反查态悬空（WPS 实测）。
    /// update_ui 按引擎 state 每帧刷新；焦点切换清零。
    pub aux_active: bool,
    /// 【打字期 poll 静默 2026-09-08】最近一次按键时刻——poll_tick 在
    /// 500ms 活跃窗口内直接跳过（键路径自会刷新 UI；poll 在打字中
    /// 只有抢管道/抢锁的副作用）。对齐虎爪「打字时零后台」行为。
    pub last_key_at: Option<std::time::Instant>,
    /// 候选延时显示（candidates.delay_show_ms）：raw 变更后该毫秒内抑制候选窗（防闪烁）
    pub delay_show_ms: u32,
    /// 上次 raw（变化检测）
    pub raw_last: String,
    /// raw 最近一次变化时刻
    pub raw_changed_at: Option<std::time::Instant>,
    /// 【二十一修·孤儿组段兜底】server 侧 raw 连续为空的起始时刻
    ///（非空即清 None）。DLL 的 raw_last 是本地缓存——server 组段被
    /// 外部清掉/空帧丢失时它成孤儿，把「有编码不消失」的收窗拦截
    /// 变成永久显示（30ms 快打竞态实锤：候选永存）。双源判定：
    /// server 也空超 800ms = 孤儿，解除保护照常收窗。
    pub srv_raw_empty_since: Option<std::time::Instant>,
    /// 插入点（屏幕坐标，GetTextExt 实测）
    pub caret: Option<RECT>,
    /// 缓存引擎态：中文模式 / 编码中（TestKeyDown 本地预判用，免双发引擎）
    pub chinese: bool,
    pub composing: bool,
    /// 【Ctrl+M/Space 预判门控 2026-11】config.general 两开关的服务端
    /// 镜像（update_ui 从 state 同步，键/poll 响应都经此）：TestDown
    /// 对 Ctrl+M（switch_recent_schema）/Ctrl+Space（ctrl_space_switch）
    /// 的预吞以开关为准——未启用不预吞，信任 TestDown 的宿主（CUAS）
    /// 不再丢应用快捷键（用户实锤「别的软件 Ctrl+M 用不了」）。
    pub switch_recent_schema: bool,
    pub ctrl_space_switch: bool,
    /// Shift 单击判定：keydown 置位；期间任何其他键 keydown 视为组合
    /// （打大写/快捷键）清除；keyup 时仍置位才发给 server 切换中英。
    pub shift_pending: bool,
    /// 【左右 Shift 分开 2026-11】pending 时刻探测的物理侧别键名
    ///（"shiftleft"/"shiftright"；探测不到=通用 "shift"）。TestUp
    /// 派发用——此时键已抬起 GetKeyState 读不到，靠 TestDown 记的
    /// 这份。引擎查表精确名→通用名兜底，"shift" 恒有效。
    pub shift_pending_side: &'static str,
    /// 【Ctrl/Alt+Shift 抬序布防 2026-10-07】Shift 落下时 Ctrl/Alt/Win
    /// 仍按住（系统切输入法手势 Ctrl+Shift/Alt+Shift：Ctrl 先落 → 切到
    /// 虎符 → Ctrl 先抬（其 keyup 直通不清 pending）→ Shift 后抬被当
    /// 「单击 Shift」误切中英——用户实录「Ctrl+Shift 切过来是英文态」）。
    /// 布防后该 Shift 的 up 不触发单击切换；每次 Shift down 重估（不
    /// |=，陈旧布防不残留）。反序（Shift↓ 之后才 Ctrl↓）由「其他键
    /// down 清 pending」既有防线天然覆盖。游戏路径同款（GAME_SHIFT_
    /// CHORD 线程局部）。
    pub shift_chord_armed: bool,
    /// 【Shift 状态跟踪 2026-09-06】TestDown/KeyDown 见 0x10 置 true、
    /// keyup 置 false。32 位应用 KeyDown 时刻 GetKeyState(VK_SHIFT)
    /// 偶发读不到按下（Shift+6 出不了 ……——引擎收到 shift=false 数字
    /// 被当选重），vk_to_name 判 shift 用「GetKeyState<0 || 本位」双保险。
    pub shift_down: bool,
    /// 候选窗首帧抑制后的补显标记：poll 轮询看到本位且 raw 非空时
    /// 无条件刷新（布局稳定后以正确位置显示，消除首帧错位跳变）。
    pub suppress_pending: bool,
    /// 【三十修·抑制保险丝】组段首帧抑制（无锚/WPS 收敛）的起始时刻：
    /// 超过 500ms 强制放行（用现有锚链尽力显示）——原稳定判据与熔断
    /// 都以 g.caret.is_some() 为闸，GetTextExt 持续失败的宿主=永不显
    /// 示（探针 NO-SHOW 实锤的代码洞）。正常显示/断段即清。
    pub suppress_since: Option<std::time::Instant>,
    /// 【三十修·迟到首显免滑】首帧因无锚/WPS 收敛被抑制过（等了一轮
    /// 35ms+ 才显示）的首显：不再播入场滑——等待已经吃掉「入场」的
    /// 心理时段，迟到后再滑 75ms=145ms 拖尾（用户实锤「划动明显卡」
    /// 的组成）。直接落位一次出现。正常首显（帧 1 锚就位）照滑。
    pub entered_late: bool,
    /// 【三十修·WPS 伪首段】本进程内是否已成功显示过候选。三十三修焦点
    /// 重置清 sticky 后，切焦回来的首个组段被当「进程首段」吃 100ms
    /// 固定等待（真防御目标=进程第一次在 WPS 打字的旧布局期）——
    /// 用本旗区分真首段（等 100ms）与切焦伪首段（锚在即显，记事本
    /// 同语义）。跨焦点保留（进程生命周期）。
    pub cand_shown_in_proc: bool,
    /// 【三十四修·段间键宽自校准】单 CJK 字上屏待采样旗：Op::Commit
    /// 置位，下一段首键锚点与上段 sticky 落点作差=真实全角字宽，半之
    /// 校准 caret_est_unit_w（修 WPS/QQ 兜底 0.41×行高低估 40%）。一次性
    /// 消费；焦点切换即清（跨窗无效配对）。
    pub commit_cjk1: bool,
    /// 【WPS caret 收敛 2026-09-07】WPS 族（et 表格实测）组段首显前
    /// 做插入点收敛检测：每轮记录 GetTextExt rect，连续两轮相同视为
    /// 布局稳定才首显；上限 300ms 兜底强制显示。此前固定 35ms 补显
    /// 远不够表格布局刷新（首键抑制了，第二键 raw=2 直接以陈旧
    /// caret 显示 → 依旧跳）。
    pub wps_caret_prev: Option<RECT>,
    pub wps_settle_start: Option<std::time::Instant>,
    // 【特效退役 2026-09-22】原 fx_*(落印学习引擎/像素链/字体探测/
    // 手调系数)全组字段删除——commitfx.rs 已整模块移除,git 可回溯。
    /// 本组段候选窗是否已完成首显（raw 变空时重置）——WPS 收敛检测
    /// 只管首显，首显后正常跟随。
    pub cand_shown_this_segment: bool,
    /// 【三十九次修正】上一帧的表格编辑框位（EXCEL6）：ed6_prev 只在
    /// 有值时更新（保留「本会话见过编辑框」语义）——四十次修正的
    /// cell_seg 判定依赖（表格每段同文档首段 200ms 等待）。
    pub ed6_prev: Option<RECT>,
    /// 【三十四修·死字段删除】caret_at（三十六修"click 黏性解除判据"
    /// 的计时戳）零读取已删——黏性机制改由 sticky_near/cand_shown 判定。
    /// 【失焦残留拦截 2026-09-07】OnSetFocus 后 focus op 异步清 server
    /// session，窗口期内补显 timer/轮询可能拿着失焦前的 raw（如 'd'）
    /// 在新焦点重建组段——用户实测 WPS 表格 A1 打 d 点 B2，A1/B2 双双
    /// 出现字母 d。失焦时记录 raw 快照 + 300ms 有效期：期间 update_ui/
    /// poll 见到同码 state 直接忽略（server 清后自然消失）；不同码=
    /// 用户已在新焦点开始新输入，放行。
    pub stale_raw: String,
    pub stale_raw_until: Option<std::time::Instant>,
    /// 模式键（CapsLock/Ctrl+Space）Test 阶段直发后的去重标记：
    /// 规范宿主 Test→KeyDown 成对，80ms 内同键 Down 跳过防双发。
    pub modekey_last: Option<(usize, std::time::Instant)>,
    additional_sound_gate: crate::sound::InputSoundGate,
    /// 【三十六修】模式键 down 已直发的一次性标记（vk+时刻）：对应 up
    /// 到达即吞并清空——普通宿主 up 双发防线，不限时长（按住再久不
    /// 翻回）；跟打器类宿主 down 全无、标记恒 None → TestKeyUp 放行
    /// 切中英。【八十六修】加时刻：down 已发而 up 未到期间，同键第二
    /// 个 down（TestDown+KeyDown 慢对 / 键自动重复）= 同一物理按压，
    /// 一律吞——不再依赖 80ms 窗（慢宿主成对事件可远超 80ms）。
    /// 陈旧保护：>1s 视为宿主丢 up，按新按压处理。
    pub modekey_down_seen: Option<(usize, std::time::Instant)>,
    /// 【八十六修·成对宿主 up 双发】同键最近一个 up（vk+时刻）。
    /// TestUp+KeyUp 成对宿主（Notepad3 实测 trace：TestDown 直发 →
    /// TestUp 消费 down_seen → KeyUp @+122ms 落在 80ms 窗外 → 二次
    /// 直发 = 引擎翻转两次净零：大写锁死切不回 / Ctrl+Space 切换不
    /// 动；只投一个 up 的宿主（浏览器类）无此形态——「不同软件有差
    /// 异」的根源）。同键 250ms 内第二个 up 一律吞；真实再按必先有
    /// 新 down（down_seen 路径正常放行），窗长不吞真击。
    pub modekey_up_last: Option<(usize, std::time::Instant)>,
    /// 【八十五修·Ctrl+Space 抬序无关】space+ctrl 组合已成形标记：
    /// Ctrl 按住期间 space 落下、或 Ctrl 抬起/落下时 space 仍按住 →
    /// 置位；space 抬起时消费（无论此刻 Ctrl 是否已抬）。修「Ctrl
    /// 先抬、Space 后抬切不了中英」：该序下 space up 到达时
    /// GetKeyState(VK_CONTROL) 已松，旧判定按「此刻无 Ctrl」直通，
    /// 但组合确实发生过。space 无 Ctrl 按下即清（防陈旧误触）。
    pub space_ctrl_armed: bool,
    /// 最近一次 preedit（失焦冲销用）
    pub preedit_last: String,
    /// 最近一次上屏文本（幻影选区识别用）
    pub last_commit_text: String,
    /// 【孤儿嫌疑标记 2026-10-12】只在 OnCompositionTerminated（宿主
    /// 单方面杀段）时记录被杀文本——孤儿字母只在杀段后可能残留文档；
    /// 正常上屏（组段活着走 SetText+End）绝不该清。此前孤儿清理按
    /// preedit_last 非空即清：上屏「哪个」后 preedit_last 仍持旧值，
    /// 下一键开组段时把**刚上屏的真文本**当孤儿删掉=吞字（用户实锤
    /// d; d; 后「哪个」变「哪」）。清理路径只认本标记，取用即清。
    pub orphan_suspect: Option<String>,
    /// 【三十四修·死字段删除】compose_at（Excel 保组段 80ms 时窗，六修
    /// 整体移除后只剩 3 处写入零读取）已删——现行判据是 CommitFocusRevoke
    /// 的选区验证（session 内）+ focus_revoke_kept 回传短路。
    /// 【Excel 保组段 2026-09-12】CommitFocusRevoke 在 EditSession 内
    /// 判定「选区在段内（宿主抖动）保组段」后置位——handle_set_focus
    /// 读到即整体短路（跳过 B~F 全部清理：丢组段句柄/清状态/藏窗）。
    /// 三修教训：只在 session 内保组段不够，后续清理照样杀组段。
    pub focus_revoke_kept: bool,
    /// 线程焦点事件 sink cookie（Deactivate 反注册用）
    pub tm_sink_cookie: u32,
    /// 【四十五修·切输入法收窗 2026-10-29】语言档案激活 sink cookie
    ///（ITfActiveLanguageProfileNotifySink，Deactivate 反注册用）。
    pub lang_sink_cookie: u32,
    /// 最近一次展示的候选签名（text 序 + selected；停顿期轮询比对，
    /// 异步重排换序后主动刷新候选窗）
    pub cand_sig_last: String,
    /// 【二十五修·自适应单查】连续「双查同查」帧计数——≥3 转单查
    ///（省一半宿主布局回调）；烂锚/失败清零回双查。
    pub qc_probe_steady: u32,
    /// 【Scintilla 段首宽盒抑制 2026-09-30】seg1 查询回宽盒时本帧不出
    /// 窗等布局（60ms 重查）的连击计数——组段刚建瞬间该内核一切 TSF
    /// 查询返回上次提交处的旧布局盒（玉玉玉末尾实测），suppress 至多
    /// 2 帧、第 3 帧中心化采纳（防慢打场景候选永不出）。窄盒/seg2 帧
    /// 清零。字段放 Shared（段间要复位）。
    pub seg1_wide_suppress: u32,
    /// 【QQ 首键锚滞后一拍 2026-11】seg1 selection 滞后签名命中（锚=
    /// 段起点、落后预期插入点 0.4-2.6 键宽）走 est 延续锚+60ms 重查的
    /// 连击计数——上限 4 次防打字停顿期 60ms 重查空转；标准链成功帧
    /// 清零（同 seg1_wide_suppress 生命周期）。
    pub seg1_stale_retry: u32,
    /// 【QQ 首键滞后·宿主指纹 2026-10-08】进程内首次 fire 即置位、永不
    /// 清除——「本宿主段首 selection 锚=pre-insertion（滞后一键）」的
    /// 证据。跳位/冷启动等 est 参照失效场景据此仍可前移（见跳位滞后）。
    /// 同步宿主（记事本/WPS）从未 fire，恒 false，行为不变。
    pub seg1_lag_host: bool,
    /// 【QQ 首键滞后·猜测锚贯穿 2026-10-08】(猜测锚x, 段起点x)——
    /// seg1 滞后签名命中后置位，标准链采纳点消费（见 query_caret）。
    pub seg1_stale_guess: Option<(i32, i32)>,
    /// 【上屏跟随重查】CommitAndRepreedit（自动上屏+继续组句）后置位：
    /// 懒布局宿主（跟打器类）上屏帧 GetTextExt 常返回旧行框（组段跨
    /// 软换行时候选框滞留上一行）。60ms 布局稳定后由 CARET_TIMER 强制
    /// 重查 caret 并移动候选窗到最新插入点——「每自动上屏一次就跟随，
    /// 哪怕候选里还有内容」。
    pub caret_recheck_due: bool,
    /// 【三十四修·死字段删除】caret_force（十三修"入口不拦查询"后彻底
    /// 架空：4 处置位全库零读取）已删——段内查询策略现由 est/锚源分化
    /// 显式管理。
    /// 【估算链跟随 2026-09-12 五次修正】Chromium 系（Typora/QQ）一旦
    /// 上过屏，GetTextExt 对后续组段持续失败（点击可重置、跨帧 60ms
    /// 自愈救不了持续失败）——只能以最近一次成功锚为基准推算：
    /// est_base=成功锚；est_commit_px=其后累计上屏宽度（Commit 时按
    /// 文本宽估算累加）；cur_raw_len=当前编码长。失败帧锚 =
    /// base.right + est_commit_px + raw×(行高×0.45 半角系数)。
    /// 任何成功查询自动重校（点击后首个组段必然成功）。
    pub caret_est_x: i32,
    pub caret_est_y: i32,
    pub caret_est_wrap: i32,
    pub caret_est_last_raw: i32,
    pub caret_est_line_h: i32,
    /// 【三十八修·步宽实测自适应】est 步宽旧公式 0.41×行高在 caret
    /// 矩形异常高的宿主上全错（虎魄 caret 高 140px → 57px/键，真实半
    /// 角字宽 ~7px，超 8 倍——批步进 d=6 一步飞 344px，候选乱飞）。
    /// 改为实测校准：真实帧重校时记录 (raw_len, x)，下次重校的位移/
    /// 键数=真实步宽样本，指数平滑进 unit_w；est_step 优先用 unit_w，
    /// 未校准（<=0）才退 0.41×行高。cal_raw/cal_x 为校准采样点（上
    /// 屏/断段时重置，跨段样本无意义）。
    pub caret_est_unit_w: f32,
    pub caret_est_cal_raw: i32,
    pub caret_est_cal_x: i32,
    pub seg_key_index: i32,
    pub cur_raw_len: usize,
    /// 【特化删除 2026-11·BUG8 前置实验】跟打器（虎魄/晴/pain/名单）
    /// 专属定位链已全量删除：hupo_seg_* 段模型字段、hupo_key_w 键宽
    /// 自校准、hupo_last_seg_x、hupo_line_span/dy 行宽行距真值、
    /// hupo_last_seg_y、hupo_cursor_truth 光标直跟、hupo_adopt_key 键序
    /// 基点、hupo_had_commit 句内顶屏标记。所有宿主统一走标准链：
    /// seg1 selection 优先 → 组段 END 折叠 GetTextExt → 连续性过滤 →
    /// 极端锚拦截 → est 兜底。历史实现见 git（43修→74修链，整体移除）。
    /// 【七十七修·统一重做】直通数字尾巴：只在 TestDown 空闲数字放行时
    /// 记（宿主自上屏、engine 看不到的数字），随下一空态键 digit_tail
    /// 发往 server 做「后缀补齐」（不覆盖 engine tail——递键宿主 QQ
    /// 的 engine tail 是正确的，覆盖会污染）。
    pub digit_tail: String,
    /// 七十七修：TestDown 数字去重（同 vk 20ms 窗口——TestDown 可能
    /// 被宿主重复查询；auto-repeat 33ms 保留）。
    pub last_digit_vk: u32,
    pub last_digit_at: Option<std::time::Instant>,
    /// 七十七修：Op::DeleteBack 执行结果回传（TSF 扩选成功与否），
    /// dispatch 层据此决定走 TSF 提交还是键盘层注入。
    pub delete_back_ok: bool,
    /// 【行尾检测】最近一帧 caret 逼近前台窗口右缘（软换行边界）：
    /// 下一键的引擎请求带上（提前上屏确认 2 键→1 键，组段缩短更勤，
    /// 跨行滞留窗口随之更小）。无 caret/窗口查询失败时保持 false。
    pub line_end: bool,
    /// 【四十一修·键路由上下文】最近键会话的 ctx（WPS 多标签 GetFocus
    /// 摇摆，poll 补显用它而不是 GetFocus）。切窗/切标签清除——新键
    /// 会话到来时在 DoEditSession 重新记录。
    pub last_key_ctx: Option<ITfContext>,
    /// 【滚轮缩放候选框】最近一次 show 的渲染参数（候选/编码/选中）：
    /// WM_MOUSEWHEEL 改字号后用它立即重绘（无键事件触发 update_ui）。
    /// 【流畅度二批 2026-11-07】Arc 化：动画 tick（5-20ms 周期）取此值
    /// 的 clone 从深拷贝（候选列表逐字 String）变引用计数克隆。
    pub last_show: Option<
        std::sync::Arc<(Vec<(String, String)>, String, usize)>>,
    /// 【选重闪帧 2026-10-09】数字选重键上屏标记（页内下标）：引擎纯选
    /// 重路径在 state 里自带闪帧；锁+提前上屏路径（uru+3=指了指）state
    /// 为空——update_ui 用 last_show 候选 + 此下标自建闪帧（高亮滑到
    /// 第 N 项再暂留收场）。
    pub rank_flash: Option<usize>,
    /// 【按住Ctrl调频 2026-11】模态逻辑态（渲染态在窗口 freq view）：
    /// freq_active=按住 Ctrl 已入模态；freq_delete=+Shift 删词子模式；
    /// freq_pick/freq_pick_text=拾起的页内下标与词（第二次数字=对调）。
    /// 进入=Ctrl KeyDown/TestKeyDown（无 Shift/Alt/Win + 候选在窗）；
    /// 退出=Ctrl KeyUp（铁律：按住进入，松开退出）。
    pub freq_active: bool,
    pub freq_delete: bool,
    pub freq_pick: Option<usize>,
    pub freq_pick_text: String,
    /// 模态内数字 TestDown 直执行后的同 vk 去重（80ms——Test 与
    /// KeyDown 双到达防双发；auto-repeat 33ms 保留）。
    pub freq_last_digit: Option<(usize, std::time::Instant)>,
    /// 进入时刻按住组合是否**物理**按住（GetAsyncKeyState 探组合键
    /// 集）：真宿主=真 →tick 轮询兜底退出有效；跟打器类纯 Test 注入
    /// 宿主=假 → 物理轮询不可作为退出依据（交 TestUp/下一键层处理）。
    pub freq_ctrl_physical: bool,
    /// 【按住键可录 2026-11】三组合（VK 集，空=停用）+ 原始串（trace
    /// 用）：freq_key=调频模态按住键（默认 [Ctrl]）；del_key=删词模
    /// 态按住键（默认 [Ctrl,Shift]=原和弦行为，与 freq_key 独立、同
    /// 按时删词优先）；export_key=导出码表快捷键（默认空=关，命中即
    /// 管道 export_schema——与托盘「导出码表」同路径）。update_ui 同
    /// 帧解析 state 三串缓存。进入=组合成员按下且其余成员皆按（完整
    /// 即入）；成员抬起=重估（两组合都散了才退出，删词优先维持）。
    /// 裸修饰键（Ctrl/Alt/Shift/Caps）可录——按住语义的天然载体。
    pub freq_key: Vec<usize>,
    pub del_key: Vec<usize>,
    pub export_key: Vec<usize>,
    pub freq_key_raw: String,
    pub del_key_raw: String,
    pub export_key_raw: String,
    /// export_key 命中后的同组合去重（Test+KeyDown 双到达防双发）。
    pub export_last: Option<(usize, std::time::Instant)>,
    /// 【Esc 双行为 2026-11】引擎 esc_undo_ready（开关开 && 空态 &&
    /// 上屏历史非空）缓存：TestDown 空态 escape 预判 TRUE（KeyDown
    /// 才会来，撤回键才能到引擎）；不就绪时 FALSE=透传应用。state
    /// JSON 每帧同步（chinese 同源模式）。
    pub esc_undo_ready: bool,
    /// 【全键盘按键映射 2026-11】引擎 state.keymap 快照（用户键→功能）。
    /// 用途：① F 区/翻页等 VK 的路由白名单——映射过才发给引擎，未映射
    /// 保持旧版直通（升级零差异）；② TestDown 空态预判放行「空态也
    /// 生效」的功能（repeat/undo/text:*/switch）。
    pub keymap: std::collections::HashMap<String, String>,
    /// 【两态映射 2026-11】空态专用映射快照（state.keymap_idle）：
    /// TestDown 空态预判查这张表（缺省回落 keymap 同键）。
    pub keymap_idle: std::collections::HashMap<String, String>,
    // 【Alt+修改 下线 2026-10-17 用户拍板】alt_symbols/alt_always/当场执行
    // 标记等全套已删——Alt+编码与太多软件的快捷键冲突，功能放弃。
    /// 【Esc 撤回光标范围 2026-11】当前焦点是否「有光标（可编辑）」
    /// 探测结果缓存：Some(ok)=已探测（GetSelection 成功=有光标），
    /// None=未探测/已失效（焦点切换即失效）。空态 Esc 撤回预判的
    /// 第二道门：无光标（非编辑焦点）→ 不吞 Esc（正常 Esc 功能）。
    pub esc_caret_ok: Option<bool>,
    /// 【Caps 系统态补偿 2026-10-12】engine 消费 CapsLock（选重/锁大写
    /// 档）后若系统大小写锁定仍被翻转（部分宿主吞键仍翻转/键盘驱动
    /// 层翻转），合成一次 CapsLock 击键把系统态翻回 OFF，并在此窗口
    /// 内忽略自家 sink 收到的合成事件（否则补偿键又当一次用户键）。
    /// 加词编码框大写字母（用户实测 BUG②）的根治点。
    /// 【候选窗交互宽限 2026-10-12】候选窗鼠标交互（点击/右键菜单）
    /// 结束后的短宽限窗：期间到达的焦点事件若组段活着按交互连带
    /// 处理（不清组段/不藏窗）——防交互期间宿主抖出的延迟焦点事件
    /// 在鼠标离开/菜单收场后才到，绕过 is_mouse_over/cand_menu_open
    /// 守卫把活组段清掉（用户实测：点中候选框后空格/选重上屏失效）。
    pub cand_interact_until: Option<std::time::Instant>,
    /// 【交互收场自愈·挂起标记 2026-10-12】wndproc（点击/菜单收场）
    /// 只置标记；下一次 dispatch 键入口执行焦点自愈+锚点补探
    ///（cand_interact_recover_pending——wndproc 不跑 TSF 会话铁律）。
    pub cand_interact_pending: bool,
    /// 【交互后焦点自愈 2026-10-12】最近一次非空 TSF 焦点 DocumentMgr：
    /// 候选窗点击把宿主焦点抖成 NULL 时（键不再路由到 IME=上屏失效），
    /// 交互收场检测 GetFocus 失败即 SetFocus 回该文档（键路复活）。
    pub focus_doc_last: Option<ITfDocumentMgr>,
}

impl Shared {
    /// 【流畅度二批 2026-11-07】组段在身判定（composition 活跃三联，
    /// 与 caps 钩子/看门狗同口径）：SSF 动图帧钟降帧等消费——组段
    /// 在身时背景帧间隔钳 ≥66ms（≈15fps）。须持 Shared 锁调用。
    pub fn comp_alive(&self) -> bool {
        self.composition.is_some() || self.composing || !self.raw_last.is_empty()
    }

    fn new() -> Shared {
        Shared {
            langbar: None,
            thread_mgr: None,
            client_id: 0,
            composition: None,
            aw_pending: None,
            aw_tail: None,
            cand2: None,
            cand2_dead: false,
            ime_dead: false,
            cand2_busy: false,
            pending_cand_hide: false,
            keymap_last_raw: std::sync::Mutex::new((
                serde_json::Value::Null,
                serde_json::Value::Null,
            )),
            keymap_polled_at: None,
            cand_ui: None,
            cand_ui_id: 0,
            cand_ui_active: false,
            cand_ui_host_draws: false,
            skin: std::sync::Arc::new(serde_json::Value::Null),
            skin_stale: true,
            focus_epoch: 0,
            skin_loaded_at: std::time::Instant::now(), // skin=null 首拉兜底
            skin_fp: String::new(),
            skin_ver_last: 0,
            skin_ver_loaded: None,
            skin_schema_loaded: String::new(),
            skin_failed_at: None,
            skin_repaint: false,
            srv_skin_ver_pushed: u64::MAX,
            last_schema_seen: String::new(),
            shift_now_hide: false,
            focus_idle_at: None,
            last_key_at: None,
            delay_show_ms: 0,
            raw_last: String::new(),
            raw_changed_at: None,
            srv_raw_empty_since: None,
            caret: None,
            chinese: true,
            composing: false,
            // 【Ctrl+M/Space 预判门控 2026-11】默认 false=不预吞（保守
            // 方向：应用快捷键优先；首个 state 到达即校正）。
            switch_recent_schema: false,
            ctrl_space_switch: false,
            shift_pending: false,
            shift_pending_side: "shift",
            shift_chord_armed: false,
            shift_down: false,
            aux_active: false,
            suppress_pending: false,
            suppress_since: None,
            entered_late: false,
            cand_shown_in_proc: false,
            commit_cjk1: false,
            wps_caret_prev: None,
            wps_settle_start: None,
            cand_shown_this_segment: false,
            ed6_prev: None,
            stale_raw: String::new(),
            stale_raw_until: None,
            modekey_last: None,
            additional_sound_gate: crate::sound::InputSoundGate::default(),
            modekey_down_seen: None,
            modekey_up_last: None,
            space_ctrl_armed: false,
            preedit_last: String::new(),
            last_commit_text: String::new(),
            orphan_suspect: None,
            focus_revoke_kept: false,
            tm_sink_cookie: 0,
            lang_sink_cookie: 0,
            cand_sig_last: String::new(),
            qc_probe_steady: 0,
            seg1_wide_suppress: 0,
            seg1_stale_retry: 0,
            seg1_lag_host: false,
            seg1_stale_guess: None,
            caret_recheck_due: false,
            caret_est_x: 0,
            caret_est_y: 0,
            caret_est_wrap: 0,
            caret_est_last_raw: 0,
            caret_est_line_h: 0,
            caret_est_unit_w: 0.0,
            caret_est_cal_raw: 0,
            caret_est_cal_x: 0,
            seg_key_index: 0,
            digit_tail: String::new(),
            last_digit_vk: 0,
            last_digit_at: None,
            delete_back_ok: false,
            cur_raw_len: 0,
            line_end: false,
            last_key_ctx: None,
            last_show: None,
            rank_flash: None,
            freq_active: false,
            freq_delete: false,
            freq_pick: None,
            freq_pick_text: String::new(),
            freq_last_digit: None,
            freq_ctrl_physical: false,
            freq_key: vec![0x11],
            del_key: vec![0x11, 0x10],
            export_key: Vec::new(),
            freq_key_raw: "ctrl".into(),
            del_key_raw: "ctrl+shift".into(),
            export_key_raw: String::new(),
            export_last: None,
            esc_undo_ready: false,
            keymap: std::collections::HashMap::new(),
            keymap_idle: std::collections::HashMap::new(),
            esc_caret_ok: None,
            cand_interact_until: None,
            cand_interact_pending: false,
            focus_doc_last: None,
        }
    }

    fn load_skin(&mut self) {
        if !crate::skin_snapshot::skin_retry_ready(self.skin_failed_at, std::time::Instant::now()) {
            return;
        }
        // 皮肤过期四通道：①首次 ②raw 空（断段）③拉取后超 2.5s
        // ④server 皮肤版本变化（poll 比对 skin_ver，强制绕过时限——
        // 【打字中热更新】③是关键：旧逻辑只在 raw 空时置 stale，打字
        // 期间（raw 非空）改皮肤（透明度/颜色）永远用缓存——「设置页
        // 预览变了、实际候选窗不变」的病根。2.5s 自动过期让改皮肤最
        // 多 2.5 秒后下一帧生效，代价是每 2.5s 一次 ~100µs 管道往返。
        if self.skin_loaded_at.elapsed() > std::time::Duration::from_millis(2500) {
            self.skin_stale = true;
        }
        if self.skin.is_null() || self.skin_stale {
            // 【皮肤指纹 2026-11】已持有皮肤时带 have_fp——server 内容
            // 未变回 {"same":true} 微载荷：零解析零重哈希直接续期（大
            // 挂件皮肤 11MB×每 2.5s 的打字线程停顿由此消除）。首拉/
            // 变更照走全量。
            let mut req = serde_json::json!({"op": "skin"});
            if !self.skin.is_null() && !self.skin_fp.is_empty() {
                req["have_fp"] = serde_json::json!(self.skin_fp);
            }
            if let Some(v) = ipc::call(&req) {
                if v.get("same").and_then(|x| x.as_bool()).unwrap_or(false) {
                    if self.skin.is_null() {
                        self.skin_failed_at = Some(std::time::Instant::now());
                        return; // 无快照不能把畸形 same 响应当成已载入。
                    }
                    // 内容未变：皮肤/overlay/注入字段全部沿用，仅续期
                    self.skin_stale = false;
                    self.skin_loaded_at = std::time::Instant::now();
                    self.skin_ver_loaded = Some(self.skin_ver_last);
                    self.skin_schema_loaded = self.last_schema_seen.clone();
                    self.skin_failed_at = None;
                    return;
                }
                if !v.get("skin").is_some_and(serde_json::Value::is_object) {
                    self.skin_failed_at = Some(std::time::Instant::now());
                    return; // 错误/畸形响应不覆盖有效快照，也不推进已载版本。
                }
                self.delay_show_ms =
                    v.get("delay_show_ms").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                // 【贴图挂件 2026-10-02】皮肤到位 → overlay 子树变了才推进
                // 代次(2.5s 例行重拉不再触发整段 GIF 重解码)
                crate::overlaywin::note_skin(&v);
                self.skin_fp = v
                    .get("fp")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                self.skin = std::sync::Arc::new(v);
                self.skin_stale = false;
                self.skin_loaded_at = std::time::Instant::now();
                self.skin_ver_loaded = Some(self.skin_ver_last);
                self.skin_schema_loaded = self.last_schema_seen.clone();
                self.skin_failed_at = None;
            } else {
                self.skin_failed_at = Some(std::time::Instant::now());
            }
        }
    }

    /// 【皮肤版本失效 2026-09-08】poll 检测 server 皮肤版本变化：直接
    /// 强制重拉（不重置 loaded_at 的路径之外另走）——连续调参时
    /// 2.5s 时限未到也立即拿到新皮肤。
    fn load_skin_forced(&mut self) {
        self.skin_stale = true;
        self.load_skin();
    }

    /// 焦点上下文（当前文档顶层）。
    /// 【线程局部 2026-09-12】优先本线程 ThreadMgr（小窗线程的 GetFocus
    /// =词框 EDIT；主线程=主文档）；无则回落进程级（兼容旧路径）。
    fn focus_context(&self) -> Option<ITfContext> {
        let tm = thread_tm().or_else(|| self.thread_mgr.clone())?;
        let doc: ITfDocumentMgr = unsafe { tm.GetFocus().ok()? };
        unsafe { doc.GetTop().ok() }
    }
    /// 【四十一修】键路由上下文（最近一次键会话的 ctx，DoEditSession
    /// 记录）。WPS 多标签下 GetFocus 摇摆——无显式 ctx 的会话优先用
    /// 它；None（尚无键会话）回落 GetFocus。
    fn key_context(&self) -> Option<ITfContext> {
        self.last_key_ctx.clone().or_else(|| self.focus_context())
    }
}

/// 焦点上下文的视图窗（ITfContextView::GetWnd）：宿主进程自己的窗。
/// 【右键菜单 owner / 打包宿主候选窗 owner 2026-09-11】weasel 生产
/// 路线：菜单与候选窗挂在该窗下（同进程合法 owner；沉浸宿主里
/// owned 窗不进 DWM cloak 名单——「UWP 候选窗隐身」的正解）。
pub fn focus_view_hwnd() -> Option<isize> {
    // 【四十六修·多标签宿主】本线程有独立激活的 TIP（标签 2+ 线程）
    // 时优先用本线程 Shared——原恒读 G_SHARED（首线程）会把标签 2
    // 的候选窗 owner 锚到标签 1 的视图窗（错窗所属，动画/置顶层
    // 级跟随错主）。无 TL（单线程宿主/非 TSF 线程）回落 G_SHARED。
    let shared = match tl_shared() {
        Some(s) => s,
        None => {
            let Some(g) = G_SHARED.get() else {
                return None;
            };
            g.0.clone()
        }
    };
    let ctx = {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.focus_context()
    }?;
    unsafe {
        let view: ITfContextView = ctx.GetActiveView().ok()?;
        let hwnd = view.GetWnd().ok()?;
        if hwnd.0.is_null() {
            None
        } else {
            Some(hwnd.0 as isize)
        }
    }
}

/// 【首键延迟分解 2026-09-14】只记组段首键（raw 空→本键将建段）附近
/// 的戳，避免每键刷屏：raw_last 空+本键可打印=首键。线程安全由
/// dispatch 的 UI 线程语义保证。
fn g_first_key_probe() -> bool {
    let Some(g) = G_SHARED.get() else {
        return false;
    };
    let g = g.0.lock().unwrap_or_else(|e| e.into_inner());
    if !g.raw_last.is_empty() {
        return false;
    }
    use std::sync::atomic::{AtomicU32, Ordering as O2};
    static PROBED: AtomicU32 = AtomicU32::new(0);
    PROBED.fetch_add(1, O2::Relaxed) < 6
}

/// ── 文本服务（同时实现按键接收器：msctf 要求 fforeground sink 支持
///    ITfTextInputProcessor，因此 TIP 对象自身实现 ITfKeyEventSink）──
#[implement(
    ITfTextInputProcessor,
    ITfTextInputProcessorEx,
    ITfKeyEventSink,
    ITfThreadMgrEventSink,
    windows::Win32::UI::TextServices::ITfDisplayAttributeProvider,
    // 【四十五修·切输入法收窗 2026-10-29】组段存续期间切走输入法，
    // TSF 不调 Deactivate（实测候选窗在屏上停留不消失）——挂
    // ITfActiveLanguageProfileNotifySink（线程管理器 ITfSource）感知
    // 「别的 TIP 激活/自己失活」（跨进程激活广播实测可达），冲销组
    // 段+收窗（微软拼音同款行为）。Win8+ 的
    // ITfInputProcessorProfileActivationSink（ITfSourceSingle 通道）
    // 实测 AdviseSingleSink 恒被拒（0x80040202），弃用。
    windows::Win32::UI::TextServices::ITfActiveLanguageProfileNotifySink
)]
pub struct HuFuTs {
    shared: SharedRef,
}

impl HuFuTs {
    pub fn new() -> HuFuTs {
        HuFuTs {
            shared: Arc::new(Mutex::new(Shared::new())),
        }
    }
}

impl ITfTextInputProcessor_Impl for HuFuTs_Impl {
    fn Activate(&self, ptim: Option<&ITfThreadMgr>, tid: u32) -> Result<()> {
        let tm = ptim
            .cloned()
            .ok_or_else(|| Error::from(HRESULT(-2147467259)))?;
        let km: ITfKeystrokeMgr = tm.cast()?;
        let sink: ITfKeyEventSink = unsafe { self.cast()? };
        let tm_sink: ITfThreadMgrEventSink = unsafe { self.cast()? };
        let tm_unknown: IUnknown = tm_sink.cast()?;
        let lang_sink: windows::Win32::UI::TextServices::ITfActiveLanguageProfileNotifySink =
            unsafe { self.cast()? };
        let lang_unknown: IUnknown = lang_sink.cast()?;
        // 【滚轮缩放候选框】进程级锚点：candwin2 窗口过程静态重入用
        // 【二十六修】set 失败=非首激活（G_SHARED 已有主线程的）：
        // 小窗线程场景把自己的 Shared 登记线程局部（TL tick 用）。
        if G_SHARED.set(GShared(self.shared.clone())).is_err() {
            TL_SHARED.with(|s| *s.borrow_mut() = Some(self.shared.clone()));
        }
        // 【类别注册兜底 2026-10-09】每进程首激活补注册 display
        // attribute 类别（幂等；装机侧 DllRegisterServer 已注册，这里
        // 兜住各类边角）——msctf 解析属性 GUID 全靠它找 provider。
        static DA_REG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !DA_REG.swap(true, std::sync::atomic::Ordering::AcqRel) {
            crate::displayattr::register_provider_category();
        }
        crate::tsf::trace("activate: enter");
        // 【键对劈开防线·2026-10-17】激活即播种：Ctrl+Shift 切换手势
        // 期间 Shift down 可能已被旧世代记账、up 落在别家 TIP——首键
        // 前先对齐物理真值。
        sync_shift_latch(&self.shared);
        // 【2026-11-02 P1】留一份 sink 给 poll_tick 的延迟补挂兜底：poll 只有
        // SharedRef，拿不到 &self；本线程读写，不跨线程。
        TIP_SINK.with(|s| *s.borrow_mut() = Some(sink.clone()));
        DEFER_TRY_MS.with(|c| c.set(0));
        DEFER_FAIL_AT.with(|c| c.set(0));
        unsafe {
            // 【游戏宿主·E7 定稿 2026-10-06·子类化流派】游戏宿主（全屏
            // 弹出形态/名单命中）**不挂 TSF 键 sink**——挂载即武装 CUAS
            // 吞键管线（A2/E6/E6v2 三度实锤，先拆 IME 链也护不住）。
            // 改为子类化游戏窗口（SetWindowLongPtr 换 WndProc——虎娘反
            // 汇编实锤同款）：聊天开=WndProc 内吃键喂引擎+PostMessage
            // 注入上屏（聊天框无明文）；聊天关=原样转交原 proc（技能键
            // 原生畅通）。子类化在首个焦点事件窗口就绪后装（见
            // OnSetFocus）。普通宿主照旧挂前景 sink。
            // 【T6/T7 修复 2026-10-06】外壳宿主豁免：Win11 的 explorer/
            // 任务栏/搜索常驻「全屏透明输入层/满屏 CoreWindow」——形状
            // 探测在 explorer.exe 实锤误判（trace「游戏宿主→子类化流派
            // （不挂 sink）」×3，此后键零派发=开始菜单/重命名/资源
            // 管理器搜索全灭）。shell 进程有真实编辑焦点（搜索框/重命
            // 名框），永不走子类化流派。
            let fs_or_list = raw_fullscreen_host() || game_host_blocklisted();
            // 【通讯宿主豁免 2026-11】微信/qq 等有真实编辑焦点的通讯类
            // 进程永不算游戏宿主（视频通话/全屏看图/截图遮罩形态窗是
            // 误判源，见 comm_host_never_game 注释）。
            let shell_exempt = shell_host_never_game() || comm_host_never_game();
            // 【2026-11 游戏安全阀·用户口径】"就算打不了字，也必须能切别的输入法"。
            // 命中游戏特征（形态/名单/反作弊/游戏输入栈）时默认**完全惰性**：
            //   · 不挂键 sink —— 挂了就武装 CUAS 吞键管线，整进程键盘死且拆不掉；
            //   · 不拆 IME 链 —— ImmAssociateContextEx(hwnd,NULL,0) 拆完，微软拼音等
            //     其他输入法也接不上该窗口（用户"切不了输入法"的直接来源）；
            //   · 不子类化。
            // 游戏内打字降级为显式 opt-in：建旗标 C:\ProgramData\HuFu\game-takeover。
            let takeover = game_takeover_enabled();
            // 用户白名单优先：列进 not-game.txt 的进程永不按游戏处理。
            let user_exempt = not_game_listed();
            // 【硬/软两级判定 2026-11 用户拍板 B 方案】
            //   硬否决（全屏弹出窗/名单/反作弊）→ 永不接管；
            //   软否决（游戏输入栈模块 + 当前无文本焦点）→ 先惰性，等真出现
            //   可编辑焦点再补挂（补挂时还要求进程内没有全屏窗口）。
            // 效果：误判的正常软件点进输入框会自动恢复中文；全屏游戏永远不碰。
            // 【2026-11-02 加词/加权窗回归修复】本线程若是虎符自建的加词/
            // 加权小窗线程，一律按"正常宿主"直挂键 sink：它的 Activate 抢在
            // 建窗之前（GetFocus 必 Err），且该 EDIT 的焦点不经 msctf 所以
            // OnSetFocus 不会来补挂——套上准入制等于把词框键盘整条掐断。
            let ime_ui = IME_UI_THREAD.with(|c| c.get());
            let no_doc_focus = tm.GetFocus().is_err();
            let hard_game = !ime_ui && !shell_exempt && !user_exempt && game_hard_veto();
            let soft_game =
                !ime_ui && !shell_exempt && !user_exempt && !hard_game && game_soft_veto(&tm);
            let game_like = hard_game || soft_game;
            if fs_or_list && shell_exempt {
                crate::tsf::trace("activate: 外壳/通讯宿主豁免——形状/名单命中但正常挂 sink");
            }
            if game_like && takeover {
                crate::tsf::trace("activate: 游戏宿主 → 子类化流派（opt-in，不挂 sink）");
                GAME_HOST_MODE.with(|c| c.set(true));
                GAME_CHAT_OPEN.with(|c| c.set(false));
                game_dissociate_focus();
                SINK_ADVISED.with(|c| c.set(false));
                DEFER_ADVISE.with(|c| c.set(false));
                DEFER_SOFT.with(|c| c.set(false));
            } else if hard_game {
                crate::tsf::trace("activate: 硬否决(class=hard) → 完全惰性（不挂 sink/不拆链/不子类化）",
                );
                // 上次若进过旧流派，对称还原（子类化/拆链/模式位）。
                if GAME_HOST_MODE.with(|c| c.get()) {
                    crate::tsf::trace("activate: 游戏流派残留 → 对称还原（安全阀）");
                    game_host_restore();
                }
                SINK_ADVISED.with(|c| c.set(false));
                DEFER_ADVISE.with(|c| c.set(false));
                DEFER_SOFT.with(|c| c.set(false));
            } else if soft_game {
                crate::tsf::trace(
                    "activate: 软否决(class=soft) → 先惰性，等可编辑焦点补挂（全屏不补）",
                );
                if GAME_HOST_MODE.with(|c| c.get()) {
                    game_host_restore();
                }
                SINK_ADVISED.with(|c| c.set(false));
                DEFER_ADVISE.with(|c| c.set(true));
                DEFER_SOFT.with(|c| c.set(true));
            } else {
                // 【流派残留自愈 2026-11】上次 Activate 曾误判进游戏流派
                //（全屏形状瞬态误报）、本次判为正常宿主：流派副作用
                //（子类化/拆链/模式位）对称还原——否则 thread_local 标志
                // 卡死，本进程从此打不了字（见 game_host_restore 注释）。
                if GAME_HOST_MODE.with(|c| c.get()) {
                    crate::tsf::trace("activate: 游戏流派残留 → 对称还原（上次误判自愈）");
                    game_host_restore();
                }
                // 【2026-11 准入制】没有可编辑文档焦点 = 当前没有能输入的场合
                //（游戏/启动器/全屏画面/刚激活的非文本窗口）→ **不挂键盘**，
                // 改成等真正出现文档焦点（OnSetFocus）时再补挂。
                // 这是"任何情况下都不影响切输入法"的结构性保证：没挂就不武装 CUAS。
                // 外壳/通讯豁免宿主（explorer/微信/QQ）有真实编辑焦点，照旧立即挂。
                // 加词/加权小窗线程（ime_ui）不受此门约束：它天生无文档焦点，
                // 且等不到 OnSetFocus，延迟=永久不挂。
                if no_doc_focus && !shell_exempt && !ime_ui {
                    crate::tsf::trace("activate: 无文档焦点 → 延迟挂载（不挂 sink，等文本焦点）");
                    SINK_ADVISED.with(|c| c.set(false));
                    DEFER_ADVISE.with(|c| c.set(true));
                    DEFER_SOFT.with(|c| c.set(false));
                } else {
                    DEFER_ADVISE.with(|c| c.set(false));
                    DEFER_SOFT.with(|c| c.set(false));
                    match km.AdviseKeyEventSink(tid, &sink, BOOL(1)) {
                        Ok(_) => {
                            SINK_ADVISED.with(|c| c.set(true));
                            crate::tsf::trace("activate: sink advised ok");
                        }
                        Err(e) => crate::tsf::trace(&format!("activate: advise FAIL 0x{:08X}", e.code().0)),
                    }
                }
            }
            // 文档焦点事件：失焦冲销会话+关候选窗（修「切窗后候选不关/回不来」）
            {
                if let Ok(src) = tm.cast::<ITfSource>() {
                    if let Ok(cookie) = src.AdviseSink(&ITfThreadMgrEventSink::IID, Some(&tm_unknown)) {
                        self.shared
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .tm_sink_cookie = cookie;
                    }
                }
            }
            // 【六十修·四层】Activate 无条件扫尸：切回虎符=全新状态。
            // 切换期间各层若全失手（键路/前景钟/物理键流），残留的候
            // 选窗与僵尸编码（raw/composing）在此一并清零——用户口
            // 径：切走=虎符挂起，切回=正常使用（不是僵尸组段续命）。
            {
                let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                // 【六十修·熔断解除】重新激活：渲染路复活
                g.ime_dead = false;
                let dirty = g.cand2.as_ref().map(|c| c.is_visible()).unwrap_or(false)
                    || g.composition.is_some()
                    || g.composing
                    || !g.raw_last.is_empty();
                if dirty {
                    crate::tsf::trace("activate: 无条件扫尸——残留清零（四层兜底）");
                    g.composition = None;
                    g.composing = false;
                    g.raw_last.clear();
                    g.preedit_last.clear();
                    g.stale_raw.clear();
                    g.stale_raw_until = None;
                    g.caret = None;
                    g.last_show = None;
                    g.cand_sig_last = String::new();
                    if let Some(c) = g.cand2.as_mut() {
                        c.hide_now();
                        c.focus_reset();
                    }
                    // 【六十修·一刀】扫尸也广播：切回来瞬间屏上任何残影
                    // （任何历史窗）全部清掉。
                    crate::candwin2::hide_all_cand_windows();
                }
            }
            // 【四十五修·切输入法收窗 2026-10-29】语言档案激活通知：
            // 组段存续期间切走输入法，TSF 不调 Deactivate（实测候选窗
            // 停留原地不消失）。挂 ITfActiveLanguageProfileNotifySink 于
            // 线程管理器 ITfSource——跨进程激活广播实测可达（pwsh 里
            // ActivateProfile(HuFu) 时本 sink 收到 act=true）。「别的
            // TIP 激活/自己失活」→ 冲销组段+收窗（OnActivated 见
            // impl 块）。
            {
                if let Ok(src) = tm.cast::<ITfSource>() {
                    match src.AdviseSink(
                        &windows::Win32::UI::TextServices::ITfActiveLanguageProfileNotifySink::IID,
                        Some(&lang_unknown),
                    ) {
                        Ok(cookie) => {
                            self.shared
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .lang_sink_cookie = cookie;
                        }
                        Err(e) => {
                            crate::tsf::trace(&format!("langsink advise fail {e:?}"));
                        }
                    }
                }
            }
            // OPENCLOSE=1：编辑焦点保住「不用先按 Shift 才能打中文」。
            if let Ok(cm) = tm.cast::<ITfCompartmentMgr>() {
                if let Ok(comp) = cm.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE) {
                    let v = VARIANT::from(1i32);
                    let _ = comp.SetValue(tid, &v);
                }
            }
        }
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        // 【线程局部 2026-09-12】每线程写自己的 ThreadMgr/tid；进程级
        // 只在首激活（主线程）落锚——后续线程（加词小窗）激活不覆盖，
        // 主文档会话的 GetFocus/RequestEditSession 锚不漂移。
        set_thread_tm(tm.clone(), tid);
        let first_activation = g.thread_mgr.is_none();
        if first_activation {
            g.thread_mgr = Some(tm.clone());
            g.client_id = tid;
        }
        // 语言栏「中/A」状态牌（用户需求：任务栏语言区显示中英态，
        // 左键切换、右键设置）。每线程挂自己的项（weasel 模式）；
        // 项数据（图标/文字）读进程全局 CHINESE，模式由 update_ui
        // 每帧从引擎 state 同步。
        // 【线程局部 2026-09-12】langbar/compartment 只在首激活线程挂
        //（小窗线程的 Activate 不重复挂——跨线程 LangBarItemMgr 操作
        // 无意义且可能失败刷诊断）。
        if first_activation {
            if let Some(tm) = g.thread_mgr.clone() {
                if let Ok(lbm) = tm.cast::<ITfLangBarItemMgr>() {
                    g.langbar = crate::langbar::install(&lbm).ok();
                }
            }
            // 系统输入指示「中/A」：compartment 同步（本线程 + 全局），
            // 推 OPENCLOSE=1 + 转换模式初值（微软拼音/Rime 同路线）
            if let Some(tm) = g.thread_mgr.clone() {
                crate::langbar::install_compartments(&tm, tid);
            }
        }
        // 激活标记（冒烟测试读取：证明 msctf 真实激活管线走到了这里）
        let marker = std::env::temp_dir().join("hufu-tsf-activated.txt");
        let _ = std::fs::write(
            &marker,
            format!("tid={tid} t={:?}\n", std::time::SystemTime::now()),
        );
        // 诊断：宿主画像 + 管道探活（排查开始菜单搜索等特殊宿主：
        // AppContainer 的 DLL 加载与管道连通分层定位）——ProgramData\HuFu\diag
        {
            // 同一次探活直接初始化所属实例的两态映射。首个自定义功能键
            // 在 TestDown 就需要它，不能等普通键的响应才建表。
            g.keymap_polled_at = Some(std::time::Instant::now());
            let resp = crate::ipc::call(&serde_json::json!({"op": "state"}));
            if let Some(state) = resp.as_ref().and_then(|r| r.get("state")) {
                sync_keymaps(&mut g, state);
            }
            let pipe_ok = resp.is_some();
            let perr = crate::ipc::LAST_PIPE_ERR.load(std::sync::atomic::Ordering::SeqCst);
            let line = format!(
                "pid={} pipe={} perr={} t={:?}\n",
                std::process::id(),
                if pipe_ok { "ok" } else { "fail" },
                perr,
                std::time::SystemTime::now()
            );
            #[cfg(feature = "issue23-regression")]
            let write_diagnostic = !crate::isolated_component_test();
            #[cfg(not(feature = "issue23-regression"))]
            let write_diagnostic = true;
            if write_diagnostic {
            let _ = std::fs::create_dir_all(r"C:\ProgramData\HuFu\diag");
            let _ = std::fs::write(
                format!(r"C:\ProgramData\HuFu\diag\act-{}.txt", std::process::id()),
                line,
            );
            }
        }
        // 上报激活：托盘图标「仅虎符激活时显示」
        let _ = crate::ipc::call(&serde_json::json!({"op": "ime", "active": true}));
        Ok(())
    }

    fn Deactivate(&self) -> Result<()> {
        let registration = {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.thread_mgr.is_none() { return Ok(()); }
            g.langbar.take()
        };
        if let Some(registration) = registration { registration.uninstall(); }
        crate::candidate_ui::reset();
        // 【四十五修·诊断】Deactivate 是否被调（切输入法残留窗排查：
        // 组段存续时 TSF 实测不调本方法——语言档案 sink 兜底）
        crate::tsf::trace("Deactivate: 进入（收窗+冲销）");
        // 【键对劈开防线·2026-10-17】失活即复位（键 sink 即将摘除，
        // 悬挂 down 等不到 up；重激活路径在 Activate 侧另行播种）。
        sync_shift_latch(&self.shared);
        // 【E7·反子类化 2026-11 对称化】游戏宿主失活：流派整体对称还原
        //（子类化 WndProc + 已拆链窗恢复默认 IMC + 三标志清零——旧版只
        // 还原 proc 不还原 HIMC/不复位 GAME_HOST_MODE，标志跨失活残留=
        // 误判一次从此打不了字的病根，见 game_host_restore 注释）。
        // 正常宿主路径下该函数为幂等空操作。
        game_host_restore();
        // 【2026-11 安全阀】失活即清"已挂/延迟"标记（下次 Activate 重新判定）。
        SINK_ADVISED.with(|c| c.set(false));
        DEFER_ADVISE.with(|c| c.set(false));
        DEFER_SOFT.with(|c| c.set(false));
        // 【2026-11-02 P1】清掉 poll 兜底持有的 sink 克隆，避免跨激活残留。
        TIP_SINK.with(|s| *s.borrow_mut() = None);
        DEFER_TRY_MS.with(|c| c.set(0));
        DEFER_FAIL_AT.with(|c| c.set(0));
        // 上报失活（托盘侧 700ms 防抖后隐藏图标）
        let _ = crate::ipc::call(&serde_json::json!({"op": "ime", "active": false}));
        // 【六十修】引擎侧会话一并清零（与 ime_switch_abort 同款）：
        // 本地 raw 清了但引擎还留着的话，切回虎符后下个键会把旧组
        // 段接回去（QQ 实测「残留编码继续用」的根子）。
        crate::module_lifetime::spawn_ipc(|| {
            let _ = crate::ipc::call(&serde_json::json!({ "op": "focus" }));
        });
        crate::langbar::uninstall_compartments();
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tm) = g.thread_mgr.clone() {
            if let Ok(km) = tm.cast::<ITfKeystrokeMgr>() {
                unsafe {
                    let _ = km.UnadviseKeyEventSink(g.client_id);
                }
            }
            if let Ok(src) = tm.cast::<ITfSource>() {
                let cookie = g.tm_sink_cookie;
                if cookie != 0 {
                    unsafe {
                        let _ = src.UnadviseSink(cookie);
                    }
                    g.tm_sink_cookie = 0;
                }
                // 【四十五修】语言档案激活 sink 摘除（与挂载对称）
                let lang_cookie = g.lang_sink_cookie;
                if lang_cookie != 0 {
                    unsafe {
                        let _ = src.UnadviseSink(lang_cookie);
                    }
                    g.lang_sink_cookie = 0;
                }
            }
        }
        g.composition = None;
        // 【动效窗口让渡】tick 持有中 → 挂 pending 由 tick 放回时代为
        // 隐藏（否则旧窗漏藏=残留阴影）
        if let Some(mut c) = g.cand2.take() {
            c.hide_now();
        } else if g.cand2_busy {
            g.pending_cand_hide = true;
        }
        // 【六十修·一刀】Deactivate 同款广播清场：漏窗/暂留窗一并杀，
        // 切输入法后屏上不许有任何虎符候选残影。
        crate::candwin2::hide_all_cand_windows();
        // 【回归病根】ctfmon 重启等场景进程内本实例会被再次 Activate：
        // cand2_dead 若不清，重激活后所有显示分支被跳过、落入 v1 隐身窗
        // → 搜索框候选彻底消失（实测 notes 只有老会话记录）
        g.cand2_dead = false;
        // 沉浸式宿主：两通道各自收尾
        if g.cand_ui_active {
            if g.cand_ui_host_draws {
                let mgr = g.thread_mgr.as_ref().and_then(|tm| {
                    tm.cast::<windows::Win32::UI::TextServices::ITfUIElementMgr>()
                        .ok()
                });
                let id = g.cand_ui_id;
                if let Some(mgr) = &mgr {
                    let _ = unsafe { mgr.EndUIElement(id) };
                    diag_note("uiel: end (deactivate)");
                }
            } else {
                let _ = crate::ipc::call(&serde_json::json!({"op": "cand_hide"}));
                diag_note("srv cand hide (deactivate)");
            }
        }
        g.cand_ui = None;
        g.cand_ui_active = false;
        g.cand_ui_host_draws = false;
        // 【六十修·熔断】失活到下次 Activate：迟到的渲染（轮询/上屏
        // 暂留帧/引擎应答）一律早退——藏掉的窗不再被复活。
        g.ime_dead = true;
        THREAD_TM.with(|slot| {
            let mut tm = slot.borrow_mut();
            if THREAD_TID.with(|id| id.get()) == g.client_id && tm.as_ref() == g.thread_mgr.as_ref() {
                *tm = None;
                THREAD_TID.with(|id| id.set(0));
            }
        });
        g.thread_mgr = None;
        g.client_id = 0;
        Ok(())
    }
}

impl ITfTextInputProcessorEx_Impl for HuFuTs_Impl {
    fn ActivateEx(&self, ptim: Option<&ITfThreadMgr>, tid: u32, _flags: u32) -> Result<()> {
        self.Activate(ptim, tid)
    }
}

// ============================================================================
// 【P0-4 2026-11-04】组段态 KeyDown 管道失败降级（丢键修复）
// ============================================================================
//
// 病灶：TestKeyDown 已声明「这个键我吞了」——组段中（composing=true）任意
// 键都预吞（见 dispatch 的 want 判定），信任 TestDown 的宿主（CUAS/PS 桥
// 接类）拿到 TRUE 后就不把键交给应用。随后 KeyDown 里 ipc::key_request
// 因 server 断线/超时返回 None 而 `return BOOL(0)`：键既不进候选也不进文
// 档，**静默蒸发**。用户看到的是「打着打着全键盘失效」（八十四修大写字
// 母 / keys-5008 数字同型事故；本项是它们未覆盖的组段态版本）。
//
// 取舍（不重写 IPC、不扩异步队列）：在失败点做一次性本地降级——
//   1) 把本地已知的 preedit（g.preedit_last，即用户眼前那段字）提交进
//      文档（Op::Commit，既有 TSF 编辑会话通道）；
//   2) 当前键若是可打印字符，同一次提交里本地直插；
//   3) 清本地组段态（composing=false、composition=None、raw/preedit 清空、
//      候选窗收）——后续键 TestDown 走空态判定（多数放行），用户恢复打字。
// 代价：若 server 实际已处理该键而只是响应超时（>2s 阻塞），本降级可能
// 造成该字符重复一次。相对「整段键盘蒸发」这是可接受的一侧；若 server
// 只是断线（常见情形），则零重复。功能键（Esc/退格/方向键）无字符可降
// 级：只清组段态、键仍吞（TestDown 已吞，交还宿主也回不来）。
#[derive(Debug, PartialEq, Eq)]
enum KeyPipeFailAction {
    /// 空态/Test 阶段：原样交还宿主（TestDown 已放行，不构成丢键）
    PassThrough,
    /// 组段态：提交 text（preedit + 当前字符）并清组段
    Degrade(String),
    /// 组段态但无字可提交（功能键）：只清组段态，键保持吞掉
    ClearOnly,
}

fn key_pipe_fail_action(
    test_only: bool,
    composing: bool,
    preedit: &str,
    ch: Option<char>,
) -> KeyPipeFailAction {
    if test_only || !composing {
        return KeyPipeFailAction::PassThrough;
    }
    match ch {
        Some(c) => {
            let mut text = String::with_capacity(preedit.len() + 4);
            text.push_str(preedit);
            text.push(c);
            KeyPipeFailAction::Degrade(text)
        }
        None if !preedit.is_empty() => KeyPipeFailAction::Degrade(preedit.to_string()),
        None => KeyPipeFailAction::ClearOnly,
    }
}

/// 当前键的可打印字符（本地直插降级用）。只认字母/数字/空格：标点与符号
/// 的键位随键盘布局变化，猜错比丢一个键更糟（且这类键多由宿主快捷键语义
/// 承接），有歧义时退化为 ClearOnly。
fn key_char_for_degrade(vk: usize, shift: bool) -> Option<char> {
    match vk {
        // VK_A..VK_Z
        0x41..=0x5A => {
            let c = (b'a' + (vk - 0x41) as u8) as char;
            Some(if shift { c.to_ascii_uppercase() } else { c })
        }
        // VK_0..VK_9（shift=US 布局上排符号）
        0x30..=0x39 => {
            const SHIFTED: [char; 10] = [')', '!', '@', '#', '$', '%', '^', '&', '*', '('];
            if shift {
                Some(SHIFTED[vk - 0x30])
            } else {
                Some((b'0' + (vk - 0x30) as u8) as char)
            }
        }
        // VK_SPACE
        0x20 => Some(' '),
        _ => None,
    }
}

/// 观测：组段态降级次数（诊断/回归取证）。
static PIPE_FAIL_DEGRADE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

#[cfg(test)]
mod pipe_fail_tests {
    use super::*;

    /// 空态/Test 阶段不能降级（TestDown 空态本就放行，吞键才会真丢字）。
    #[test]
    fn idle_or_test_passes_through() {
        assert_eq!(
            key_pipe_fail_action(false, false, "", Some('a')),
            KeyPipeFailAction::PassThrough
        );
        // 空态即使已有 preedit 缓存残留也不拦（composing 才是吞键判据）
        assert_eq!(
            key_pipe_fail_action(false, false, "ni", Some('a')),
            KeyPipeFailAction::PassThrough
        );
        assert_eq!(
            key_pipe_fail_action(true, true, "ni", Some('a')),
            KeyPipeFailAction::PassThrough
        );
    }

    /// 组段态：preedit + 本键字符一次性提交（用户至少看到自己敲的字）。
    #[test]
    fn composing_degrades_with_preedit_and_char() {
        assert_eq!(
            key_pipe_fail_action(false, true, "ni", Some('h')),
            KeyPipeFailAction::Degrade("nih".to_string())
        );
        // 无 preedit（刚开组段首键）→ 只提交本键字符
        assert_eq!(
            key_pipe_fail_action(false, true, "", Some('a')),
            KeyPipeFailAction::Degrade("a".to_string())
        );
        // 有 preedit 但本键不可打印（如 Esc）→ 提交已显示内容
        assert_eq!(
            key_pipe_fail_action(false, true, "nih", None),
            KeyPipeFailAction::Degrade("nih".to_string())
        );
    }

    /// 组段态功能键且无 preedit：只清组段态（键仍吞，交还宿主也回不来）。
    #[test]
    fn composing_function_key_clears_only() {
        assert_eq!(
            key_pipe_fail_action(false, true, "", None),
            KeyPipeFailAction::ClearOnly
        );
    }

    /// 本地直插字符映射：字母（shift 大写）、数字（shift 符号）、空格；
    /// 其余键位不猜（返回 None → ClearOnly），避免插错标点。
    #[test]
    fn key_char_mapping_is_conservative() {
        assert_eq!(key_char_for_degrade(0x41, false), Some('a'));
        assert_eq!(key_char_for_degrade(0x41, true), Some('A'));
        assert_eq!(key_char_for_degrade(0x5A, false), Some('z'));
        assert_eq!(key_char_for_degrade(0x31, false), Some('1'));
        assert_eq!(key_char_for_degrade(0x31, true), Some('!'));
        assert_eq!(key_char_for_degrade(0x30, true), Some(')'));
        assert_eq!(key_char_for_degrade(0x20, false), Some(' '));
        // 空格 shift 仍是空格（避免被当成不可打印而丢）
        assert_eq!(key_char_for_degrade(0x20, true), Some(' '));
        // 标点/功能键不猜
        assert_eq!(key_char_for_degrade(0x1B, false), None);
        assert_eq!(key_char_for_degrade(0x08, false), None);
        assert_eq!(key_char_for_degrade(0xBA, false), None);
    }
}

impl ITfKeyEventSink_Impl for HuFuTs_Impl {
    fn OnSetFocus(&self, fforeground: BOOL) -> Result<()> {
        // 【焦点残留】本进程键盘 sink 失去前台（切到别的应用打字、
        // 开始菜单/UWP 宿主关闭）：立刻收起本进程候选窗，否则独立
        // TOPMOST 窗会在新前台里残留成「第二个候选框」。server 会话
        // 不动——切回原宿主时组段还在，可继续。poll_tick 另有前台
        // 判据兜底（防个别宿主不走此回调）。
        // 【2026-09-11 poll 预武装】焦点事件到达即武装停顿期轮询：
        // 打包宿主（开始菜单/UWP）里若无真实键流，update_ui 从未执行
        // → poll 永不武装 → 外部管道键/设置页改状态后候选窗永不刷新。
        // poll_arm 幂等（POLL_HWND 判重），110ms 空转查询由前台判据
        // 兜底，无键宿主零负担。
        poll_arm(&self.shared);
        if !fforeground.as_bool() {
            crate::candidate_ui::reset();
            // 【右键菜单免死金牌 2026-10-07】菜单 owner 抢前台期间不藏
            // 候选窗（菜单底下就是它，藏了=「点菜单候选先消失」）。
            if !crate::candwin2::cand_menu_open() {
                let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(c) = g.cand2.as_mut() {
                    c.hide_now();
                }
            }
        }
        Ok(())
    }

    fn OnTestKeyDown(
        &self,
        _pic: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Result<BOOL> {
        crate::candidate_ui::prepare(_pic);
        // 诊断：按键是否进入键盘钩（搜索框等特殊宿主排查）
        // 【T3-c 2026-11-07】先查开关再格式化：keys_log 默认关，急切
        // format!（含 SystemTime::now）每键白付；输出内容不变。
        if keys_log_enabled() {
            keys_log(&format!(
                "test vk={:#x} t={:?}",
                wparam.0,
                std::time::SystemTime::now()
            ));
        }
        let r = self.dispatch(wparam.0, true, false, lparam.0 as usize);
        Ok(r)
    }

    fn OnTestKeyUp(
        &self,
        _pic: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Result<BOOL> {
        crate::candidate_ui::prepare(_pic);
        // Pass-through keys often have no OnKeyUp callback in test-only hosts.
        crate::sound::key_up();
        // 【T3-c 2026-11-07】开关前置，免急切 format!（输出不变）。
        if keys_log_enabled() {
            keys_log(&format!("testup vk={:#x}", wparam.0));
        }
        Ok(self.dispatch(wparam.0, true, true, lparam.0 as usize))
    }

    fn OnKeyDown(
        &self,
        _pic: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM) -> Result<BOOL> {
        crate::candidate_ui::prepare(_pic);
        // 诊断：真实按键事件（附 dispatch 结论与管道错误码）
        //（游戏宿主不挂本 sink——聊天键流在子类化 WndProc 里，见 E7）
        let r = self.dispatch(wparam.0, false, false, lparam.0 as usize);
        // 【T3-c 2026-11-07】开关前置，免急切 format!（输出不变）。
        if keys_log_enabled() {
            keys_log(&format!(
                "key vk={:#x} eat={} perr={} t={:?}",
                wparam.0,
                r.0,
                crate::ipc::LAST_PIPE_ERR.load(std::sync::atomic::Ordering::SeqCst),
                std::time::SystemTime::now()
            ));
        }
        Ok(r)
    }

    fn OnKeyUp(
        &self,
        _pic: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM) -> Result<BOOL> {
        crate::candidate_ui::prepare(_pic);
        // 键音「松开即停」：截断当前正在响的键音（打字机手感）
        crate::sound::key_up();
        // 【T3-c 2026-11-07】开关前置，免急切 format!（输出不变）。
        if keys_log_enabled() {
            keys_log(&format!("keyup vk={:#x}", wparam.0));
        }
        Ok(self.dispatch(wparam.0, false, true, lparam.0 as usize))
    }

    fn OnPreservedKey(&self, _pic: Option<&ITfContext>, _rguid: *const GUID) -> Result<BOOL> {
        Ok(BOOL(0))
    }
}

impl ITfThreadMgrEventSink_Impl for HuFuTs_Impl {
    fn OnInitDocumentMgr(&self, _pdim: Option<&ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }

    fn OnUninitDocumentMgr(&self, _pdim: Option<&ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }

    /// 文档焦点变化（切应用 / 切输入框 / 失焦为 None）。
    /// 统一策略：
    /// 1. 有未上屏内容 → 在「旧」文档上下文里提交（显式 ctx，防写错应用）。
    ///    焦点切换期应用持有文档锁，同步授权会被拒（trace 实证 TF_E_SYNCHRONOUS
    ///    0x80040209，全为 Chromium 系应用）→ run_session 内置多档回退，
    ///    并把提交挪到工作线程异步落账，绝不阻塞焦点回调。
    /// 2. 引擎会话清零 + 本地组段句柄必须丢弃 ——
    ///    切窗时系统已终止组段，留着死句柄会让后续 SetText 全失败，
    ///    表现为「回来后有候选但中文永远上不了屏、只有字母能直通」
    fn OnSetFocus(
        &self,
        pdimfocus: Option<&ITfDocumentMgr>,
        pdimprevfocus: Option<&ITfDocumentMgr>,
    ) -> Result<()> {
        // 【重入死锁防护】见 thread_local 声明处注释：edit session 内
        // 触发的焦点事件延迟回放，避免同线程锁重入。
        if in_edit_session() {
            DEFERRED_FOCUS
                .with(|d| *d.borrow_mut() = Some((pdimfocus.cloned(), pdimprevfocus.cloned())));
            return Ok(());
        }
        // 【2026-11 准入制·补挂】Activate 时因"无文档焦点"没挂 sink；
        // 现在出现了真正的文档焦点（用户点进了输入框）→ 补挂。
        // 游戏画像（反作弊/全屏/游戏输入栈）仍然否决——宁可那个进程里打不了字。
        // 【2026-11-02 P1】同一 helper 由 poll_tick 每 500ms 兜底：宿主有焦点
        // 却不发 OnSetFocus（或焦点事件被吞）时，不再永久不挂 sink。
        if pdimfocus.is_some() {
            let _ = try_advise_deferred(&self.shared, false);
        }
        // 【E6·虎娘同款·进场拆链】游戏宿主的键处理不再依赖任何 TSF 文
        // 档判据（dim 启发式在记分板/加载 overlay 上误判=00:19 实锤死
        // 因）。焦点窗与 IME 上下文拆链（换窗时 OnSetFocus 重拆），键
        // 流照达 sink（虎娘实证），聊天态由按键流推断（Enter 开/Esc
        // 关），聊天内旁观不吞键+擦除注入。
        if GAME_HOST_MODE.with(|c| c.get()) {
            // 【2026-11 安全阀】默认不再拆 IME 链——ImmAssociateContextEx(hwnd,NULL,0)
            // 会把该窗口和**所有**输入法的关联一起切断，用户切到微软拼音也接不上
            // （"切不了别的输入法"的直接来源）。仅显式 opt-in 的游戏内接管才拆。
            if game_takeover_enabled() {
                game_dissociate_focus();
            }
            // 【E7·子类化】窗口就绪即换 WndProc（游戏 UI 线程=本线程，
            // 消息都在本线程派发；原 proc 存原子，直调转交）。
            if GAME_ORIG_PROC.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                let h = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetFocus() };
                if !h.0.is_null() {
                    use windows::Win32::UI::WindowsAndMessaging::{
                        SetWindowLongPtrW, GWLP_WNDPROC,
                    };
                    let new_proc = game_subclass_proc as *const () as usize;
                    let prev = unsafe { SetWindowLongPtrW(h, GWLP_WNDPROC, new_proc as _) };
                    if prev != 0 {
                        GAME_ORIG_PROC.store(prev as isize, std::sync::atomic::Ordering::SeqCst);
                        GAME_HWND_USIZE.store(h.0 as usize, std::sync::atomic::Ordering::SeqCst);
                        crate::tsf::trace(&format!("E7: 游戏窗子类化完成 hwnd={:p}", h.0));
                    }
                }
            }
        }
        handle_set_focus(&self.shared, pdimfocus, pdimprevfocus)
    }

    fn OnPushContext(&self, _pic: Option<&ITfContext>) -> Result<()> {
        crate::candidate_ui::reset();
        Ok(())
    }

    fn OnPopContext(&self, _pic: Option<&ITfContext>) -> Result<()> {
        crate::candidate_ui::reset();
        Ok(())
    }
}

/// 【四十五修·切输入法收窗 2026-10-29】语言档案激活通知。
/// 用户实测：候选窗有内容时切输入法（Ctrl+Shift 轮换 TIP），候选框
/// 停留原地不消失——组段存续期间 TSF **不调 Deactivate**（探针实测
/// notepad 组段中 Ctrl+Shift 切走后窗口 3s+ 仍在），Deactivate 里的
/// 收窗路径整个被跳过。本 sink 在「别的 TIP 激活 / 自己被失活」时
/// 立即冲销组段（空文本不落字母）+ 收本地/代画候选窗 + 清引擎会话
/// （微软拼音切走时组段消失的同款行为）。
/// 防误伤：档案事件是全局广播（别的应用/线程切档也发）。组段在身
/// 时直接冲销（正在用=被换的必然是我们）；无组段时再用本线程
/// ITfKeystrokeMgr::GetForeground 验证（仍是自己=别处切档，无视）。
impl windows::Win32::UI::TextServices::ITfActiveLanguageProfileNotifySink_Impl
    for HuFuTs_Impl
{
    fn OnActivated(
        &self,
        clsid: *const GUID,
        _guidprofile: *const GUID,
        factivated: BOOL,
    ) -> Result<()> {
        // 【四十五修·诊断】全量记录事件（排查切输入法事件路由）
        if crate::tsf::trace_on() {
            let c = if clsid.is_null() { GUID::zeroed() } else { unsafe { *clsid } };
            crate::tsf::trace(&format!(
                "langsink event clsid={c:?} act={}",
                factivated.as_bool()
            ));
        }
        let other_tip = unsafe { !clsid.is_null() && *clsid != crate::CLSID_HUFU_TSF };
        let self_off = unsafe {
            !clsid.is_null() && *clsid == crate::CLSID_HUFU_TSF && !factivated.as_bool()
        };
        if !other_tip && !self_off {
            return Ok(());
        }
        // 【防误伤层次】事件是全局广播（别的应用/线程切档也发）。
        // ①组段/候选在身=本线程正在用我们——「别的 TIP 激活」几乎
        //   必是本线程被换（事件序上 GetForeground 可能尚未翻转，
        //   探针实锤其滞后），直接冲销；
        // ②无组段时用 ITfKeystrokeMgr::GetForeground 验证（仍是
        //   自己=别处切档，无视）。
        let (has_comp, still_fg) = {
            let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let has = g.composition.is_some() || g.composing || !g.raw_last.is_empty();
            let fg = g
                .thread_mgr
                .as_ref()
                .and_then(|tm| tm.cast::<ITfKeystrokeMgr>().ok())
                .and_then(|km| unsafe { km.GetForeground().ok() })
                .is_some_and(|c| c == crate::CLSID_HUFU_TSF);
            (has, fg)
        };
        if other_tip && !has_comp && still_fg {
            if crate::tsf::trace_on() {
                crate::tsf::trace("langswitch: 别处切档（本线程仍前景）——无视");
            }
            return Ok(());
        }
        crate::tsf::trace("langswitch: 本线程被切走 → 冲销组段+收窗");
        ime_switch_abort(&self.shared);
        Ok(())
    }
}

/// 切输入法冲销：文档侧空清段（不落字母）+ 本地状态清零 + 收窗 +
/// 引擎会话清零（fire-and-forget，与焦点清理同款不阻塞回调）。
/// 【六十修】pub(crate)：候选窗看门狗（Win+Space 事件盲区兜底）复用。
pub(crate) fn ime_switch_abort(shared: &SharedRef) {
    crate::candidate_ui::reset();
    // 1) 文档侧：组段文本置空并结束（当前焦点 ctx）
    let ctx = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .thread_mgr
        .clone()
        .and_then(|tm| unsafe { tm.GetFocus().ok() })
        .and_then(|d| unsafe { d.GetTop().ok() });
    if let Some(ctx) = ctx {
        let _ = run_session_sync_only(shared, Op::ClearComp, ctx);
    }
    // 2) 引擎会话清零（异步，与 OnSetFocus 同款 focus op）
    crate::module_lifetime::spawn_ipc(|| {
        let _ = ipc::call(&serde_json::json!({ "op": "focus" }));
    });
    // 3) 本地状态 + 窗口（镜像焦点清理 D/E 块的必要子集）
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    g.composition = None;
    g.composing = false;
    g.raw_last.clear();
    // 【十七修】组段已亡——钩子零锁快照同步翻 false（防下一次 caps
    // 被误虚拟化落进空组段）。
    caps_snap_refresh(&g);
    g.preedit_last.clear();
    g.stale_raw.clear();
    g.stale_raw_until = None;
    g.caret = None;
    g.last_show = None;
    g.cand_sig_last = String::new();
    g.suppress_pending = false;
    g.suppress_since = None;
    g.entered_late = false;
    g.cand_shown_this_segment = false;
    if let Some(c) = g.cand2.as_mut() {
        c.hide_now();
        c.focus_reset();
    }
    // 【六十修·一刀】不赌单窗：进程内所有候选窗（漏窗/暂留窗/让渡
    // 窗）广播级清场。
    crate::candwin2::hide_all_cand_windows();
    if g.cand_ui_active {
        let host_draws = g.cand_ui_host_draws;
        let ui_id = g.cand_ui_id;
        g.cand_ui_active = false;
        g.cand_ui_host_draws = false;
        g.cand_ui = None;
        drop(g);
        if host_draws {
            let mgr = shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .thread_mgr
                .as_ref()
                .and_then(|tm| {
                    tm.cast::<windows::Win32::UI::TextServices::ITfUIElementMgr>()
                        .ok()
                });
            if let Some(m) = &mgr {
                let _ = unsafe { m.EndUIElement(ui_id) };
            }
        } else {
            crate::module_lifetime::spawn_ipc(|| {
                let _ = ipc::call(&serde_json::json!({ "op": "cand_hide" }));
            });
        }
    }
}

/// OnSetFocus 主体（从 trait 方法抽出，供 edit session 出口回放共用）。
/// 【焦点模式同步 2026-09-11】focus worker 线程回写的中英态
/// （0=无待同步 1=中文 2=英文）——Shared 含 COM 原始指针不可跨
/// 线程移动，经此原子中转；下一次 dispatch（UI 线程）懒应用。
static CHINESE_SYNC: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// 【急切同步+防陈旧 2026-10-14】worker 发 focus 前对 MODE_SEQ 的快照。
/// 应用时对不上 = 期间已有更新的引擎态落盘（如恰好 Ctrl+空格切换），
/// 本份 focus 回执陈旧 → 作废（旧行为会拿它覆盖刚切换的新态=切窗后
/// 牌面显示反了的现场反馈根源之一）。
static SYNC_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 中英态落盘序号：每次把引擎回执的 chinese 应用到 g.chinese 时递增。
static MODE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn note_mode_applied() {
    MODE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// 懒应用待同步的中英态（dispatch 入口调用，UI 线程安全）。
fn apply_chinese_sync(shared: &SharedRef) {
    let v = CHINESE_SYNC.swap(0, std::sync::atomic::Ordering::AcqRel);
    if v != 0 {
        if SYNC_SEQ.load(std::sync::atomic::Ordering::Acquire)
            != MODE_SEQ.load(std::sync::atomic::Ordering::Acquire)
        {
            trace("焦点同步: 回执陈旧（期间有更新中英态落盘）→ 作废");
            return;
        }
        let mut zh = v == 1;
        // 【每应用模式对账 2026-10-15】引擎是全局单值，系统（ctfmon）
        // 按**应用**记输入模式并在焦点进入时写进本线程 compartment
        // ——两套记忆并存 = 现场实锤的牌面/实际分裂四步舞（EmEditor↔
        // QQ：A 切英后进 B，牌显 B 的旧中态、Shift 一按把全局引擎翻
        // 成中，回 A 牌显英实际打中文）。对账：焦点进入时**应用记忆
        // 为准**（对齐系统 IME 行为——用户在 A 是英文、B 是中文的心智
        // 由系统记忆承载），compartment 与引擎不一致就幂等 set_lang
        // 设引擎（同时清残留 raw/锁大写——「切软件后变大写」同根）。
        // 切换方向照旧：本应用内 Shift → 引擎翻转 → set_mode 推回
        // compartment（系统记忆同步更新）——闭环后三源（引擎/本应用
        // 记忆/牌面）恒收敛，旧「纯观察者」立场退役（那正是分裂源）。
        // 读不到 compartment（宿主无 TSF 记忆）→ 引擎原值直落，零行为
        // 变化。管道失败保守不动（下一切换再对）。
        if let Some(cz) = crate::langbar::read_thread_conversion_chinese() {
            if cz != zh {
                if let Some(resp) =
                    ipc::call(&serde_json::json!({ "op": "set_lang", "chinese": cz }))
                {
                    let applied = resp
                        .pointer("/state/chinese")
                        .and_then(|x| x.as_bool())
                        .unwrap_or(cz);
                    trace(&format!(
                        "焦点同步: 每应用对账 引擎={zh} 应用记忆={cz} → set_lang 后={applied}"
                    ));
                    zh = applied;
                }
            }
        }
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        if g.chinese != zh {
            g.chinese = zh;
            crate::langbar::set_mode(zh);
            note_mode_applied();
            trace(&format!("焦点同步: 本地中英态回填 chinese={zh}"));
        }
    }
}

/// 【急切同步 2026-10-14】defer 窗（UI 线程）收到 focus 回执后的立即
/// 应用入口。旧行为只把回执存进 CHINESE_SYNC 等下一次按键才应用——
/// 切窗后用户看一眼牌面（还没打字）显示的仍是旧态（现场反馈：EmEditor
/// ↔cmd 切换后中英显示不准）。现 worker 存好回执即 PostMessage 到
/// langbar defer 窗（首激活线程的消息泵必然在转），此处同线程取
/// G_SHARED 应用（Shared 非 Send，G_SHARED 访问持 Mutex 安全）。
pub fn defer_apply_chinese_sync() {
    let Some(shared) = G_SHARED.get().map(|g| g.0.clone()) else {
        return;
    };
    apply_chinese_sync(&shared);
}

/// 【候选窗交互收场自愈 2026-10-12·标记半】candwin2 在点击抬起（死区
/// 点击未拖拽）与右键调频菜单收场时调用（均在 wndproc——**只做标记**，
/// 绝不在此跑 TSF 会话/焦点操作：菜单重绘铁律「TSF 编辑会话不得在窗口
/// 过程里重入」同源约束）。
/// 1) 交互宽限窗：handle_set_focus 对其后短窗内的迟到焦点事件按抖动
///    保组段（is_mouse_over/cand_menu_open 只覆盖交互进行中，尾巴
///    事件落在窗外——BUG①「点中候选框后空格/选重上屏失效」的清理
///    路径正由此绕过守卫执行）。
/// 2) 交互修复挂起标记：下一次 dispatch（键入口，安全上下文）执行
///    cand_interact_recover_pending 的焦点自愈+锚点补探。
pub fn cand_interact_note() {
    let Some(shared) = tl_shared().or_else(|| G_SHARED.get().map(|g| g.0.clone())) else {
        return;
    };
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    g.cand_interact_until =
        Some(std::time::Instant::now() + std::time::Duration::from_millis(800));
    g.cand_interact_pending = true;
}

// ─────────────────────────────────────────────────────────────────
// 【按住Ctrl调频 2026-11】候选模态调频/删词（Windows TSF 侧）
//
// 交互规格（用户定稿，铁律「按住进入，松开退出」）：
// · 有候选时**按住** Ctrl → 候选框出提示行「⇄ 调频：按数字选词…」
//   + 序号强调色（琥珀）；
// · 按住状态下按数字 → 对应候选被「拾起」（拾起环脉冲 + 提示行更新）；
// · 再按另一数字 → 两候选对调（横排滑动/竖排双格强调，持久化落
//   用户调整.txt），拾起跟随被调词（可链式继续调）；
// · 同号再按 = 取消拾起；
// · 按住 Ctrl 再按住 Shift → 删词子模式（提示行「✕ 删词…」+ 红强调），
//   按数字删除该词（红闪塌缩动效，持久化）；Shift 松开回到调频；
// · 松开按住键 → 模态结束（提示行收起，配色淡回）。
// 【按住键可录·十三修 2026-11】铁律不变（按住进入，松开退出），按住
// 的**键/组合**用户可录：candidates.freq_key（默认 "ctrl"）/
// candidates.delete_key（默认 "ctrl+shift"=原和弦行为）+ general.
// export_key（导出码表快捷键，空=关）。组合=成员 VK 集：进入=成员
// 落下且其余成员皆按（完整即入，删词组合优先）；成员抬起=重估（两
// 组合都散了才退出）。裸修饰键（Ctrl/Alt/Shift/Caps）可录。设置页
// 「录制」按钮写入。
//
// 键路设计：
// · 进入/退出/子模式切换在成员键的 Down/Up **任一层**处理
//  （Test+KeyDown 双到达靠 freq_active 幂等去重）；
// · 数字动作在 **Test 层直执行**（80ms 同 vk 去重挡 KeyDown 二次到达）
//  ——跟打器类宿主只送 Test 事件（Shift 单击 Test 层闭环同型先例），
//   返回 BOOL(1) 防宿主自产数字；
// · 引擎侧旧 ctrl+digit 路径保留（Linux fcitx5 客户端在用）；本模态
//   拦在前面，无 ctrl 事件的宿主自然回落旧路；
// · 动效 tick 侧兜底：活动组合物理散尽（GetAsyncKeyState）或窗口
//   隐没 → 强制退出（fade_tick_shared，防宿主吞 KeyUp 悬死模态）。
// ─────────────────────────────────────────────────────────────────

/// 键名 → VK（组合键解析用）。词汇与按键映射页（vk_to_name）同源 +
/// 修饰键；未知键名 → None（调用方决定停用）。
fn keyname_to_vk(name: &str) -> Option<usize> {
    let n = name.trim().to_ascii_lowercase();
    Some(match n.as_str() {
        // 修饰键（组合基座；ctrl/alt/shift 用通用 VK——TSF 键事件
        // 不分左右修饰，精确侧仅 shift 支持）
        "ctrl" | "control" => 0x11,
        "alt" | "menu" => 0x12,
        "shift" => 0x10,
        "shiftleft" => 0xA0,
        "shiftright" => 0xA1,
        "win" | "lwin" => 0x5B,
        "rwin" => 0x5C,
        // 功能键全名（与 vk_to_name 对齐）
        "space" => 0x20,
        "enter" | "return" => 0x0D,
        "backspace" => 0x08,
        "tab" => 0x09,
        "capslock" => 0x14,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "pageup" => 0x21,
        "pagedown" => 0x22,
        "home" => 0x24,
        "end" => 0x23,
        "delete" => 0x2E,
        "insert" => 0x2D,
        // 符号单字符（与 vk_to_name OEM 段对齐）
        ";" => 0xBA,
        "=" => 0xBB,
        "," => 0xBC,
        "-" => 0xBD,
        "." => 0xBE,
        "/" => 0xBF,
        "`" => 0xC0,
        "[" => 0xDB,
        "\\" => 0xDC,
        "]" => 0xDD,
        "'" => 0xDE,
        _ => {
            // f1-f12
            if let Some(rest) = n.strip_prefix('f') {
                if let Ok(k) = rest.parse::<u32>() {
                    if (1..=12).contains(&k) {
                        return Some(0x6F + k as usize);
                    }
                }
            }
            // 单字母/单数字
            let mut cs = n.chars();
            if let (Some(c), None) = (cs.next(), cs.next()) {
                let u = c.to_ascii_uppercase() as usize;
                if (0x41..=0x5A).contains(&u) || (0x30..=0x39).contains(&u) {
                    return Some(u);
                }
            }
            return None;
        }
    })
}

/// 组合串 → VK 集（去重、序保持、≤4 键）。空串 = 空集（停用）。
/// 任一键名无法识别 → 空集（配置手误=停用该组合，不猜）。
fn parse_key_combo(s: &str) -> Vec<usize> {
    if s.trim().is_empty() {
        return Vec::new();
    }
    let mut out: Vec<usize> = Vec::new();
    for tok in s.split('+') {
        match keyname_to_vk(tok) {
            Some(vk) => {
                if !out.contains(&vk) {
                    out.push(vk);
                }
            }
            None => {
                trace(&format!("keycombo: 无法识别的键名 {tok:?}（组合 {s:?} 停用）"));
                return Vec::new();
            }
        }
    }
    if out.len() > 4 {
        trace(&format!("keycombo: 组合 {s:?} 超过 4 键，停用"));
        return Vec::new();
    }
    out
}

/// 组合此刻是否**全按住**（GetKeyState 逐键；空集恒 false）。
fn combo_held(keys: &[usize]) -> bool {
    !keys.is_empty() && keys.iter().all(|&vk| unsafe { GetKeyState(vk as i32) } < 0)
}

/// 除刚落下的 vk 外其余成员全按住（vk=组合完成键的入口判定）。
fn combo_held_except(keys: &[usize], vk: usize) -> bool {
    keys.contains(&vk)
        && keys
            .iter()
            .all(|&k| k == vk || unsafe { GetKeyState(k as i32) } < 0)
}

/// 杂修饰键守卫：ctrl/alt/shift/win 里不在任一组合成员集仍被按住的
///（组合外修饰=别的意图——AltGr 形态/系统组合，误入模态会吃掉宿主
/// 快捷键基座）。
fn stray_modifier_held(freq: &[usize], del: &[usize]) -> bool {
    for (vk, nm) in [(0x11usize, "ctrl"), (0x12, "alt"), (0x10, "shift"), (0x5B, "win"),
    ] {
        if freq.contains(&vk) || del.contains(&vk) {
            continue;
        }
        if unsafe { GetKeyState(vk as i32) } < 0 {
            trace(&format!("freq: 杂修饰键 {nm} 按住 → 拒入模态"));
            return true;
        }
    }
    false
}

/// 【八十五修·布防原语】Ctrl 抬起（或任意消费 ctrl 事件的路径）时
/// space 仍按住 → 布防 space_ctrl_armed：此后到的 space up 即使
/// GetKeyState 已无 Ctrl 也算「Ctrl+Space 组合曾成形」。
/// 【调频模态堵洞 2026-10-16 用户反馈】freq_modal_key 消费 ctrl 事件
///（模态进入/退出/重估的提前返回）时主分派的布防分支被跳过——
/// 「按住 Ctrl 有候选 → 模态激活 → 先松 Ctrl 后松 Space」序在
/// TestUp-only 宿主（跟打器类，space down 不可见）切不了中英
///（armed 没布上、ct0 已松）。两路共用本原语。
fn ctrl_up_arm_space(shared: &SharedRef, space_held: bool) {
    if space_held {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.space_ctrl_armed = true;
    }
}

/// 模态进入（组合完成时刻调用）：右键菜单未开 + 候选窗可见且有候选 →
/// 置共享旗标 + 推送窗口视图（提示行入场/序号强调淡入 + 行高 size_anim）。
/// 已激活时幂等返回 true（不重入）。
/// keys=完成的组合（物理按住探测用）；delete=true 进删词模态。
/// 【和弦语义·十三修】默认组合（freq=ctrl、del=ctrl+shift）下：Ctrl
/// 落下（freq 完成）→ 调频；再按 Shift（del 完成、删词优先）→ 删词；
/// Shift 先松 → 回调频（freq 仍完整）；Ctrl 松 → 退出——与旧版「按
/// 住 Ctrl + Shift 删词子模式」逐键同手感。两组合独立可录：单按住
/// del 组合（如 "alt"）直接进删词，不必先按调频键。
/// 杂修饰守卫在调用方（stray_modifier_held，需两组合成员集）。
fn freq_enter(shared: &SharedRef, keys: &[usize], delete: bool) -> bool {
    if crate::candwin2::cand_menu_open() {
        return false;
    }
    // 物理按住标记（tick 兜底轮询的资格证——纯 Test 注入宿主无物理态）
    let physical = keys
        .iter()
        .all(|&vk| unsafe { GetAsyncKeyState(vk as i32) as u16 & 0x8000 } != 0);
    let ok = {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        if g.freq_active {
            return true; // 已激活（Test/KeyDown 二次到达）——幂等
        }
        let visible = g.cand2.as_ref().map(|c| c.is_visible()).unwrap_or(false);
        let has_cands = g
            .last_show
            .as_deref()
            .map(|(c, _, _)| !c.is_empty())
            .unwrap_or(false);
        if !visible || !has_cands {
            return false;
        }
        g.freq_active = true;
        g.freq_delete = delete;
        g.freq_pick = None;
        g.freq_pick_text.clear();
        g.freq_ctrl_physical = physical;
        true
    };
    if ok {
        trace(&format!(
            "freq: 组合完成 → 进入{}模态",
            if delete { "删词" } else { "调频" }
        ));
        freq_view_apply(shared);
    }
    ok
}

/// 模态退出（按住键抬起 / tick 兜底 / 数字时窗已隐）：清旗标 + 推送
/// 视图（提示行收起 + 配色淡回 + 行高 size_anim 收拢）。
fn freq_exit(shared: &SharedRef) {
    let had = {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        let h = g.freq_active;
        g.freq_active = false;
        g.freq_delete = false;
        g.freq_pick = None;
        g.freq_pick_text.clear();
        h
    };
    if had {
        trace("freq: 松开按住键 → 退出调频模态");
        freq_view_apply(shared);
    }
}

/// 删词子模式切换（模态中 Shift 落下/抬起）：清拾起（拾起语义不跨
/// 子模式），推送视图（琥珀↔红强调切换）。
fn freq_set_delete(shared: &SharedRef, on: bool) {
    let changed = {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        let c = g.freq_active && g.freq_delete != on;
        if c {
            g.freq_delete = on;
            g.freq_pick = None;
            g.freq_pick_text.clear();
        }
        c
    };
    if changed {
        trace(&format!("freq: 删词子模式 = {on}"));
        freq_view_apply(shared);
    }
}

/// 共享逻辑态 → 窗口渲染态 + 手动同参 show（cand_menu_refresh 同款
/// take/show/put-back 骨架；show 全参数走让 size_anim 收放提示行）。
fn freq_view_apply(shared: &SharedRef) {
    let (active, del, pick, pick_text, last, skin, caret, alive) = {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        // 【流畅度二批 2026-11-07】组段镜像（SSF 帧钟降帧）+ last_show
        // Arc 化（clone=引用计数）
        let alive = g.comp_alive();
        (
            g.freq_active,
            g.freq_delete,
            g.freq_pick,
            g.freq_pick_text.clone(),
            g.last_show.clone(),
            g.skin.clone(),
            g.caret,
            alive,
        )
    };
    let mut cand2 = {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.cand2.take()
    };
    if let Some(c) = cand2.as_mut() {
        // 【流畅度二批 2026-11-07】组段镜像：show 前刷给窗口
        c.comp_alive.set(alive);
        c.set_freq_view(active, del, pick, &pick_text);
        if let Some((cands, raw, sel)) = last.as_deref() {
            // 渲染口径与打字帧一致：inline 开=真编码不画（模态期编码行
            // 由提示行占用——T8 铁律不破）
            let inline_on = skin
                .pointer("/skin/layout/inline_preedit")
                .or_else(|| skin.pointer("/layout/inline_preedit"))
                .or_else(|| skin.get("layout").and_then(|l| l.get("inline_preedit")))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let raw_disp: String = if !inline_on { raw.clone() } else { String::new() };
            c.show(cands, &raw_disp, &skin, caret.as_ref(), *sel);
        }
    }
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    match (g.cand2.take(), cand2) {
        (None, mine) => g.cand2 = mine,
        (Some(newer), Some(mut mine)) => {
            mine.hide();
            g.cand2 = Some(newer);
        }
        (Some(newer), None) => g.cand2 = Some(newer),
    }
}

/// 数字动作（模态中主排数字，Test 层调用）：
/// 删词模式 → cand_menu del（红闪塌缩 + 持久化）；调频模式 → 拾起/
/// 对调（cand_swap 滑动 + 持久化）/同号取消。对调后拾起跟随被调词
/// （链式调整）。窗已隐（组段收尾）→ 直接退出模态。
fn freq_digit(shared: &SharedRef, idx: usize) {
    let (active, del, pick, pick_text, page, raw) = {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        (
            g.freq_active,
            g.freq_delete,
            g.freq_pick,
            g.freq_pick_text.clone(),
            // 【流畅度二批 2026-11-07】last_show Arc 化：clone=引用计数，
            // 内层字段经 Deref 访问
            g.last_show.clone(),
            g.last_show.as_deref().map(|(_, r, _)| r.clone()).unwrap_or_default(),
        )
    };
    if !active {
        return;
    }
    let visible = {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.cand2.as_ref().map(|c| c.is_visible()).unwrap_or(false)
    };
    if !visible {
        freq_exit(shared);
        return;
    }
    // 【流畅度二批 2026-11-07】last_show Arc 化：不再按值解构——page 即
    // Arc 本体，候选列表经 page.0 访问（Deref）
    let Some(page) = page else {
        return;
    };
    if idx >= page.0.len().min(10) {
        return; // 越界（页内没那么多候选）：无视，模态保持
    }
    let text_j = page.0[idx].0.clone();
    if del {
        let old_page = page.0.clone();
        trace(&format!("freq: 删词 [{idx}]「{text_j}」"));
        if let Some(r) = crate::ipc::call(&serde_json::json!({
            "op": "cand_menu", "action": "del", "page_index": idx, "text": text_j, "raw": raw
        })) {
            if r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                unsafe { crate::candwin2::freq_result_refresh(&r, None, Some((idx, &old_page))); }
            } else {
                trace("freq: 删词未生效（候选不在页）");
            }
        }
        return;
    }
    match pick {
        None => {
            {
                let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                g.freq_pick = Some(idx);
                g.freq_pick_text = text_j.clone();
            }
            trace(&format!("freq: 拾起 [{idx}]「{text_j}」"));
            freq_view_apply(shared);
        }
        Some(p) if p == idx => {
            {
                let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                g.freq_pick = None;
                g.freq_pick_text.clear();
            }
            trace("freq: 同号取消拾起");
            freq_view_apply(shared);
        }
        Some(p) => {
            let text_i = if pick_text.is_empty() {
                page.0.get(p).map(|(t, _)| t.clone()).unwrap_or_default()
            } else {
                pick_text
            };
            trace(&format!("freq: 对调 [{p}]「{text_i}」↔ [{idx}]「{text_j}」"));
            if let Some(r) = crate::ipc::call(&serde_json::json!({
                "op": "cand_swap", "i": p, "j": idx, "text_i": text_i, "text_j": text_j
            })) {
                if r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                    // 拾起跟随被调词（现落于目标槽位 idx——链式继续调）
                    {
                        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                        g.freq_pick = Some(idx);
                        g.freq_pick_text = text_i;
                    }
                    unsafe { crate::candwin2::freq_result_refresh(&r, Some((p, idx)), None); }
                } else {
                    trace("freq: 对调未生效（候选不在页）");
                }
            }
        }
    }
}

/// 【候选窗交互收场自愈 2026-10-12·执行半】dispatch 入口调用（键入口
/// 安全上下文，非 wndproc）：交互（点击候选框/右键调频菜单）后第一键
/// 到达时，若组段活着——
/// 1) 焦点自愈：交互把 TSF 焦点抖成 NULL（GetFocus 失败）时键根本不
///    会进 dispatch（IME sink 不再收键）……能进 dispatch 说明键路在，
///    此处防御性复查：焦点为 NULL 且有最近焦点文档 → SetFocus 复活
///    （BUG①：空格/选重上屏失效的键路死支）。
/// 2) 锚点补探：一次 QueryCaret 刷新 g.caret/est（BUG③：调频+退格后
///    候选飘——菜单期间锚陈旧、刷新帧拿旧锚定位）。
pub fn cand_interact_recover_pending(shared: &SharedRef) {
    let pending = {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        if !g.cand_interact_pending {
            return;
        }
        g.cand_interact_pending = false;
        g.composing
    };
    if !pending {
        return; // 无组段：无键路/组段锚可救（正常态）
    }
    if in_edit_session() {
        return; // 会话重入期：不补（下一键还有机会——标记已清，防御放弃）
    }
    // 1) 焦点自愈：GetFocus 失败 = NULL → SetFocus 回最近焦点文档。
    let tm = thread_tm().or_else(|| {
        shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .thread_mgr
            .clone()
    });
    if let Some(tm) = tm {
        let cur = unsafe { tm.GetFocus().ok() };
        if cur.is_none() {
            let doc = shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .focus_doc_last
                .clone();
            if let Some(doc) = doc {
                trace("cand_interact: TSF 焦点为 NULL → SetFocus 回最近文档（键路自愈）");
                let _ = unsafe { tm.SetFocus(&doc) };
            }
        }
    }
    // 1.5) 【候选窗焦点矫正 2026-10-12】Win32 焦点落在候选窗/菜单
    //     owner（点击/菜单收场回落）→ 同线程 SetFocus 回记忆的宿主
    //     编辑窗（菜单打开时内部自弃——不打扰模态菜单）。
    //     【复活解耦 2026-10-12 二次】复活只看「前台仍在本线程」（菜
    //     单 owner/候选窗都在本线程=交互期恒真）——旧实现把复活挂在
    //     焦点归位结果上，菜单打开闸把复活连带挡死（用户实锤「右键
    //     虚线就没了」：菜单期复活从未跑过）。
    let same_thread = foreground_is_this_thread();
    if same_thread {
        let _ = win32_host_focus_restore();
    }
    // 2) 锚点补探（QueryCaret：有组段走组段末探针，无组段走 selection
    //    插入点——同一会话两条路都有）。
    let ctx = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .key_context();
    if let Some(ctx) = ctx {
        // 2.5) 【组段复活 2026-10-12】宿主在按下候选窗/菜单抢焦点时
        //     单方面杀组段（OnCompositionTerminated 只清句柄不清
        //     composing/preedit_last——会话与编码仍活）。重发当前预
        //     编辑：死/空句柄路=孤儿回收+全新 StartComposition（虚线
        //     原位回来）；活组段=幂等重写。用户规格「点击不该退出
        //     编码状态」：≤140ms 复活，肉眼近乎无感。
        if same_thread {
            let (composing, preedit, comp_alive) = {
                let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                (g.composing, g.preedit_last.clone(), g.composition.is_some())
            };
            // 【活组段不复活 2026-10-12 十一次】免激活菜单后组段恒活
            //——重发只会叠开第二组段。复活仅限句柄已死时。
            if composing && !preedit.is_empty() && !comp_alive {
                trace("cand_interact: 组段复活（重发预编辑·仅同步档）");
                // 【仅同步档 2026-10-12 三次】VSCode 崩溃实锤（0xC0000409
                // 两发同偏移）：菜单期同步会话被拒(0x8000FFFF)后降级异
                // 步排队——过期会话 1.2s 后在宿主拆家状态执行=闪退。复活
                // /补探绝不排队异步：被拒即在交互窗内重试（下一拍），
                // 窗口过期自然放弃。异步恢复会话=时间炸弹，全线禁用。
                // 【幽灵文档检测 2026-10-12 六次】会话「受理成功」≠写进
                // 真文档：菜单模态/收场风暴期 Notepad3 的文本仓对范围操
                // 作全程 0 字（全文空、Shift 双向 0 动=写蒸发）。以「会
                // 话跑完组段仍死」为准——交互窗内重试，安定后必成。
                let ghost_or_err = match run_session_sync_only(
                    &shared,
                    Op::ResurrectPreedit(preedit),
                    ctx.clone(),
                ) {
                    Err(_) => true,
                    Ok(()) => {
                        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                        g.composition.is_none()
                    }
                };
                if ghost_or_err {
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    if g.cand_interact_until
                        .is_some_and(|t| std::time::Instant::now() < t)
                    {
                        g.cand_interact_pending = true; // 交互窗内重试
                    }
                }
            }
        }
        // 锚点补探同样仅同步档（理由同上：异步过期会话=闪退炸弹）。
        if run_session_sync_only(&shared, Op::QueryCaret, ctx).is_err() {
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.cand_interact_until
                .is_some_and(|t| std::time::Instant::now() < t)
            {
                g.cand_interact_pending = true;
            }
        }
    }
}

/// 【键对劈开防线·2026-10-17】瞬态 Shift 闩锁对齐物理真值。
///
/// 病根（茧跟打自动发送实测，LL 键盘日志毫秒级实锤）：抢焦点型软件
/// 会在用户物理 Shift 的按下与抬起**之间**切换窗口焦点（跟打器打完
/// 一段自动发成绩：22:04:00.528 Shift↓@茧跟打 → .714 焦点抢去 QQ →
/// .811 Shift↑ 落进 QQ 线程）——本侧 sink 记了 down、up 永不到达 →
/// g.shift_down 永真 → vk_to_name 双保险（GetKeyState<0 ‖ 本位，
/// 见其 4228 注释）把回窗后所有键判成上档 →「Shift 锁死/切窗回来
/// 大写」，直到用户再物理点一次 Shift 才复位。
///
/// 修法：焦点边界（文档焦点事件 / TIP 激活 / 失活）把闩锁重播种为
/// GetAsyncKeyState 物理真值——异步态全局准确（无 GetKeyState 逐线
/// 程、32 位失真路径，与 1573 动效兜底同源），跨焦点边界的修饰键对
/// 本就无语义：仍按着=true（回窗首击照判上档，不丢功能），已松开
/// =false（劈开的悬挂 down 就此复位）。持久态（锁大写/中英模式/
/// caps 对齐）一概不碰；焦点世代内的 down/up 配对记账照旧（3251/
/// 3283）。shift_pending/space_ctrl_armed 等已有自愈链路的瞬态不
/// 在此清（防线收敛到实锤病根，避免误伤五十五修宽限窗内的单击
/// Shift 切换）。
fn sync_shift_latch(shared: &SharedRef) {
    let down = unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000 } != 0;
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    if g.shift_down != down {
        trace(&format!(
            "shift latch 重播种: {} → {}（键对劈开防线）",
            g.shift_down, down
        ));
        g.shift_down = down;
    }
}

fn handle_set_focus(
    shared: &SharedRef,
    pdimfocus: Option<&ITfDocumentMgr>,
    pdimprevfocus: Option<&ITfDocumentMgr>,
) -> Result<()> {
    // 【键对劈开防线·2026-10-17】置于全部守卫/去抖之前：130ms 级的
    // 抢焦点往返（去回循环）恰好落在 200ms 风暴去抖窗内，守卫之后
    // 就漏了。任何文档焦点事件（含去抖跳过、交互守卫短路路径）都
    // 先把闩锁对齐物理真值。
    sync_shift_latch(shared);
    crate::candidate_ui::reset();
    // pdimfocus：冲销目标兜底用（Excel 第三次声明 prev=NULL，四修
    // 实锤 prev_ctx=None 绕过冲销分支直通清理杀组段——焦点 ctx 即
    // 组段所在文档，用它跑保组段判定）。
    // 【交互守卫】鼠标悬停在候选窗上 = 用户正在拖拽/右键固定。
    // 点击候选窗会让宿主连发 docmgr 焦点事件（实测点击即触发
    // OnSetFocus）——此刻绝不能清组段/隐藏候选窗（表现为「点击
    // 后候选框消失、拖拽刚按住就断」）。真失焦时鼠标不在候选窗
    // 上，正常走清理路径。
    {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        if g.cand2.as_ref().map(|c| c.is_mouse_over()).unwrap_or(false) {
            trace("OnSetFocus: 鼠标在候选窗上——交互中，跳过清理");
            return Ok(());
        }
    }
    // 【右键菜单免死金牌 2026-10-07】菜单 owner 抢前台触发本回调——
    // 此刻清引擎会话/收窗=「调频动作必失败+候选消失」（真机快照
    // session.raw="" cands=0 实锤）。菜单秒级模态，收场后焦点回原
    // 宿主，一切如常。
    if crate::candwin2::cand_menu_open() {
        trace("OnSetFocus: 右键菜单打开中——跳过清理（免死金牌）");
        return Ok(());
    }
    // 【候选窗交互宽限 2026-10-12】点击/右键菜单收场后短窗内的焦点
    // 事件仍可能是交互连带的迟到尾巴（鼠标已离开/菜单已关，上面两
    // 守卫不覆盖）。组段活着=用户还在打字，交互刚结束绝无真切换——
    // 按抖动处理保组段；无组段时照常走清理（无组段可杀，幂等）。
    {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        if g.composing
            && !g.preedit_last.is_empty()
            && g.cand_interact_until
                .is_some_and(|t| std::time::Instant::now() < t)
        {
            trace("OnSetFocus: 候选窗交互宽限内（组段活）——按抖动保组段跳过");
            return Ok(());
        }
    }
    // 【交互后焦点自愈·记录 2026-10-12】非空焦点文档留档：候选窗点击
    // 把 TSF 焦点抖成 NULL 时（键不再路由=上屏失效），交互收场检测
    // 后 SetFocus 回这个文档复活键路。
    if let Some(f) = pdimfocus {
        shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .focus_doc_last = Some(f.clone());
    }
    // 【Excel 单元格首键 2026-09-12】Excel cell editor 在组段 SetText 后
    // **即时**（trace 实测 4ms）重发 OnSetFocus——此前走到「旧文档冲销」
    // 把 preedit 冲销：Excel 对 EndComposition 的反应是把当前文本定格
    // 提交（首键字母 'd' 落格上屏，第二键才重新组段）。docmgr 身份比较
    // 无效（Excel 每次声明传新建对象，首版修复实锤未命中）。
    // 【时窗判定移除 2026-09-12 六修】二修的 80ms 组段时窗在五修选区
    // 判定就位后成为冗余，且误伤真实切格：顶屏上屏后立刻 Tab/回车切
    // 格（键盘流 <80ms 完全可达）被时窗吞掉清理——组段状态滞留旧格、
    // est 不重置，新格锚全程被 dx<-300 拦（trace 实锤 est 卡 1194 真
    // 实 888，候选「乱跳」）。选区判定独挑大梁：抖动（选区在段内，
    // 4ms/256ms 两型均命中）保组段；切格/切窗（选区离段）冲销。
    let same_doc = matches!((pdimfocus, pdimprevfocus), (Some(f), Some(p)) if f == p);
    if same_doc {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        if g.composing && !g.preedit_last.is_empty() {
            trace("OnSetFocus: 同文档重复声明（宿主抖动）——保组段跳过");
            return Ok(());
        }
    }
    let (composing, preedit) = {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        // 【焦点代际 2026-09-09】真实焦点事件到达即 +1：此前请求的
        // 在途编辑会话（异步档排队中）执行时代际不符即被丢弃——
        // 否则会把组段/文字写进旧焦点文档（切窗竞态残余）。
        g.focus_epoch += 1;
        // 【四十一修】键路由上下文随代际失效（切窗/切标签后新键重记）。
        g.last_key_ctx = None;
        // 【Esc 撤回光标范围 2026-11】光标探测缓存随焦点失效——新
        // 焦点的可编辑性未知，下次空态 Esc 重新探测（esc_caret_ok
        // 注记）。焦点回调里只清缓存不探测（绝不在此起 edit
        // session，见下方 Chromium 死锁注记）。
        g.esc_caret_ok = None;
        (g.composing, g.preedit_last.clone())
    };
    // 【焦点风暴去抖 2026-09-08】QQ 实测 40ms 内连发 8 次
    // OnSetFocus（宿主内部焦点抖动）——每次 spawn 线程+focus
    // 管道+抢锁，与打字键路径竞争 → 打字卡顿（用户实测「打着
    // 打着会卡」，trace 实锤风暴时段）。无组段（composing=
    // false 且 preedit 空）时这些全是幂等空操作：200ms 内已
    // 处理过一次的直接跳过。有组段永不去抖（冲销必须执行）。
    if !composing && preedit.is_empty() {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        let skip = g
            .focus_idle_at
            .is_some_and(|t| now.duration_since(t).as_millis() < 200);
        if !skip {
            g.focus_idle_at = Some(now);
        }
        drop(g);
        if skip {
            trace("OnSetFocus: 无组段+200ms 内已处理 → 风暴去抖跳过");
            return Ok(());
        }
    }
    trace(&format!(
        "OnSetFocus: composing={composing} preedit='{}' prev={:?}",
        preedit,
        pdimprevfocus.is_some()
    ));
    // 【五十五修·切换尾迹宽限 2026-09-23】候选窗「切窗后首键闪一下」
    // 根因（多记事本/资源管理器实锤，trace+像素抓帧对齐）：
    // 切回窗口后首键建组段显候选，宿主紧跟着补发上一轮切换的尾巴
    // 事件（OnCompositionTerminated + 二次 OnSetFocus，RichEditD2DPT/
    // DirectUI 异步布局典型）——旧路径把它当真切换：CommitFocusRevoke
    // 冲销组段 + foc:E hide_now 藏窗，下一键重组段候选重现=整窗消失
    // 又重现。判据：真切换的焦点事件必然在最后击键**之前**（人不能
    // 对未聚焦的窗口打字）；键后 150ms 内到达的焦点事件必是尾迹/抖
    // 动。此时组段活=它就是首键刚建的那个（在新文档里），冲销它正
    // 是闪窗元凶——短路整个 A~F（冲销/清理/藏窗全跳），复用三修
    // （2026-09-12）已验证的「保组段短路」模式。真切换场景此分支
    // 不可能命中（键至少在切窗前数百 ms）。
    if composing && !preedit.is_empty() && {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.last_key_at
            .is_some_and(|t| t.elapsed().as_millis() < 150)
    } {
        trace("foc: 打字宽限——键后150ms内的焦点尾迹，跳过冲销藏窗（五十五修）");
        return Ok(());
    }
    // 1) 旧文档上冲销提交：显式 prev ctx；【焦点回调绝不排队异步
    //    session】Chromium 系应用在点击/焦点切换期持内部锁，异步
    //    edit session 的排队回调需要宿主 UI 线程泵消息执行——VSCode
    //    实测死锁冻结（主进程「未响应」，冻结取证：所有线程栈无
    //    hufu 帧、trace 止于 grant(异步档)，DLL 无阻塞调用但宿主
    //    已锁死）。同步档被拒（E_UNEXPECTED/TF_E_SYNCHRONOUS）即
    //    放弃提交——切焦点丢半个未成词，不可拿宿主冻结换。
    if composing && !preedit.is_empty() {
        let raw_last = {
            let g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.raw_last.clone()
        };
        // 【失焦编码冲销 2026-09-07】兜底提交只保「中文形态」preedit
        //（整句/成词显示文本）；编码字母形态（preedit==raw，顶屏
        // 进行中）原样 commit 会把字母写进旧单元格（WPS 表格实测：
        // A1 打 d 点 B2，A1 出字母 d）——改为冲销组段（清空不写）。
        let is_code_form = !raw_last.is_empty() && preedit == raw_last;
        // 【五修补 2026-09-12】Excel 第三次声明 prev=NULL（trace 实锤
        // composing=true prev=false 紧跟第二次之后 3ms）——prev_ctx=None
        // 绕过冲销分支，清理直通把组段杀掉。兜底：prev 缺席时用**焦点
        // ctx**（即组段所在文档）跑同款判定——选区在段内=抖动保组段；
        // 真切换时组段与选区分属两文档，跨文档 Compare 失败按保守处理
        // （保组段），悬挂的旧段由宿主按契约终止（原路径本也冲销不了）。
        let prev_ctx = pdimprevfocus
            .and_then(|d| unsafe { d.GetTop().ok() })
            .or_else(|| pdimfocus.and_then(|d| unsafe { d.GetTop().ok() }));
        trace("foc: A 取ctx");
        if let Some(ctx) = prev_ctx {
            // 编码形态走焦点冲销专用变体（选区在段内=抖动保组段）；
            // 中文形态照旧落词（切窗保词语义不变）。
            if is_code_form {
                {
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.focus_revoke_kept = false;
                }
                let _ = run_session_sync_only(shared, Op::CommitFocusRevoke, ctx);
                let kept = {
                    let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.focus_revoke_kept
                };
                if kept {
                    // 【三修补 2026-09-12】EditSession 内已判定保组段——
                    // 整个焦点处理短路：B~F 的清理（丢组段句柄/清 composing
                    // /藏候选窗）全部跳过，否则照样把组段杀掉（三修实测：
                    // session 保住了、清理照跑、's' 仍悬挂上屏）。
                    trace("foc: 抖动保组段——短路清理，组段继续");
                    return Ok(());
                }
            } else {
                let _ = run_session_sync_only(shared, Op::Commit(preedit.clone()), ctx);
            }
        }
    }
    trace("foc: B commit完");
    // 2) 引擎会话清零：focus 上报挪到工作线程（fire-and-forget）。
    //    【VSCode 冻结事故】此前在焦点回调里同步 ipc::call——server
    //    端 dispatch 持全局 Host 锁，任何长操作（如切方案重装整句）
    //    排队期间该请求悬死；客户端 read_exact 无超时 → UI 线程永久
    //    冻结（实测「点击候选框应用未响应」）。focus 响应本就无需
    //    读取，丢弃安全。焦点切换到下次按键至少隔数百 ms，管道
    //    ms 级延迟不构成竞态。
    // 【焦点模式同步 2026-09-11】中英切换是 server 全局会话态，
    // 其他进程（如 QQ）切走后本进程缓存 g.chinese 即失同步——
    // 焦点切换是拉齐的唯一时机。Shared 含 COM 原始指针不可跨
    // 线程 → worker 经 CHINESE_SYNC 原子中转，下一次 dispatch
    // （UI 线程）懒应用（焦点到首键间隔数百 ms，管道 ms 级）。
    crate::module_lifetime::spawn_ipc(|| {
        // 【急切同步+防陈旧 2026-10-14】先快照落盘序号再发 focus：回执
        // 到手时若序号已前进（期间用户切换了中英），这份回执就是陈旧
        // 值，应用侧作废。存好即 PostMessage defer 窗立即应用（不等下
        // 一键——切窗后牌面要马上对）。
        let seq0 = MODE_SEQ.load(std::sync::atomic::Ordering::Acquire);
        if let Some(resp) = ipc::call(&serde_json::json!({ "op": "focus" })) {
            let zh = resp
                .pointer("/state/chinese")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            CHINESE_SYNC.store(if zh { 1 } else { 2 }, std::sync::atomic::Ordering::Release);
            SYNC_SEQ.store(seq0, std::sync::atomic::Ordering::Release);
            crate::langbar::post_mode_sync();
        }
    });
    trace("foc: C spawn完");
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        trace("foc: D 拿锁");
        g.composition = None; // 死组段句柄必须丢，后续走全新 StartPreedit
        g.composing = false;
        // 失焦残留拦截：focus op 异步清 server session，窗口期内
        // 补显 timer/轮询拿旧 raw 在新焦点重建组段——记快照拦同码。
        if !g.raw_last.is_empty() {
            g.stale_raw = g.raw_last.clone();
            g.stale_raw_until = Some(std::time::Instant::now());
        } else {
            g.stale_raw.clear();
            g.stale_raw_until = None;
        }
        g.raw_last.clear();
        g.preedit_last.clear();
        // 【切格 est 重置 2026-09-12 七修】切格/切窗后旧格 est 全失效
        //（滞留会让新格首键用旧位置显示，且新格真实帧被 dx 上限拦
        // 截——trace 实锤 est 卡旧格 1080 真实 1896，dx=816 >800 拦
        // 死，候选乱跳到差值缩小才放行）。归零=强制靠真实帧/系统插
        // 入符重建基线；est_line_h 保留（行高学习值可跨格复用）。
        g.caret_est_x = 0;
        g.caret_est_y = 0;
        g.caret_est_wrap = 0;
        g.caret_est_last_raw = 0;
        // 【三十八修补】切窗重置校准采样点为哨兵；unit_w 保留（同宿主
        // 的字宽是稳定属性，跨窗可复用）。
        g.caret_est_cal_raw = -1;
        g.caret_est_cal_x = 0;
        g.aux_active = false; // 【反查退格】焦点切换：server 会话已清，aux 态作废
        g.skin_stale = true; // 新焦点重新拉皮肤（也许用户刚改）
        // 【焦点重置·三十三修】跨焦点抹掉全部位置/渲染记忆——「换窗口
        // =全新开始，无任何遗留」（用户定稿）。g.caret 不清则新窗口
        // 首帧锚点查询失败时候选出现在上一个窗口的光标位置；last_show
        // 不清则失焦瞬间的动画 tick 会用旧窗口内容复渲染（复活窗）。
        g.caret = None;
        g.last_show = None;
        g.cand_sig_last = String::new();
        g.suppress_pending = false;
        g.suppress_since = None;
        g.entered_late = false;
        g.commit_cjk1 = false; // 【三十四修】跨焦点配对无效
        g.cand_shown_this_segment = false;
        g.wps_caret_prev = None;
        g.wps_settle_start = None;
        if let Some(c) = g.cand2.as_mut() {
            c.hide_now();
            c.focus_reset();
        }
        trace("foc: E hide完");
        // 【UWP 失焦收候选】沉浸式宿主（Store/UWP/搜索框）的候选由
        // server 代画或宿主 UIElement 画——本地 cand2 关不到
        // 它。失焦即收尾代画通道（用户定稿：UWP 失焦/失光标就关
        // 候选）。fire-and-forget：焦点回调绝不等待管道。
        if g.cand_ui_active {
            let host_draws = g.cand_ui_host_draws;
            let ui_id = g.cand_ui_id;
            g.cand_ui_active = false;
            g.cand_ui_host_draws = false;
            g.cand_ui = None;
            drop(g);
            if host_draws {
                let mgr = shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .thread_mgr
                    .as_ref()
                    .and_then(|tm| {
                        tm.cast::<windows::Win32::UI::TextServices::ITfUIElementMgr>()
                            .ok()
                    });
                if let Some(m) = &mgr {
                    let _ = unsafe { m.EndUIElement(ui_id) };
                }
            } else {
                crate::module_lifetime::spawn_ipc(|| {
                    let _ = ipc::call(&serde_json::json!({ "op": "cand_hide" }));
                });
            }
        }
    }
    trace("foc: F 返回前");
    Ok(())
}

// 【Caps 补偿·全局原子 2026-10-12 二次 → 十六修 2026-10-13】复检线程
// 已随打字路径注入一并移除；留存的是结算计数（进程级原子钟，unix
// ms）与魔法标记。GEN/BUSY 随复检线程下岗。
/// 合成 Caps 翻转键的 dwExtraInfo 魔法标记（"HUFU"）——键入口只吞
/// 带标记的合成事件，真实用户快击永不被时间窗误吞（用户实锤）。
const CAPS_FIXUP_MAGIC: usize = 0x4855_4655;

// ── 【补偿结算制 2026-10-13】大写位卡 ON 根治 ──────────────────────
// 旧「查后翻」竞态（EmEditor/WPS 实锤 trace 1791911730457 窗）：补偿
// 对注入输入队列后，系统大写位要等宿主消息循环消化那对键才翻转——
// 按键预处理重的宿主（WPS/EmEditor）消化慢，150ms 延时复检线程读到
// 滞后旧态「仍 ON」→ 再补一对 → 多对补偿净翻转 = 大写位卡 ON → 后
// 续字母被宿主按大写形态送出（D 泄漏）→ 组段空 → caps 落空组段变
// 模式键 → 锁定大写奇偶乱（「再按也切不回」）。Notepad3 类轻宿主毫
// 秒级消化 → 复检恒读 OFF 无事——「不同软件行为不一」的根源。
// 修法：**任一时刻最多一对在飞**。注入计数（INJ）在 caps_synth_flip
// 里 +1；消化计数（SEEN）在键入口魔法标记 down 直通时 +1。只有
// INJ==SEEN（全部落地）才允许注入下一对——在飞未落地时读到的 ON
// 是滞后假象，等下一拍；真卡 ON（灯常亮）等落地后复检照修不误。
// 陈旧保护：在飞超 1.5s 视为丢失（宿主没回送魔法 down——AppContainer
// 键路改道等），SEEN 对齐 INJ 解除武装，防复检永久瘫痪（灯常亮漏修
// 回归）。
static CAPS_PAIR_INJ: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static CAPS_PAIR_SEEN: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static CAPS_PAIR_INJ_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 【十六修·翻转沿状态机 2026-10-13】上一拍引擎 caps_lock 快照（-1=
/// 未见/0=off/1=on）。合成补偿对只在锁大写进出翻转沿且物理位不一致
/// 时注入一次；打字路径（选重/功能 caps）零注入——WPS/EmEditor 的
/// 物理键监听层会被与真键交错的合成对搅乱，把下一个物理字母在 TSF
/// 之前截走（直插大写/蒸发→D 连环，用户对照实锤；QQ/记事本无此
/// 监听不受害）。
static CAPS_PREV_LOCK: std::sync::atomic::AtomicI8 = std::sync::atomic::AtomicI8::new(-1);
/// 在飞对子最宽存活（ms）——超时按丢失结算（见上）。
const CAPS_PAIR_STALE_MS: u64 = 1500;

fn caps_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 在飞补偿对是否已全部落地（含超时丢失对齐——纯判定，单测覆盖）。
fn caps_pairs_settled(now_ms: u64) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let inj = CAPS_PAIR_INJ.load(Relaxed);
    let seen = CAPS_PAIR_SEEN.load(Relaxed);
    if inj == seen {
        return true;
    }
    // 在飞超时：宿主没回送魔法 down（键路改道/标记被剥）——按丢失
    // 结算，对齐计数解除武装（宁可多等一拍，不可永久瘫痪）。
    let inj_at = CAPS_PAIR_INJ_AT.load(Relaxed);
    if inj_at != 0 && now_ms.saturating_sub(inj_at) > CAPS_PAIR_STALE_MS {
        CAPS_PAIR_SEEN.store(inj, Relaxed);
        return true;
    }
    false
}

/// 结算守卫下的定向对齐：物理大写位与期望态不一致、且无在飞对子时，
/// 合成一对把位翻到位（灯=状态可见）。返回 true=已注入。
/// 【十六修】仅锁大写翻转沿调用——打字路径零注入（选重/功能 caps
/// 不再补偿：合成对与物理键流交错正是 WPS/EmEditor 真 d 被截走的
/// 根因，用户对照实锤）。
fn caps_synth_align(now_ms: u64, desired_on: bool) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    // 【急停开关】旗标文件存在 = 合成对彻底关闭（诊断对照用，热生效）。
    if std::path::Path::new(r"C:\ProgramData\HuFu\caps-no-pair").exists() {
        return false;
    }
    let bit_on = (unsafe { GetKeyState(VK_CAPITAL.0 as i32) } & 1) != 0;
    if bit_on == desired_on {
        return false; // 已对齐，无事可做
    }
    if !caps_pairs_settled(now_ms) {
        return false; // 在飞对子未落地：防叠加注入（翻当前态，叠加净翻错向）
    }
    caps_synth_flip();
    CAPS_PAIR_INJ.fetch_add(1, Relaxed);
    CAPS_PAIR_INJ_AT.store(now_ms, Relaxed);
    true
}

// ═══ 十七修·Caps 物理拦截（LL 钩子·灯根治）2026-10-13 ═══
// 物理_caps 在驱动层翻转系统大写位+灯，TSF 吞键拦不住（十次~十六修
// 定案：合成对补偿与真键流交错会毒死 WPS/EmEditor 的物理键记账，把
// 下一个真字母在 TSF 之前截走）。根治=让翻转**根本不发生**：
// WH_KEYBOARD_LL 拦下「组段在身」的物理 Caps down/up——系统位/灯不
// 动；同拍 SendInput 一对带 "HUFV" 标记的 F24 虚键（无翻转语义、无
// 字符翻译）走正常输入路，dispatch 入口改姓 capslock，引擎照常选重。
// 空组段一律放行真键：锁定大写进出/英文态/其他输入法/游戏全走物理
// 路径，灯天然=状态，零补偿零注入。守卫：焦点进程=本进程（全局钩
// 子只管自家）、急停旗标 caps-no-hook。
const CAPS_VIRT_VK: u16 = 0x87; // VK_F24：无主使用、无字符翻译
const CAPS_VIRT_MAGIC: usize = 0x4855_4656; // dwExtraInfo 标记 "HUFV"
static CAPS_LL_HOOK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static CAPS_LL_PUMP_ALIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// 本按压已拦 down → 配对物理 up 与按住重复 down 一并拦（防孤儿
/// up/重复 down 扰宿主记账或漏成第二次引擎事件）。
static CAPS_LL_BLOCKED_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// 【回调零锁 2026-10-13】钩子回调绝不能碰 Shared 互斥锁（UI 线程持锁
/// 做引擎管道调用时回调一阻塞=全系统输入管线卡顿——用户实锤 EmEditor
/// 「反应速度变得很慢」）。组段在身/caps有映射 由 UI 线程在引擎响应
/// 同步点写这两个原子快照，回调只读原子。
static CAPS_SNAP_COMP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static CAPS_SNAP_MAPPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// 泵线程 id（回调里 PostThreadMessage 转交注入——**绝不**在 LL 回调
/// 内直接 SendInput（输入注入自嵌套=系统输入队列串行化，禁手）。
static CAPS_PUMP_TID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// 泵线程私有消息：执行 F24 虚键注入。
const CAPS_WM_VIRT: u32 = 0x8000 + 0x31; // WM_APP+0x31
/// 【WPS extra 丢失·闩锁认领 2026-10-13】实测 WPS（CUAS/AIMM 混合宿
/// 主）把注入键的 dwExtraInfo 在其键路由中**丢弃**——F24 对到站恒
/// extra=0x0（8 次拦截↔8 对到站 1:1 配对，1-7ms），魔法标记识别在
/// WPS 永远失败=「有候选按 caps 没反应」的最终根因。EmEditor 则 extra
/// 完整存活。改闩锁计数认领：注入前 +2（down+up 各认领一次），到站
/// 认领时 -1；魔法标记保留做零成本双保险。宿主只吃 down 丢 up 会积
/// 压 → 钳位 8 清零（非时间窗，纯计数）。
static CAPS_VIRT_PENDING: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// 【2026-11 安全阀】急停旗标缓存（文件 C:\ProgramData\HuFu\caps-no-hook 由
/// UI 线程 1s 节流刷新到本原子；LL 回调只读原子，绝不做文件 IO）。
static CAPS_KILL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static CAPS_KILL_CHECK_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// UI 线程视角刷新快照（须持 Shared 锁调用；回调永不调此）。
fn caps_snap_refresh(g: &Shared) {
    // 【2026-11 安全阀】急停旗标 1s 节流刷新：**绝不放进 LL 回调**——回调里做
    // 文件 IO 会阻塞全系统键路（撞 LowLevelHooksTimeout，系统静默摘钩）。
    {
        use std::sync::atomic::Ordering;
        // 【2026-11-02 复审】墙钟换成进程内单调时钟：校时/休眠唤醒回拨后
        // saturating_sub 会一直是 0，刷新被永久跳过（急停旗标失效）。
        let now_ms = raw_fs_cache_now_ms();
        if now_ms.saturating_sub(CAPS_KILL_CHECK_MS.load(Ordering::Relaxed)) >= 1000 {
            CAPS_KILL_CHECK_MS.store(now_ms, Ordering::Relaxed);
            CAPS_KILL.store(
                std::path::Path::new(r"C:\ProgramData\HuFu\caps-no-hook").exists(),
                Ordering::Release,
            );
        }
    }
    let comp = g.composition.is_some() || g.composing || !g.raw_last.is_empty();
    let mapped = g.keymap.contains_key("capslock") || g.keymap_idle.contains_key("capslock");
    CAPS_SNAP_COMP.store(comp, std::sync::atomic::Ordering::Release);
    CAPS_SNAP_MAPPED.store(mapped, std::sync::atomic::Ordering::Release);
}

/// 拦截门（纯逻辑，单测覆盖）：组段在身且 caps 有映射才虚拟化。
fn caps_hook_gate(composition_active: bool, caps_mapped: bool) -> bool {
    composition_active && caps_mapped
}

/// 拦截门（现场版）：急停旗标 + 焦点进程=本进程 + gate（原子快照，
/// 零锁零阻塞——回调全系统键路，微秒级必须）。
fn caps_hook_should_virtualize() -> bool {
    // 【2026-11 安全阀】只读缓存原子（文件检查已挪到 UI 线程 1s 节流刷新）——
    // LL 回调坐在全系统键路上，任何文件 IO/锁都可能把整机输入拖死。
    if CAPS_KILL.load(std::sync::atomic::Ordering::Acquire) {
        return false; // 急停：全部放行物理键
    }
    // 焦点在本进程才管（LL 钩子全局回调，别家按键不碰）。
    let fh = fg_focus_hwnd();
    if fh.0.is_null() {
        return false;
    }
    let mut pid: u32 = 0;
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(fh, Some(&mut pid));
    }
    if pid != std::process::id() {
        return false;
    }
    caps_hook_gate(
        CAPS_SNAP_COMP.load(std::sync::atomic::Ordering::Acquire),
        CAPS_SNAP_MAPPED.load(std::sync::atomic::Ordering::Acquire),
    )
}

/// 注入 F24 虚键对（down+up，HUFV 标记）。
fn caps_virt_send() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY,
    };
    let mk = |up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(CAPS_VIRT_VK),
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() },
                time: 0,
                dwExtraInfo: CAPS_VIRT_MAGIC,
            },
        },
    };
    let arr = [mk(false), mk(true)];
    // 闩锁记账：down+up 各一票（WPS 丢 extra，认领全靠它；魔法标记
    // 仅 EmEditor 类宿主存活）。积压异常（宿主半途丢事件）钳位清零。
    if CAPS_VIRT_PENDING.load(std::sync::atomic::Ordering::SeqCst) > 8 {
        CAPS_VIRT_PENDING.store(0, std::sync::atomic::Ordering::SeqCst);
    }
    CAPS_VIRT_PENDING.fetch_add(2, std::sync::atomic::Ordering::SeqCst);
    unsafe {
        SendInput(&arr, std::mem::size_of::<INPUT>() as i32);
    }
}

/// LL 键盘钩子回调：非 caps 键零开销直通；物理 caps 过门则拦+虚键。
unsafe extern "system" fn caps_ll_proc(
    code: i32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, KBDLLHOOKSTRUCT, LLKHF_INJECTED,
    };
    if code < 0 {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    // 【十八修b 2026-11-07】自家注入对（MAGIC 标记）在 LL 层整吞：
    // keybd_event 的驱动翻转（物理位+灯）在进 LL 前已完成=注入目的
    // 已达；键事件继续广播只会被引擎 TestDown 再消费一次（caps_lock
    // 连翻=「灯熄后变大写英文」事故，trace 1794047271537 同毫秒双行
    // 铁证：consumed=true 消费在前、消息层吞在后拦不住）。down 记
    // SEEN——原消息层结算计数移此（LL 吞后消息层看不到注入对）。
    if kb.vkCode == 0x14 && kb.dwExtraInfo == CAPS_FIXUP_MAGIC {
        if wparam.0 == 0x0100 || wparam.0 == 0x0104 {
            CAPS_PAIR_SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        return LRESULT(1);
    }
    if kb.vkCode == 0x14 && (kb.flags & LLKHF_INJECTED).0 == 0 {
        let is_down = wparam.0 == 0x0100 || wparam.0 == 0x0104; // (SYS)KEYDOWN
        let is_up = wparam.0 == 0x0101 || wparam.0 == 0x0105; // (SYS)KEYUP
        if is_down {
            if CAPS_LL_BLOCKED_DOWN.load(std::sync::atomic::Ordering::SeqCst) {
                return LRESULT(1); // 本按压按住重复：一并吞（不二次选重）
            }
            if caps_hook_should_virtualize() {
                CAPS_LL_BLOCKED_DOWN.store(true, std::sync::atomic::Ordering::SeqCst);
                // 转交泵线程异步注入——LL 回调内 SendInput 是禁手
                //（输入注入自嵌套）；**打点也只许在泵侧做**——trace()
                // 内含文件互斥+磁盘写，UI 线程持锁刷日志时回调一阻塞就
                // 撞 LowLevelHooksTimeout（微软文档：回调超时系统静默
                // 摘钩，全系统键路），拦截打点挪到泵的 CAPS_WM_VIRT 处。
                let tid = CAPS_PUMP_TID.load(std::sync::atomic::Ordering::SeqCst);
                if tid != 0 {
                    unsafe {
                        // 【lint 2026-10-26】fire-and-forget：泵线程不在/
                        // 已退属既定降级路径，显式丢弃返回值。
                        let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                            tid,
                            CAPS_WM_VIRT,
                            windows::Win32::Foundation::WPARAM(0),
                            windows::Win32::Foundation::LPARAM(0),
                        );
                    }
                }
                return LRESULT(1);
            }
        } else if is_up {
            if CAPS_LL_BLOCKED_DOWN.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return LRESULT(1); // 配对 up 同拦（宿主只见完整虚键故事）
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// 安装（幂等）：cap 有映射即装。泵线程装钩子并 GetMessage 循环——
/// LL 回调在本线程执行；系统级其余键开销=一次函数调用。
fn caps_hook_install() {
    if CAPS_LL_PUMP_ALIVE
        .swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    std::thread::spawn(|| {
        unsafe {
            use windows::Win32::System::Threading::GetCurrentThreadId;
            CAPS_PUMP_TID.store(GetCurrentThreadId(), std::sync::atomic::Ordering::SeqCst);
            use windows::Win32::System::LibraryLoader::{
                GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
            };
            use windows::Win32::UI::WindowsAndMessaging::{SetWindowsHookExW, WH_KEYBOARD_LL};
            // 用回调自身地址取本 DLL 模块句柄（FROM_ADDRESS 语义）。
            let mut hmod = windows::Win32::Foundation::HMODULE(std::ptr::null_mut());
            let _ = GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                windows::core::PCWSTR(caps_ll_proc as *const () as usize as *const u16),
                &mut hmod,
            );
            match SetWindowsHookExW(WH_KEYBOARD_LL, Some(caps_ll_proc), hmod, 0) {
                Ok(h) => {
                    CAPS_LL_HOOK.store(h.0 as usize, std::sync::atomic::Ordering::SeqCst);
                    crate::tsf::trace("capsll: LL 钩子就位（cap 映射在身）");
                }
                Err(_) => {
                    crate::tsf::trace("capsll: SetWindowsHookExW 失败 → 灯方案降级（物理放行）");
                    CAPS_LL_PUMP_ALIVE.store(false, std::sync::atomic::Ordering::SeqCst);
                    return;
                }
            }
            // 泵消息——LL 回调在本线程消息循环里被调起；虚键注入也从
            // 这里出（回调只投递，不在回调内 SendInput）。
            let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
            while windows::Win32::UI::WindowsAndMessaging::GetMessageW(
                &mut msg,
                None,
                0,
                0)
            .as_bool()
            {
                if msg.message == CAPS_WM_VIRT {
                    // 拦截打点在泵侧落盘（回调内禁 I/O——文件互斥+磁盘写
                    // 会阻塞全系统键路，见 LowLevelHooksTimeout 摘钩）。
                    crate::tsf::trace("capsll: 拦物理Caps(组段在身) → 泵侧注入虚键（系统位/灯不动）",
                    );
                    caps_virt_send();
                    continue; // 线程消息：不翻译不派发
                }
                let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
                let _ = windows::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
            }
        }
    });
}

/// 合成一对 Caps 翻转（带魔法标记；调用方须过 caps_synth_align 结算
/// 守卫——翻转是「翻当前态」，叠加注入会净翻错向）。【十七修后仅
/// 锁大写翻转沿对齐在用；选重路径零注入。】
fn caps_synth_flip() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        keybd_event, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_CAPITAL,
    };
    unsafe {
        keybd_event(VK_CAPITAL.0 as u8, 0x3A, KEYBD_EVENT_FLAGS(0), CAPS_FIXUP_MAGIC,
        );
        keybd_event(VK_CAPITAL.0 as u8, 0x3A, KEYEVENTF_KEYUP, CAPS_FIXUP_MAGIC);
    }
}


// ── 【候选窗焦点矫正 2026-10-12】──────────────────────────────
// 事实（trace 1791748399 Notepad3 实录）：左键点候选窗后
// GetGUIThreadInfo(0).hwndFocus = HuFuCandWin2 —— Win32 焦点落在
// 候选窗上（NOACTIVATE 只挡前台激活，挡不住同前台线程的焦点转移；
// 右键菜单 owner SetForegroundWindow + TrackPopupMenu 模态收场后
// 焦点同样回落到本线程顶层的候选窗）。三联后果同源：
// ① 宿主编辑窗失焦 → CUAS 杀组段（预编辑虚线消失=「退出编码态」）；
// ② 锚链拿候选窗当「焦点窗」→ 真光标矩形被判窗外垃圾拒收 → 落
//   标准链陈旧锚 → 候选窗大跳（飘/下移）；
// ③ 键路由进候选窗（IME sink 收不到键=左键死支）。
// 矫正四招（不变量：候选窗永远不该持有 Win32 焦点）：
//   cand2_wndproc 显式 MA_NOACTIVATE；锚链窗外拦截豁免本输入法窗；
//   poll 每拍记忆宿主编辑窗；交互收场 SetFocus 归位+组段复活。
thread_local! {
    /// (宿主编辑窗 hwnd, 记忆时刻 unix ms)——poll 线程局部（每宿主
    /// 线程各自记忆各自的编辑窗，跨线程 SetFocus 本就不合法）。
    static HOST_FOCUS_MEM: std::cell::Cell<(usize, u64)> =
        const { std::cell::Cell::new((0, 0)) };
}
/// 取窗口类名（失败空串）。
fn hwnd_class(hwnd: windows::Win32::Foundation::HWND) -> String {
    use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
    let mut cn = [0u16; 32];
    let n = unsafe { GetClassNameW(hwnd, &mut cn) };
    let len = cn
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(n.max(0) as usize)
        .min(31);
    String::from_utf16_lossy(&cn[..len])
}
/// 焦点矫正对象：候选窗本体 + 右键菜单 owner（交互回落的两类）。
fn is_hufu_steal_window(hwnd: windows::Win32::Foundation::HWND) -> bool {
    matches!(hwnd_class(hwnd).as_str(), "HuFuCandWin2" | "HUFU_C2_MENU")
}
/// 本输入法全家窗口（含加词窗/轮询窗——均非宿主几何参照）。
fn is_hufu_family_window(hwnd: windows::Win32::Foundation::HWND) -> bool {
    matches!(
        hwnd_class(hwnd).as_str(),
        "HuFuCandWin2" | "HUFU_C2_MENU" | "HuFuAddWord" | "HuFuPollWnd"
    )
}
/// 前台线程焦点窗（GUIThreadInfo(0)，失败 NULL）。
fn fg_focus_hwnd() -> windows::Win32::Foundation::HWND {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetGUIThreadInfo, GUITHREADINFO};
    let mut gi = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetGUIThreadInfo(0, &mut gi) }.is_ok() {
        gi.hwndFocus
    } else {
        HWND(std::ptr::null_mut())
    }
}
/// poll 每拍：前台焦点在本输入法窗口之外 → 记忆该宿主编辑窗。
/// 仅当前台线程=本线程才记（他进程前台时抢记会把别家窗口错存进
/// 本线程记忆——跨线程 SetFocus 本就不合法，还挤掉真宿主）。
pub fn win32_host_focus_remember() {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId};
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() {
        return;
    }
    let fg_tid = unsafe { GetWindowThreadProcessId(fg, None) };
    if fg_tid != unsafe { windows::Win32::System::Threading::GetCurrentThreadId() } {
        return; // 别的进程在前台——本线程 poll 不记
    }
    let fw = fg_focus_hwnd();
    if fw.0.is_null() || is_hufu_family_window(fw) {
        return;
    }
    HOST_FOCUS_MEM.with(|m| m.set((fw.0 as usize, caps_now_ms())));
}
/// 前台线程是否仍是本线程（用户没真切换到别的应用——菜单 owner/
/// 候选窗都在本线程，交互期前台恒为本线程）。
pub fn foreground_is_this_thread() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId};
    let fg = unsafe { GetForegroundWindow() };
    let fg_tid = if fg.0.is_null() {
        0
    } else {
        unsafe { GetWindowThreadProcessId(fg, None) }
    };
    fg_tid != 0 && fg_tid == unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }
}
/// 交互收场（poll 路）：焦点落在本输入法窗口上且菜单已收 → SetFocus
/// 回记忆的宿主编辑窗（菜单模态中绝不抢——会把开着的菜单打掉）。
pub fn win32_host_focus_restore() -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;
    // 菜单模态中绝不抢（会把开着的菜单打掉）。
    if crate::candwin2::cand_menu_open() {
        return false;
    }
    let fw = fg_focus_hwnd();
    if fw.0.is_null() {
        return false; // 无焦点信息，不动作
    }
    // 前台须是本线程的宿主（他进程前台=用户已真切换——不抢）。
    if !foreground_is_this_thread() {
        return false;
    }
    if !is_hufu_steal_window(fw) {
        return true; // 焦点已不在本输入法窗口（宿主持有）——视为归位
    }
    let (hwnd, ms) = HOST_FOCUS_MEM.with(|m| m.get());
    if hwnd == 0 || caps_now_ms().saturating_sub(ms) > 30_000 {
        return false; // 无新鲜记忆（>30s）——不盲抢
    }
    let target = HWND(hwnd as *mut _);
    if !unsafe { IsWindow(target) }.as_bool() {
        return false;
    }
    // SetFocus 仅对调用线程自己的窗口合法（跨线程静默失败）。
    let tgt_tid = unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
            target,
            None)
    };
    if tgt_tid != unsafe { windows::Win32::System::Threading::GetCurrentThreadId() } {
        return false;
    }
    trace("cand_interact: Win32 焦点落在候选窗 → SetFocus 回宿主编辑窗");
    let _ = unsafe { SetFocus(target) };
    let after = fg_focus_hwnd();
    !after.0.is_null() && !is_hufu_steal_window(after)
}

/// 轨迹日志（诊断 UI 线程卡死）：追加到 %TEMP%\hufu-tsf-trace.log。
/// 环境变量 HUFU_TRACE=0 可关。多进程各写各行（带进程名）。
/// 【高速化 2026-09-08】旧版每条 trace 都 env::var + current_exe +
/// open/close 文件——日志累积 83MB（约百万条，每键 10+ 条）意味着
/// 键路径上每秒几百次磁盘 I/O（trace 本身成了卡顿放大器）。现：
/// 开关/exe 名 OnceLock 缓存；句柄进程级常驻（append 打开一次）；
/// 超 8MB 自动轮转（.old 覆盖）。
/// 【二十五修】trace 开关快速查询：观测调用点在 format! 之前先查
/// ——生产（trace 关）时每帧白付 format! 分配（动画期 5ms/帧）。
pub fn trace_on() -> bool {
    // 【三十四修·热生效】旗标文件每 500ms 重查一次（时间戳节流，热路径
    // 零 stat 开销）——不再 OnceLock 终身缓存：此前开 trace 必须重启宿
    // 主（DCOM 拉起的进程永远拿不到后创建的旗标），诊断一轮一重启。
    // 状态：-1 未初始化 0 关 1 开；环境变量通道仅初始化时查一次。
    use std::sync::atomic::{AtomicI8, AtomicU64, Ordering};
    static STATE: AtomicI8 = AtomicI8::new(-1);
    static LAST_CHECK_MS: AtomicU64 = AtomicU64::new(0);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_CHECK_MS.load(Ordering::Relaxed);
    if STATE.load(Ordering::Relaxed) < 0 || now_ms < last || now_ms - last > 500 {
        let on = std::path::Path::new(r"C:\ProgramData\HuFu\trace\trace-on").exists();
        if !on {
            let v = std::env::var("HUFU_TRACE").unwrap_or_default();
            let env_on = !v.is_empty() && v != "0";
            STATE.store(if env_on { 1 } else { 0 }, Ordering::Relaxed);
        } else {
            STATE.store(1, Ordering::Relaxed);
        }
        LAST_CHECK_MS.store(now_ms, Ordering::Relaxed);
    }
    STATE.load(Ordering::Relaxed) == 1
}

/// 【二十九修·诊断】trace 落盘路径：HUFU_TRACE=1 → %TEMP% 默认名；
/// 其余非空值 → 字面路径（AppContainer 宿主如 SearchHost 写不了
/// %TEMP%——「SearchHost 永远无 trace」的根因；配一个对所有应用包
/// 开写的目录即可取到内部分支视角）。
pub fn trace_path() -> std::path::PathBuf {
    // 【三十修·旗标文件】同 trace_on：DCOM 宿主走文件旗标通道。
    if std::path::Path::new(r"C:\ProgramData\HuFu\trace\trace-on").exists() {
        return std::path::PathBuf::from(r"C:\ProgramData\HuFu\trace\trace.log");
    }
    let v = std::env::var("HUFU_TRACE").unwrap_or_default();
    if v.is_empty() || v == "0" || v == "1" {
        std::env::temp_dir().join("hufu-tsf-trace.log")
    } else {
        std::path::PathBuf::from(&v)
    }
}

pub fn trace(msg: &str) {
    #[cfg(feature = "issue23-regression")]
    if crate::isolated_component_test() { return ; }
    use std::io::Write;
    static EXE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    static FILE: std::sync::Mutex<Option<std::fs::File>> = std::sync::Mutex::new(None);
    // 【三十修·开关统一】旧实现本函数自有一道 HUFU_TRACE=="1" 直查——
    // trace_on() 的旗标文件通道对它恒灭（WPS 实测零 trace 的根因：
    // DCOM 宿主无环境变量，旗标又只点亮别处）。统一走 trace_on()。
    if !trace_on() {
        return;
    }
    let exe = EXE.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
            .unwrap_or_default()
    });
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut g = FILE.lock().unwrap_or_else(|p| p.into_inner());
    let reopen = |_g: &mut Option<std::fs::File>| -> Option<std::fs::File> {
        let path = trace_path();
        // 轮转：超 8MB 归档 .old（旧 .old 覆盖）
        if let Ok(md) = std::fs::metadata(&path) {
            if md.len() > 8 * 1024 * 1024 {
                let _ = std::fs::rename(&path, path.with_extension("log.old"));
            }
        }
        // 【B 文件兜底 2026-10-13】主日志被占（提权宿主常驻句柄/删除挂
        // 起态）时自动落 trace-b.log——诊断通道永不被单进程锁死（实测
        // 任务管理器提权持 trace.log，EmEditor/WPS 全体零 trace）。
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            Ok(f) => Some(f),
            Err(_) => {
                let alt = path.with_file_name("trace-b.log");
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(alt)
                    .ok()
            }
        }
    };
    if g.is_none() {
        *g = reopen(&mut None);
    }
    if let Some(f) = g.as_mut() {
        if writeln!(f, "[{t}] {exe}: {msg}").is_err() {
            *g = reopen(&mut None);
            if let Some(f) = g.as_mut() {
                let _ = writeln!(f, "[{t}] {exe}: {msg}");
            }
        }
    }
}

/// 跨容器诊断日志（AppContainer 宿主如 SearchHost 写不了 %TEMP%，
/// 统一落 C:\ProgramData\HuFu\diag\notes-<pid>.txt——该目录已授
/// Everyone + 全应用包写权限）。
/// 【常驻句柄 + 轮转 2026-09-11】旧实现每条 open/close 且无上限——
/// 残留兜底路径每次 poll 命中都写，宿主异常日可涨到 MB 级。改常驻
/// 句柄 + 8MB 轮转（对齐 trace 的教训：日志别成卡顿放大器）。
pub fn diag_enabled() -> bool {
    // 【P8 修复 2026-09-13 三十四修】诊断日志总开关：默认关（生产路径
    // 零开销——此前所有 diag_note 无条件 format!+写盘，show() 每帧两条
    // 是热路径明账）。开法：创建 C:\ProgramData\HuFu\diag\note 文件。
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::path::Path::new(r"C:\ProgramData\HuFu\diag\note").exists())
}

pub fn diag_note(msg: &str) {
    #[cfg(feature = "issue23-regression")]
    if crate::isolated_component_test() { return ; }
    if !diag_enabled() {
        return;
    }
    use std::io::Write;
    static FILE: std::sync::Mutex<Option<std::fs::File>> = std::sync::Mutex::new(None);
    let mut g = FILE.lock().unwrap_or_else(|p| p.into_inner());
    let path = format!(r"C:\ProgramData\HuFu\diag\notes-{}.txt", std::process::id());
    if g.is_none() {
        let _ = std::fs::create_dir_all(r"C:\ProgramData\HuFu\diag");
        if let Ok(md) = std::fs::metadata(&path) {
            if md.len() > 8 * 1024 * 1024 {
                let _ = std::fs::rename(&path, format!("{path}.old"));
            }
        }
        *g = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
    }
    if let Some(f) = g.as_mut() {
        // 【动效诊断·对时】每行带 Unix epoch 毫秒——采样脚本同源
        //（[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()）可精确
        // 对齐「窗口 rect 采样」与「diag 事件」两个时钟域。
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        if writeln!(f, "[{ms}] {msg}").is_err() {
            *g = None; // 下次重开（句柄失效）
        }
    }
}

/// 键事件诊断日志（keys-<pid>.txt：vk/dispatch 结论/管道错误码）。
/// 【开关化 2026-09-11】旧实现每键 2-3 次无条件 open/append，无开关
/// 无轮转——keys-*.txt 日增 MB 级（对照 trace 83MB 的教训）。现默认
/// 关：HUFU_KEYS=1 开启（排障时设）；开启时常驻句柄 + 8MB 轮转。
/// 【T3-c 2026-11-07】keys_log 开关抽出为廉价查询：调用点在 format!
/// 之前先查——默认关，急切求值（含 SystemTime::now）每键 4 拍白付。
pub fn keys_log_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("HUFU_KEYS").as_deref() == Ok("1"))
}

pub fn keys_log(line: &str) {
    use std::io::Write;
    static FILE: std::sync::Mutex<Option<std::fs::File>> = std::sync::Mutex::new(None);
    if !keys_log_enabled() {
        return;
    }
    let mut g = FILE.lock().unwrap_or_else(|p| p.into_inner());
    let path = format!(r"C:\ProgramData\HuFu\diag\keys-{}.txt", std::process::id());
    if g.is_none() {
        let _ = std::fs::create_dir_all(r"C:\ProgramData\HuFu\diag");
        if let Ok(md) = std::fs::metadata(&path) {
            if md.len() > 8 * 1024 * 1024 {
                let _ = std::fs::rename(&path, format!("{path}.old"));
            }
        }
        *g = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
    }
    if let Some(f) = g.as_mut() {
        if writeln!(f, "{line}").is_err() {
            *g = None;
        }
    }
}

/// 【T3-d 2026-11-07】HUFU_TSF_SMOKE 进程内缓存：env::var 每次调用都
/// 分配 String+读进程环境块，而 host_may_show/show 每键都查；该旋钮
/// 由冒烟进程启动前设定、进程内不变——OnceLock 一次即可。
pub fn smoke_env() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("HUFU_TSF_SMOKE").as_deref() == Ok("1"))
}

/// 【T3-d 2026-11-07】HUFU_FAKE_DPI 进程内缓存：show 热路径每键查 env
/// 的开销消除。该旋钮仅 lib.rs 测试钩子会在进程内改值（逐档伪造 DPI），
/// 不能用 OnceLock 终身缓存——用「未初始化/值」两级，测试改值后调
/// fake_dpi_cache_reset() 失效；生产路径 env 进程内不变，读一次后零成本。
fn fake_dpi_cell() -> &'static std::sync::Mutex<Option<Option<f32>>> {
    static V: std::sync::Mutex<Option<Option<f32>>> = std::sync::Mutex::new(None);
    &V
}
pub fn fake_dpi_scale() -> Option<f32> {
    let mut g = fake_dpi_cell().lock().unwrap_or_else(|p| p.into_inner());
    if g.is_none() {
        *g = Some(
            std::env::var("HUFU_FAKE_DPI")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|v| *v >= 96.0 && *v <= 480.0)
                .map(|v| v / 96.0),
        );
    }
    g.as_ref().copied().flatten()
}
/// 测试钩子配套：进程内 set/remove HUFU_FAKE_DPI 后清缓存重读。
pub fn fake_dpi_cache_reset() {
    *fake_dpi_cell().lock().unwrap_or_else(|p| p.into_inner()) = None;
}

/// 【八十六修】模式键事件准入判定（纯逻辑，单测可测）。
/// 返回 true=放行直发 server，false=吞（同键同按压的成对/重复事件）。
///
/// 宿主投递形态（keys-17436 / Notepad3 trace 1791834528862 实测）：
/// - 全四件 TestDown/KeyDown/TestUp/KeyUp（Notepad3 类）：TestDown 发
///   → KeyDown 吞（down_seen 挂起）→ TestUp 吞（消费 down_seen + 记
///   up_last）→ KeyUp 吞（up 去重）——一次物理按压恰好一发。
/// - test/testup 成对、down 全无（跟打器类）：TestUp 放行（down_seen
///   恒 None）。
/// - key/keyup 成对：KeyDown 发 → KeyUp 吞（was_seen）。
/// - 键自动重复（按住）：down_seen 挂起期间重复 down 全吞（模式键不
///   应连发——旧 80ms 窗挡不住 >80ms 的重复）。
/// 真实第二次按压必有 up 在中间（清 down_seen / 记 up_last），事件
/// 驱动去重、不依赖击键时长。
fn modekey_admit(g: &mut Shared, vk: usize, up: bool) -> bool {
    if up {
        let was_seen = matches!(&g.modekey_down_seen, Some((v, _)) if *v == vk);
        if was_seen {
            g.modekey_down_seen = None;
            // 【八十五修】组合已由 down 消费——armed 同时终结（防后续
            // 迟到的第二个 up 借旧组合再触发）。
            g.space_ctrl_armed = false;
        }
        // 【八十六修】同键 up 去重：第一个 up（无论 TestUp/KeyUp）已
        // 处理过本按压，250ms 内同键第二个 up = 成对宿主的另一路投递
        // → 吞（见字段注释的实测链）。
        let dup_up =
            matches!(&g.modekey_up_last, Some((v, t)) if *v == vk && t.elapsed().as_millis() < 250);
        g.modekey_up_last = Some((vk, std::time::Instant::now()));
        if was_seen || dup_up {
            return false;
        }
        // 【八十五修】armed 通道放行即消费（同上防双发：慢宿主
        // testup/keyup 相隔可 >80ms，dup 挡不住）。
        if vk == 0x20 && g.space_ctrl_armed {
            g.space_ctrl_armed = false;
        }
    } else {
        // 【八十六修】down 侧成对防线：本键 down 已直发且 up 未到 →
        // 第二个 down = 同一物理按压（TestDown+KeyDown 慢对 / 自动重
        // 复），吞。陈旧保护 >1s（宿主真丢 up 时不当永久卡死）。
        if let Some((v, t)) = g.modekey_down_seen {
            if v == vk && t.elapsed().as_secs() < 1 {
                return false;
            }
        }
        g.modekey_down_seen = Some((vk, std::time::Instant::now()));
    }
    // 遗留 80ms 同键窗（belt-and-suspenders：乱序/重排流兜底）。
    if matches!(&g.modekey_last, Some((v, t)) if *v == vk && t.elapsed().as_millis() < 80) {
        return false;
    }
    g.modekey_last = Some((vk, std::time::Instant::now()));
    true
}

impl HuFuTs_Impl {
    /// Sound-only fallback for a key that the host handles itself. No extra
    /// engine request and no change to the TSF eat/forward decision.
    fn additional_key_sound(&self, vk: usize, lparam: usize, test_only: bool) {
        let (ctrl, alt, meta) = unsafe {
            (
                GetKeyState(0x11) < 0,
                GetKeyState(0x12) < 0,
                GetKeyState(0x5b) < 0 || GetKeyState(0x5c) < 0,
            )
        };
        if !crate::sound::additional_typing_key(vk, ctrl, alt, meta) {
            return;
        }
        let Some((volume, pack)) = crate::sound::configured_key_sound() else {
            return;
        };
        let stamp = unsafe { windows::Win32::UI::WindowsAndMessaging::GetMessageTime() };
        let play = {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if test_only {
                g.additional_sound_gate.test(vk, lparam, stamp)
            } else {
                g.additional_sound_gate.real(vk, lparam, stamp)
            }
        };
        if play {
            crate::sound::play("key", volume, &pack);
        }
    }

    /// 键分派：VK → 名称+修饰 → 管道引擎 → 更新组段与候选窗。
    ///
    /// 【宿主形态实测 keys-17436】虎魄跟打器只投 OnTestKeyDown/OnTestKeyUp
    /// （test/testup 成对、key/keyup 全无，space 连 TestKeyDown 都不来只
    /// 来 TestKeyUp）——KeyDown/KeyUp 通道在该宿主完全不可依赖。因此：
    /// - Shift 单击判定闭环在 Test 层：TestDown 置 pending、其他键
    ///   TestDown 清除（组合保护）、TestUp 仍存活才发 server 切换。
    /// - CapsLock / Ctrl+Space 模式键：Test 阶段（Down 或 Up）直发
    ///   server，规范宿主的后续成对事件由 80ms 同键去重挡双发。
    /// 【P0-4】KeyDown 管道失败降级入口（语义与取舍见文件头 P0-4 注释）。
    fn key_pipe_fail_degrade(
        &self,
        vk: usize,
        m_shift: bool,
        m_ctrl: bool,
        m_alt: bool,
        test_only: bool,
    ) -> BOOL {
        let (composing, chinese, preedit) = {
            let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (g.composing, g.chinese, g.preedit_last.clone())
        };
        let ch = if !m_ctrl && !m_alt {
            key_char_for_degrade(vk, m_shift)
        } else {
            None
        };
        match key_pipe_fail_action(test_only, composing && chinese, &preedit, ch) {
            KeyPipeFailAction::PassThrough => BOOL(0),
            KeyPipeFailAction::ClearOnly => {
                crate::tsf::trace(&format!(
                    "pipe-fail: 组段态功能键 vk=0x{vk:X} 管道失败 → 只清组段态（TestDown 已吞，交还宿主也回不来）"
                ));
                self.clear_local_composition_after_pipe_fail();
                BOOL(1)
            }
            KeyPipeFailAction::Degrade(text) => {
                PIPE_FAIL_DEGRADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                crate::tsf::trace(&format!(
                    "pipe-fail: vk=0x{vk:X} 管道失败 → 降级提交 {} 字（preedit+本键）并清组段",
                    text.chars().count()
                ));
                // 提交走既有 TSF 编辑会话（与正常上屏同通道）；提交失败
                // 也继续清本地态——宁可少字，不可继续吞键。
                let _ = run_session(&self.shared, Op::Commit(text), None);
                self.clear_local_composition_after_pipe_fail();
                BOOL(1)
            }
        }
    }

    /// 【P0-4】清本地组段态：后续键回到空态判定（不再预吞），候选窗收起
    /// （server 已失联，屏幕上不残留陈旧候选）。
    fn clear_local_composition_after_pipe_fail(&self) {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let had = g.composing || g.composition.is_some() || !g.raw_last.is_empty();
        g.composition = None;
        g.composing = false;
        g.raw_last.clear();
        g.preedit_last.clear();
        g.digit_tail.clear();
        if let Some(c) = g.cand2.as_mut() {
            c.hide_now();
        }
        drop(g);
        if had {
            crate::tsf::trace(
                "pipe-fail: 本地组段态已清（composing=false）→ 后续键走空态直通，不再吞键",
            );
        }
    }

    fn dispatch(&self, wparam: usize, test_only: bool, up: bool, lparam: usize) -> BOOL {
        if up {
            self.shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .additional_sound_gate
                .release(wparam);
        }
        // （游戏宿主不挂本 sink——dispatch 仅普通宿主可达；游戏键流在
        // 子类化 WndProc 的 game_engine_key 里，见 E7。）
        // 【小键盘 Enter 2026-11】lparam 含 KF_EXTENDED 位（bit 24）：
        // 扩展键（方向键群/Ins/Del/NumEnter）置位。Enter 本体 VK 0x0D
        // 不置、小键盘 Enter 置——区分两身份：小键盘 Enter 仅在映射过
        // numenter 时递引擎，未映射直通（零差异）；主排 Enter 照旧
        // "enter"。 NumLock 关闭的小键盘 VK 0x60-0x69 也会以扩展形态
        // 报方向群 VK（0x23/0x24/…），由对应 VK 分支处理。
        let num_enter = wparam == 0x0D && (lparam & 0x0100_0000) != 0;
        // 【十八修c·注入回声拦截 2026-11-07】caps_synth_flip 的
        // keybd_event 注入对会回穿本 dispatch（LL 整吞方案依赖钩子在
        // 场——cap 无映射的用户从不装钩子=回声穿到引擎被当真 Caps
        // 消费，caps_lock 连翻=「灯熄后变大写英文」事故，trace
        // 1794047769027/9036 实录回声 9ms 到站）。回声判定：距最近一
        // 次自家注入（CAPS_PAIR_INJ_AT）<60ms 的 Caps 键=回声，直通
        // 不递引擎。60ms 窗安全性：实测回声传播 9ms；注入时机在自家
        // 键响应帧内，用户下一颗物理键最快 ~100ms——窗内到达的
        // capslock 必是回声（十六修否掉的是 400ms 全键时间窗；60ms+
        // 单键过滤零误吞面）。down/up 同拦（回声对的 up 也不进引擎）。
        if wparam == 0x14 {
            let now = caps_now_ms();
            let inj_at = CAPS_PAIR_INJ_AT.load(std::sync::atomic::Ordering::Relaxed);
            if inj_at != 0 && now.saturating_sub(inj_at) < 60 {
                if !test_only && crate::tsf::trace_on() {
                    crate::tsf::trace("caps: 注入回声（60ms 窗）→ 直通不递引擎");
                }
                return BOOL(0);
            }
        }
        // 【十七修·F24 虚键重映射 2026-10-13】物理 Caps 已被 LL 钩子整
        // 个拦下（组段在身时——系统大写位/灯根本未动），钩子同拍注入
        // 带 "HUFV" 标记的 F24 虚键对走正常 TSF 路。到站改姓 capslock：
        // 下游（模式键去重/引擎/状态机）与真 caps 完全同路，而系统位
        // 永不被它触碰（F24 无翻转语义）。
        let mut wparam = wparam;
        if wparam == CAPS_VIRT_VK as usize {
            let extra = unsafe {
                windows::Win32::UI::WindowsAndMessaging::GetMessageExtraInfo()
            }.0 as usize;
            // 认领：魔法标记（EmEditor 类 extra 存活的宿主）或闩锁余票
            //（WPS 路由丢 extra，注入前已记账）。两认领同减——账目平衡。
            let pending = CAPS_VIRT_PENDING.load(std::sync::atomic::Ordering::SeqCst);
            if extra == CAPS_VIRT_MAGIC || pending > 0 {
                if pending > 0 {
                    CAPS_VIRT_PENDING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                }
                wparam = 0x14;
                if crate::tsf::trace_on() {
                    crate::tsf::trace(&format!(
                        "caps: F24 虚键到站 → 改姓 capslock（系统位未动；认领={}）",
                        if extra == CAPS_VIRT_MAGIC { "标记" } else { "闩锁" }
                    ));
                }
            } else {
                // 【WPS 三事件拆包 2026-10-13】WPS 把一对注入拆成
                // test-down/full-down/test-up **三事件**，闩锁两票在
                // 前两件耗尽——末尾 test-up 无票认领、保持 F24 身份
                // 溜走 → caps 抬键簿记永不清（modekey_down_seen 挂起
                // 只认 caps 抬键）→ 下一轮真 caps 被当重复按下吞
                //（隔轮死键）；组段积压 d → 再下轮选中积压编码三选
                //（「确实」变「太大/石灰石」）。替它完成簿记：清 caps
                // 挂起 + 记 up_last（真 up 迟到也被 250ms 去重挡）。
                {
                    let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                    if matches!(g.modekey_down_seen, Some((v, _)) if v == 0x14) {
                        g.modekey_down_seen = None;
                    }
                    g.modekey_up_last = Some((0x14, std::time::Instant::now()));
                    if crate::tsf::trace_on() {
                        crate::tsf::trace("caps: F24 尾事件无票（WPS拆三件）→ 代行 caps 抬键簿记");
                    }
                }
            }
        }
        // 【Caps 系统态补偿·吞合成键 2026-10-12 三次】只吞自家 keybd_event
        // 合成的翻转键（dwExtraInfo="HUFU" 魔法标记）——直通不递引擎
        // （否则补偿键被当用户键再消费一次=模式连翻）。真实用户键不带
        // 标记，永不被吞（旧 400ms 时间窗会误吞窗内真实快击——用户实
        // 锤「快速打编码加 caps 有时选重不生效」）。
        if wparam == 0x14 {
            let extra = unsafe {
                windows::Win32::UI::WindowsAndMessaging::GetMessageExtraInfo()
            }.0 as usize;
            if extra == CAPS_FIXUP_MAGIC {
                // 【补偿结算制 2026-10-13】在飞对子的 down 已被宿主消化
                // （+1 落地计数；up 不计——一对只算一次）。复检凭
                // INJ==SEEN 判定「全部落地」，杜绝旧竞态里的叠加注入。
                if !up {
                    CAPS_PAIR_SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                crate::tsf::trace("caps: 合成翻转键（HUFU 标记）→ 直通不递引擎");
                return BOOL(0);
            }
        }
        // 【自绘免激活菜单键路 2026-10-12】菜单无焦点（NOACTIVATE），
        // 键盘经宿主 TSF 到本 sink。宿主（CUAS）TestDown 吃掉后仍派
        // KeyDown——TestDown 阶段只报「吃」零副作用（选择/关窗只能
        // 在 KeyDown 执行一次）；KeyDown 全功能路由；收场后 200ms 吞
        // 窗兜住二次到达的导航键（down 与 up 都吞：enter 二次到达会
        // 触发引擎「回车=编码上屏」，自动测试实锤）。
        if crate::candwin2::cand_menu_open() {
            if !up && test_only && crate::candwin2::menu_nav_key(wparam as u32) {
                return BOOL(1);
            }
            if !up && !test_only {
                if crate::candwin2::menu_key(wparam as u32) {
                    return BOOL(1);
                }
                if crate::candwin2::menu_swallow_key(wparam as u32) {
                    return BOOL(1);
                }
            }
            if up && crate::candwin2::menu_swallow_up(wparam as u32) {
                return BOOL(1);
            }
        }
        // 【交互收场自愈·执行半 2026-10-12】候选窗点击/右键菜单收场后
        // 的第一键：焦点 NULL 自愈（BUG① 上屏失效的键路死支）+ 锚点
        // 补探（BUG③ 调频后候选飘）。键入口安全上下文（非 wndproc）。
        cand_interact_recover_pending(&self.shared);
        // 【加词/加权小窗直通 2026-09-12 十二修】小窗打开期间，主线程
        // 的 dispatch **无条件直通**——五版门带前台比对（fg==小窗才
        // 挡），实测存在缝隙：attach 脱离后前台闪回宿主窗/cuas 把词
        // 框键入分给主线程 sink 的瞬间，主线程照样 dispatch→server→
        // 主文档组段+候选（用户实拍「、」窗在 VSCode 光标处完整动画
        // ——与词框候选并存成两个）。用户明确只要主焦点（词框）一个
        // 候选窗。小窗期间主文档打字诉求≈0（操作就在小窗），关窗立即
        // 恢复。小窗线程自己的 dispatch 不受此门影响（键入正常）。
        if crate::addword::is_open() && !crate::addword::in_window_thread() {
            return BOOL(0);
        }
        // 【按住Ctrl调频 2026-11】模态键路（模块注释见 freq_enter 前）：
        // Ctrl 落下→进入 / 抬起→退出（铁律：按住进入，松开退出）；
        // 模态中 Shift 落下/抬起→删词子模式；模态中主排数字 Test 层直
        // 执行（80ms 同 vk 去重挡 KeyDown 二次到达）→拾起/对调/删除。
        if let Some(b) = self.freq_modal_key(wparam, up) {
            return b;
        }
        // 【导出码表快捷键·十三修】组合命中即导出（任意应用状态；空
        // 组合=未配置恒 None 零开销）。
        if let Some(b) = self.export_key_check(wparam, up) {
            return b;
        }
        // 【焦点模式同步 2026-09-11】应用 focus worker 经原子中转回写
        // 的中英态（见 handle_set_focus），在任何本地预判前拉齐缓存。
        apply_chinese_sync(&self.shared);
        // 模式键（无组合歧义）：CapsLock / Ctrl+Space（按着 Ctrl 的 space，
        // 含 TestKeyUp 时刻——跟打器 space 只在 testup 可见且此时 Ctrl 仍按）。
        // 【八十五修·抬序无关】space 的 up 还认「组合已成形」：
        // space_ctrl_armed = Ctrl 按住期间 space 落下过 / Ctrl 事件时
        // space 仍按住。修「Ctrl 先抬、Space 后抬切不了中英」：该序下
        // space up 到达时 GetKeyState(VK_CONTROL) 已松，旧判定按「此刻
        // 无 Ctrl」直通不切——但组合确实发生过，应切。
        let (name0, sh0, ct0, al0) = match if num_enter && keymap_has(&self.shared, "numenter") {
            // 【小键盘 Enter 2026-11】扩展位 Enter 且映射过 numenter：
            // 发精确名（vk_to_name 0x0D 的 "enter" 是主排身份）。
            // 未映射走下方 vk_to_name → "enter"（与旧版同口径零差异）。
            Some(("numenter".to_string(), false, false, false))
        } else {
            vk_to_name(wparam, false, Some(&self.shared))
        } {
            Some((n, sh, ct, al)) => (Some(n), sh, ct, al),
            None => (None, false, false, false),
        };
        let chord_armed_up = up
            && wparam == 0x20
            && {
                let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                g.space_ctrl_armed
            };
        let mode_key = match name0.as_deref() {
            Some("capslock") => true,
            Some("space") => !sh0 && !al0 && (ct0 || chord_armed_up),
            _ => false,
        };
        // ── Shift 单击判定（Test 层闭环）──
        // 【Shift 可映射 2026-11】shift 在用户 keymap（map/map_idle）
        // 里映射过时：pending/up 单击时机判定照旧，但单击语义由引擎
        // run_keymap 定（selectN/直出等）；映射空态无意义时引擎回落
        // 内建切换。keymap 查询无需 DLL 侧特判——server 收键名后引擎
        // keymap 分支接管。down 仍不吞（物理 Shift 应用照常处理）。
        // 【左右 Shift 分开 2026-11】TSF 键事件 wparam 是通用 VK_SHIFT
        //（0x10，不分左右），单击判定与派发保持通用键名 "shift"；具体
        // 左右由 KeyDown 真实事件时 GetKeyState(VK_LSHIFT/VK_RSHIFT)
        // 探测（见 fire 分支）——探测到哪侧就发哪侧精确键名，引擎查
        // 精确名→通用名兜底。TestUp 时刻键已抬起 GetKeyState 读不到，
        // 但 TestDown 已记下侧别（shift_pending_side）供此刻用。
        if wparam == 0x10 {
            if !up {
                // TestDown/KeyDown：只记 pending，不吞（物理 Shift 由应用照常处理）
                // 【左右分开 2026-11】探测物理侧别（LSHIFT=0xA0/RSHIFT=0xA1
                // 各自独立按键；两者都按=左优先，组合场景反正 pending 会被
                // 其他键 down 清掉，不影响）。TestDown 时键仍按着，读得到。
                let side = if unsafe { GetKeyState(0xA0) } < 0 {
                    "shiftleft"
                } else if unsafe { GetKeyState(0xA1) } < 0 {
                    "shiftright"
                } else {
                    "shift"
                };
                let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                g.shift_pending = true;
                g.shift_pending_side = side;
                g.shift_down = true;
                // 【Ctrl/Alt+Shift 抬序布防 2026-10-07】落下此刻 Ctrl/Alt/
                // Win 仍按 = 系统切输入法手势（Ctrl+Shift/Alt+Shift），
                // 布防：本 Shift 的 up 不当「单击切中英」（该序里 up 时刻
                // Ctrl 已抬，GetKeyState 查不到，只能落下时布防）。每次
                // Shift down 重估，陈旧布防不残留。
                g.shift_chord_armed = unsafe {
                    GetKeyState(0x11) < 0
                        || GetKeyState(0x12) < 0
                        || GetKeyState(0x5B) < 0
                        || GetKeyState(0x5C) < 0
                };
                return BOOL(0);
            }
            // TestUp/KeyUp：pending 存活 = 单击切换。直接发 server 并回填
            // 缓存态（不走通用路径——update_ui 的回填被 !test_only 挡住，
            // Test 阶段直发若不回填，g.chinese 停留旧值：英文态下字母
            // TestDown 预判错报 TRUE → 宿主不产字、IME 也不产 → 字符
            // 消失（跟打器「英文打不进」实测）。返回 BOOL(0) 不吞 keyup。
            // 【Shift 可映射 2026-11】映射过 shift 时同通道直发——引擎
            // process_key 的 keymap 分支接管（run_keymap None 回落内建
            // 切换，行为无缝）。【左右分开 2026-11】发 pending 时刻记的
            // 精确侧别键名（引擎精确名→通用名兜底，两侧都没映射时
            // "shiftleft"/"shiftright" 在 parse_key 也各有映射到对应
            // KeyCode，内建切换同样走通）。
            let (fire, side) = {
                let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                // 【抬序布防消费】Ctrl/Alt+Shift 手势的 Shift up 不触发
                // 单击切换（fire=pending 且未布防）
                let f = g.shift_pending && !g.shift_chord_armed;
                g.shift_pending = false;
                g.shift_chord_armed = false;
                g.shift_down = false;
                (f, g.shift_pending_side)
            };
            if fire {
                if let Some((consumed, commit, _back, state, _sound, _vol, _pack)) =
                    ipc::key_request(side, false, false, false, false, None)
                {
                    if consumed {
                        let zh = state
                            .get("chinese")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(true);
                        {
                            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                            if g.chinese != zh {
                                g.chinese = zh;
                                crate::langbar::set_mode(zh);
                                note_mode_applied();
                            }
                            // 【Shift 上屏立即收窗 2026-09-16】带 commit=
                            // 上屏编码：空帧分支改走 hide_now（无 hold
                            // 无退场动效，用户拍板立马消失）。
                            if !commit.is_empty() {
                                g.shift_now_hide = true;
                            }
                            // 【Shift 可映射 2026-11】映射功能生效时
                            // chinese 可能没变（selectN/直出等）——上面
                            // 的 != 门已处理；commit 非空即收窗同口径。
                        }
                        // 【切英文上屏编码 2026-09-14】引擎侧有编码时按
                        // Shift=上屏编码字母+切英文（commit 带回字母）。
                        // 走通用 update_ui（Op::Commit 组段上屏同款链），
                        // TestUp 无 ctx 但组段活着 focus_context 必在。
                        let _ = update_ui(self.shared.clone(), commit, state.clone());
                    }
                }
            }
            return BOOL(0);
        } else {
            // 【八十五修·Ctrl+Space 组合布防】
            // · space 落下：Ctrl 按住 → 布防（组合成形）；无 Ctrl → 撤防
            //   （清陈旧标记：后续 plain space 的 up 不得借旧组合触发）。
            // · ctrl 落下/抬起：space 仍按住 → 布防。「Ctrl 先抬、Space
            //   后抬」序的关键证据就在 ctrl 的 up：此刻 space 还按着，
            //   之后的 space up 即使 GetKeyState 已无 Ctrl 也算组合成形。
            if wparam == 0x20 && !up {
                let armed = ct0;
                let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                g.space_ctrl_armed = armed;
            } else if wparam == 0x11 {
                // 【八十五修】ctrl 事件时 space 仍按住 → 布防（原语化，
                // 与 freq_modal_key 消费路径共用——见 ctrl_up_arm_space）。
                let space_held = unsafe { GetKeyState(VK_SPACE.0 as i32) < 0 };
                ctrl_up_arm_space(&self.shared, space_held);
            }
            if !up {
                // 其他键按下：Shift 组合保护（大写/快捷键），取消单击判定
                self.shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .shift_pending = false;
            } else if !mode_key {
                // 其余键的 keyup/testup 一律直通——放行字母 keyup 会造成
                // 每键双发（「按一下等于按两下」回归）。
                return BOOL(0);
            }
            // 【三十六修】mode_key（Ctrl+Space）的 up 继续走模式键通道：
            // 跟打器类宿主 space 只投 TestKeyUp（Down 全无，1394 实测）——
            // 此前被「keyup 一律直通」拦死，1416 注释承诺的 TestKeyUp
            // 通道实际不可达，该宿主 Ctrl+Space 永远切不了中英。普通
            // 宿主的 up 双发由 modekey_down_seen 一次性标记挡（见下）。
            // 【八十五修】armed（组合成形）的 up 同走此通道（抬序无关）。
        }
        // 【Shift 可映射 2026-11】映射过 shift 时上面通道即已生效
        //（key_request name=shift → 引擎 keymap 分支；run_keymap None
        // 回落内建单击切换，等价旧链路）。
        // ── 模式键直发 + 去重 ──
        // 按下事件（TestDown 或 KeyDown）直发；松开仅限「down 未直发过」
        // 的跟打器形态。去重全部事件驱动（八十六修，modekey_admit）：
        // 同一物理按压不论宿主投 2/3/4 件、不论击键时长，恰好一发。
        if mode_key {
            let admit = {
                let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                modekey_admit(&mut g, wparam, up)
            };
            if !admit {
                return BOOL(0);
            }
            // fallthrough：走通用路径发 server + 完整响应处理
        }
        // TestKeyDown：本地预判（缓存引擎态），不碰管道——
        // 否则同一键会被引擎处理两次（Test + Down 各一次）。
        // （Shift 的 TestUp 触发与模式键直发已豁免：fallthrough 发 server。）
        if test_only && !mode_key && wparam != 0x10 {
            let (chinese, composing, hint) = {
                let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                (g.chinese, g.composing, g.shift_down)
            };
            let (name, shift, ctrl, alt) = if num_enter && keymap_has(&self.shared, "numenter") {
                ("numenter".to_string(), false, false, false)
            } else {
                match vk_to_name(wparam, hint, Some(&self.shared)) {
                    Some(v) => v,
                    None => {
                        if caret_editable(&self.shared) {
                            self.additional_key_sound(wparam, lparam, true);
                        }
                        return BOOL(0);
                    }
                }
            };
            // 【Alt+修改 下线 2026-10-17】预判分支已删——Alt 组合全放行。
            let _ = alt;
            // Ctrl+M 切方案 / Ctrl+Space 切中英：先声明按键，真实处理在 KeyDown
            // 由引擎定夺（未启用时引擎不吞，KeyDown 返回直通）。
            // 【预判门控 2026-11】预吞以 config.general 两开关的服务端
            // 镜像为准（update_ui 同步）：未启用不预吞——此前无条件
            // BOOL(1)，信任 TestDown 的宿主（PS 等 CUAS 桥接）在
            // 「TestDown TRUE + 引擎放行」组合下直接丢键=「别的软件
            // Ctrl+M 快捷键用不了」（用户实锤；键蒸发同型：八十四修
            // 大写字母、keys-5008 数字）。开关开时保持预吞（引擎
            // KeyDown 定夺）。
            if ctrl && !shift && !alt && (name == "m" || name == "space") {
                let eat = {
                    let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                    if name == "m" {
                        g.switch_recent_schema
                    } else {
                        g.ctrl_space_switch
                    }
                };
                if eat {
                    return BOOL(1);
                }
                return BOOL(0);
            }
            // 【Alt+修改 下线 2026-10-17】Alt+键预判分支整体删除（用户
            // 拍板：与太多软件快捷键冲突）。Alt 组合回到全放行（宿主
            // 菜单/快捷键原生语义）。
            if ctrl {
                // 【候选调频/删词 2026-09-06】Ctrl+数字（含 Shift 形态）在
                // 编码态由引擎处理（置顶/删除），预吞；空态放行（应用
                // 快捷键语义保留）
                let is_digit = name.len() == 1 && name.chars().all(|c| c.is_ascii_digit());
                if is_digit && composing {
                    return BOOL(1);
                }
                return BOOL(0); // 其余组合键直通（Ctrl+Shift+V 剪贴板在 KeyDown 处理）
            }
            let g_aux = self
                .shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .aux_active;
            // 【Esc 双行为 2026-11】空态 Esc 撤回就绪标记（引擎 state
            // 同步缓存）：就绪时空态 escape 预判 TRUE。
            let g_esc_undo = self
                .shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .esc_undo_ready;
            // 【全键盘按键映射 2026-11】键名→映射功能（空态预判放行
            // 表用；None=未映射或仅编码态生效）。
            // 【两态映射 2026-11】空态查 map_idle（缺省回落 map）。
            // 【左右 Shift 分开 2026-11】TSF 键事件名仍为通用 "shift"
            //（VK 0x10 不分侧）——单击派发侧别在 fire 分支定，这里
            // 预判 "shift" 名查表（精确名未配时通用名兜底命中同效）。
            let g_keymap_act = |n: &str| -> Option<String> {
                let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                let generic = if n == "shift" { Some("shift") } else { None };
                let a = g
                    .keymap_idle
                    .get(n)
                    .or_else(|| generic.and_then(|s| g.keymap_idle.get(s)))
                    .or_else(|| g.keymap.get(n))
                    .or_else(|| generic.and_then(|s| g.keymap.get(s)))?;
                let a = a.as_str();
                let idle_ok = a == "undo"
                    || a == "switch"
                    || a.starts_with("repeat")
                    || a.starts_with("text:");
                if idle_ok { Some(a.to_string()) } else { None }
            };
            let want = chinese
                && match name.as_str() {
                    // 编码中：可打印键与控制键都可能被吞
                    _ if composing => true,
                    // 空闲态数字放行：跟打器类宿主信任 TestDown 的吞键结果
                    // （TestDown TRUE + KeyDown eat=0 的组合数字蒸发，keys-5008
                    // 实证：test/key vk=0x33 eat=0 三连但窗口无字）；组段中
                    // 数字保持吞（选重/锁键由引擎处理不受影响）。
                    // 【Shift+数字=符号 2026-09-06】Shift 按着的数字是符号
                    // （……！＠＃），必须预吞——信任 TestDown 的 32 位宿主
                    // 否则自己上屏 ^ 之类的 US shift 形态（Shift+6 实测）。
                    n if n.len() == 1 => {
                        let plain_digit = n.chars().all(|c| c.is_ascii_digit());
                        // 【七十七修·直通数字记尾】空闲数字放行=宿主自
                        // 上屏；不递键宿主（跟打器/WinForms/pain 类）的
                        // 键事件到不了 engine，tail 断粮=数字后 . 出全
                        // 角。TestDown 层乐观记入 digit_tail，随下一空
                        // 态键发 server 做后缀补齐（递键宿主 engine 已
                        // 自记，补齐去重无害）。同 vk 20ms 去重（TestDown
                        // 可能被重复查询；auto-repeat 33ms 保留）。
                        if plain_digit && !shift {
                            let ch = n.chars().next().unwrap_or('0');
                            let vk_ch = ch as u32;
                            let now = std::time::Instant::now();
                            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                            let dup = g.last_digit_vk == vk_ch
                                && g.last_digit_at
                                    .map(|t| t.elapsed().as_millis() < 20)
                                    .unwrap_or(false);
                            if !dup {
                                g.digit_tail.push(ch);
                                let cnt = g.digit_tail.chars().count();
                                if cnt > 8 {
                                    let skip = cnt - 8;
                                    g.digit_tail = g.digit_tail.chars().skip(skip).collect();
                                }
                                g.last_digit_vk = vk_ch;
                                g.last_digit_at = Some(now);
                                trace(&format!(
                                    "77dbg: TestDown 记尾 {} digit_tail={}",
                                    ch, g.digit_tail
                                ));
                            }
                        }
                        !plain_digit || shift
                    }
                    // 【反查退格 2026-09-11】反查/命令已进入但无组段
                    //（仅 aux 提示态）时，退格=退出模式（引擎 consumed）
                    // ——TestDown 须声明吞键，否则宿主直接吃掉退格删前
                    // 字、反查态悬空（WPS 实测：窗口残留+后续编码不进
                    // 反查）。有组段的反查（打字中）走 composing 分支。
                    "backspace" => g_aux,
                    // 【Esc 双行为 2026-11】空态 escape：esc_undo 就绪
                    //（开关开 && 上屏历史非空）时引擎要撤回（consumed +
                    // 回删），须预判 TRUE 否则宿主吃掉 Esc、KeyDown 不来、
                    // 撤回键到不了引擎。不就绪时维持透传（现行为）。
                    // 【光标范围 2026-11】第二道门：焦点无光标（非编辑
                    // 焦点）不吞——正常 Esc 功能（用户规格：撤回只在
                    // 有光标的编辑焦点生效）。
                    "escape" => g_esc_undo && esc_caret_available(&self.shared),
                    // 【全键盘按键映射 2026-11】空态也生效的映射功能
                    //（repeat/undo/text:*/switch）：映射过即预吞，
                    // 否则宿主先吃、KeyDown 不来。仅编码态生效的
                    //（selectN/top/clear/pageup/pagedown）空态不吞
                    //（引擎 run_keymap 回退原行为）。
                    n if g_keymap_act(n).is_some() => true,
                    // 空闲：编码字母/分号/引号会起段（escape 由上方
                    // 专臂全权处理——此处列它恒不可达，2026-10-26 审计删）
                    "space" | "enter" | "tab" => false,
                    _ => false,
                };
            // 【游戏/非编辑焦点直通 2026-10-05】空闲态预吞（字母/分号/
            // 引号/映射键）加「焦点可编辑」门：LOL 类宿主（全屏
            // DirectX+ACE）信任 TestDown 吞键结果但不回发 KeyDown——
            // 预吞=键蒸发（QWER 全灭；2026-10-05 实锤：游戏进程激活/
            // 管道/焦点事件全正常，在场 30 秒 0 条 dispatch 记录）。
            // 探测复用 Esc 撤回的 GetSelection 缓存（esc_caret_ok），
            // 组段中不门控；探测被拒按可编辑兜底=现行为（不漏裸字母）。
            let gate_ok = composing || caret_editable(&self.shared);
            if want && !gate_ok {
                trace("gate: 非编辑焦点 → TestDown 不预吞（直通）");
            }
            let will = want && gate_ok;
            if !will && gate_ok {
                self.additional_key_sound(wparam, lparam, true);
            }
            return BOOL(will as i32);
        }
        // 【T3-c 2026-11-07】每键必经：先查开关再格式化（trace 默认关，
        // 急切 format! 每键白付一次分配；输出不变）。
        if trace_on() {
            trace(&format!("dispatch vk=0x{wparam:X}"));
        }
        // 【六十修·实：切换热键当场收窗】Win+Space / Ctrl+Shift 是系统
        // 切走输入法的瞬间。事件路全盲（四十五修的 ActiveLanguageProfile
        // NotifySink 只收得见切回、ISV sink 被 AdviseSingleSink 恒拒），
        // 但热键本身必经本 dispatch（实测 Win+Space 四连拍全到，vk 或
        // 有失真、GetKeyState 不失真）。候选/组段在身时按下切换热键
        // =必然切走 → 立即冲销+收窗（微软拼音同款观感：热键即收）。
        // Ctrl+Shift+V 剪贴板不受影响（那是第三键 0x56 的组合，此处只
        // 认「成对修饰键落下」与「Win 按住拍 Space」）。
        unsafe {
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
            let win = GetKeyState(VK_LWIN.0 as i32) < 0 || GetKeyState(VK_RWIN.0 as i32) < 0;
            if win && wparam != 0x5B && wparam != 0x5C && wparam != 0x0 {
                // 诊断：Win 按住期间的任何键（定位注入/真机的 vk 形态差）
                // 【T3-c 2026-11-07】Win 按住期间每键都到：开关前置免急切格式化。
                if crate::tsf::trace_on() {
                    crate::tsf::trace(&format!(
                        "keyswitch diag: win按住 vk=0x{wparam:X} space? {}",
                        wparam == 0x20
                    ));
                }
            }
            // 【按住Ctrl调频 2026-11】模态中的 Ctrl+Shift 是**删词子模式
            // 手势**，不再当切换热键冲销（系统真切换由四十五修 lang
            // sink 收窗兜底；热键改键用户——虎符用户常态——的模态删词
            // 不受误杀）。Win+Space 不豁免：Win 与调频无交集。
            let freq_on = {
                let g = self.shared.lock().unwrap_or_else(|p| p.into_inner());
                g.freq_active
            };
            let is_switch_hotkey = (win && (wparam == 0x20 || wparam == 0x0))
                || (ctrl && shift && (wparam == 0x10 || wparam == 0x11) && !freq_on);
            if is_switch_hotkey {
                let (in_use, has_win) = {
                    let g = self.shared.lock().unwrap_or_else(|p| p.into_inner());
                    (
                        g.composition.is_some()
                            || g.composing
                            || !g.raw_last.is_empty()
                            || g.cand2.as_ref().map(|c| c.is_visible()).unwrap_or(false),
                        g.cand2.is_some(),
                    )
                };
                let _ = has_win;
                if in_use {
                    crate::tsf::trace(&format!(
                        "keyswitch: 切换热键在身 → 冲销（win={win} ctrl={ctrl} shift={shift} vk=0x{wparam:X}，转消息泵）"
                    ));
                    if !crate::candwin2::post_ime_switch(&self.shared) {
                        ime_switch_abort(&self.shared);
                    }
                }
            }
        }
        // Ctrl+Shift+V：剪贴板上屏（配置+白名单由 server 判定）
        if wparam == 0x56 {
            unsafe {
                let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
                let alt = GetKeyState(VK_MENU.0 as i32) < 0;
                if ctrl && shift && !alt {
                    return self.paste_clipboard(test_only);
                }
            }
        }
        let hint = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shift_down;
        let (name, shift, ctrl, alt) = if num_enter && keymap_has(&self.shared, "numenter") {
            ("numenter".to_string(), false, false, false)
        } else {
            match vk_to_name(wparam, hint, Some(&self.shared)) {
                Some(v) => v,
                None => {
                    if caret_editable(&self.shared) {
                        self.additional_key_sound(wparam, lparam, false);
                    }
                    return BOOL(0);
                }
            }
        };
        let (name, m_shift, m_ctrl, m_alt) = match name.as_str() {
            "shift" | "ctrl" | "alt" => (name, false, false, false),
            _ => (name, shift, ctrl, alt),
        };
        // 【八十五修】armed 触发的 space up（Ctrl 已先抬）：此刻
        // GetKeyState 无 Ctrl，但组合确实成形——按 Ctrl+Space 发给
        // 引擎（ctrl_space_switch 分支只认 ctrl=true），否则引擎收到
        // 裸 space=空态直通，切不动。
        let m_ctrl = m_ctrl || (up && wparam == 0x20 && chord_armed_up);
        // 【空态退格立即收窗 2026-10-09 五】上屏后无编码（候选窗暂留/
        // 收拢中）按退格=要改已上屏的字，旧候选列表已无意义——立即收。
        // 实测通道：CUAS 宿主空态退格 TestDown 不来（直通路由），KeyDown
        // 回调必到（dbg 探针实证）——在此层处理。组段中退格（删编码）
        // 不动：由引擎路径处理（删空那一下另有立即收）。
        if name == "backspace" && !m_ctrl && !m_shift && !m_alt {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if !g.composing && g.raw_last.is_empty() {
                if let Some(c) = g.cand2.as_mut() {
                    if c.is_visible() {
                        crate::tsf::diag_note("退格: 空态立即收窗");
                        c.hide_now();
                    }
                }
            }
        }
        // 行尾瞬态（query_caret 每帧刷新）：组段逼近窗口右缘时本键
        // 的提前上屏确认放宽（engine need 2→1）
        let line_end = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .line_end;
        // 【打字期 poll 静默】记最近按键时刻（poll 500ms 窗口内跳过）
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_key_at = Some(std::time::Instant::now());
        // 【七十七修·digit_tail 补齐】空态（无组段）键随带 TestDown 记
        // 的直通数字尾巴，发走即清（组段键到达=engine 自记，旧尾巴过
        // 期）。server 端做后缀补齐（不覆盖递键宿主的正确 tail）。
        let digit_tail = {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.composition.is_some() {
                g.digit_tail.clear();
                None
            } else if g.digit_tail.is_empty() {
                None
            } else {
                Some(std::mem::take(&mut g.digit_tail))
            }
        };
        // 【游戏/非编辑焦点直通 2026-10-05】KeyDown 层同门：CUAS 宿主
        // KeyDown 必到（空态退格探针实证）——非编辑焦点若照发引擎，
        // server 会话起组段（raw 累积、composing 翻真），下一键
        // TestDown 走 composing 分支=又开始吞键，游戏复死。非编辑一律
        // 不递引擎不吞键。模式键豁免（CapsLock/Ctrl+Space 切换在任何
        // 焦点可用，含游戏内切英文字母直通这条老逃生通道）；组段中
        // 豁免（不应出现于非编辑焦点，保守短路）。digit_tail 已在上
        // 方取走丢弃=陈旧尾巴自清理。
        if !mode_key {
            let composing_now = {
                let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                g.composing
            };
            if !composing_now && !caret_editable(&self.shared) {
                trace("gate: 非编辑焦点 → KeyDown 不递引擎（直通）");
                return BOOL(0);
            }
        }
        // 【首键延迟分解 2026-09-14】KEY 前/后各记一戳（diag unix ms）
        // ——与 show 帧对齐可分解 注入→引擎→上屏 链各段耗时。
        if g_first_key_probe() {
            diag_note(&format!("lat: KEY前 name={name} test={test_only}"));
        }
        let Some((consumed, commit, back, state, sound, sound_vol, sound_pack)) = ipc::key_request(
            &name,
            m_shift,
            m_ctrl,
            m_alt,
            line_end,
            digit_tail.as_deref(),
        ) else {
            // 【P0-4 组段态丢键 2026-11-04】管道失败不能一律 BOOL(0)：
            // TestDown 已声明吞键（组段中任意键）时，交还宿主=宿主早已
            // 丢弃的键彻底蒸发。走一次性本地降级（提交 preedit+本键字符
            // 并清组段态），取舍与副作用见 key_pipe_fail_degrade 注释。
            return self.key_pipe_fail_degrade(wparam, m_shift, m_ctrl, m_alt, test_only);
        };
        if g_first_key_probe() {
            diag_note(&format!("lat: KEY后 name={name} consumed={consumed}"));
        }
        // 【T3-c 2026-11-07】每键必经：开关前置免急切格式化（输出不变）。
        if trace_on() {
            trace(&format!(
                "77dbg: key={} consumed={} commit={:?} back={} digit_tail={:?}",
                name, consumed, commit, back, digit_tail
            ));
        }
        // 【Caps 系统态补偿 2026-10-12 → 十六修 2026-10-13】引擎消费了
        // CapsLock 后部分宿主仍翻转系统大小写位（TSF 吞键不影响其翻
        // 转；实测：Caps 选重一次后加词编码框手输全大写）。历代修法沿
        // 革：一次（即时补偿）→ 二次（延时复检）→ 十四修（结算制防
        // 叠加）→ 十五修（静默窗避让，因竞态被否）。十六修实锤定论：
        // 【十六修·打字路径零注入 2026-10-13】补偿对注入从打字路径彻底
        // 移除（旧即时路+延时复检线程全数下岗）：对照实锤——旗标关闭
        // 补偿后用户物理连打零大写泄漏，开启必炸。根因=合成 Caps 对
        // 与物理键流交错，WPS/EmEditor 的物理键监听层（状态栏指示/键
        // 方案）记账被搅乱后把下一个物理字母在 TSF 之前截走（直插/
        // 蒸发），位 ON 时直插即大写 D；d 没进编码又让下一 caps 落空
        // 组段→锁大写→D 连环。QQ/记事本无此监听=永不受害；注入键带
        // INJECTED 标志走异路=自动化复现打不中（只有物理键触发）。
        // 补偿唯一保留时刻=锁大写翻转沿（用户刻意按下的模式切换边界，
        // 非连打中途；进锁大写的极端竞态直插大写 D 与模式输出等价无
        // 感）：PREV_LOCK 检测翻转，物理位与引擎态不一致时经结算守卫
        // 补一对对齐（灯=状态可见）。选重/功能 caps 一律零注入——物
        // 理位翻转留痕属驱动层行为，软件不可拦。
        let caps_locked_now = state
            .get("caps_lock")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if name == "capslock" && consumed {
            let prev = CAPS_PREV_LOCK.swap(
                caps_locked_now as i8,
                std::sync::atomic::Ordering::Relaxed);
            // 首拍（-1）只建档不动作；此后只在翻转沿检查对齐。
            if prev >= 0 && prev != caps_locked_now as i8 {
                let bit_on = (unsafe { GetKeyState(VK_CAPITAL.0 as i32) } & 1) != 0;
                if bit_on != caps_locked_now && caps_synth_align(caps_now_ms(), caps_locked_now)
                {
                    let dir = if caps_locked_now { "ON" } else { "OFF" };
                    crate::tsf::trace(&format!(
                        "caps: 锁大写翻转沿物理位不一致 → 补一对对齐 {dir}（灯=状态可见）"
                    ));
                }
            }
        }
        // 【十八修·灯对账兜底 2026-11-07】翻转沿一次性对齐错过即脱钩：
        // 在飞对子拦注入、宿主环境吞 keybd_event、以及「Shift/Ctrl+Space/
        // 语言栏切中英一律清 caps_lock 但物理灯无人对」（英文锁大写灯亮
        // →切中文灯仍亮；引擎 on 物理位 off 灯灭）。兜底=每键响应帧慢速
        // 对账：物理位≠引擎 caps_lock 且【组段空】（十六修红线不动：raw
        // 非空打字中途零注入）+ 连续 5 帧不一致（防瞬时竞态）+ 距上次
        // 尝试 3s 节流 → caps_synth_align（内部仍有结算守卫+急停旗标）。
        // 键响应帧天然遍布全场景：切中文后第一键即触发灭灯、锁大写灯
        // 未亮后 3s 内第一键补亮——无需翻转沿时机。
        {
            use std::sync::atomic::{AtomicI32, AtomicU64, Ordering::Relaxed};
            static MISMATCH: AtomicI32 = AtomicI32::new(0);
            static LAST_TRY: AtomicU64 = AtomicU64::new(0);
            // 【域区分】物理 Caps 位在英文模式=系统大写功能（物理路自
            // 由使用，灯=物理位天然正确，引擎 caps_lock 不同域不干预）；
            // 仅中文模式（引擎消费 Caps）对账。切中文后残留物理位由
            // 此收敛灭灯；英文模式物理大写不受扰。
            let zh_now = state
                .get("chinese")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let raw_empty = state
                .get("raw")
                .map(|v| v.as_str().map(|s| s.is_empty()).unwrap_or(true))
                .unwrap_or(true);
            let bit_on = (unsafe { GetKeyState(VK_CAPITAL.0 as i32) } & 1) != 0;
            // 计数与动作分离：中文态+物理位≠引擎态即持续计数（打中文
            // 组段非空也计数——那只是"暂不能安全注入"，不是"已一致"，
            // 若被清零永远攒不满门槛=兜底失效）；注入动作才要求组段空。
            if zh_now && bit_on != caps_locked_now {
                let m = MISMATCH.fetch_add(1, Relaxed) + 1;
                let now = caps_now_ms();
                if m >= 5 && raw_empty && now.saturating_sub(LAST_TRY.load(Relaxed)) > 3000 {
                    if caps_synth_align(now, caps_locked_now) {
                        let dir = if caps_locked_now { "ON" } else { "OFF" };
                        crate::tsf::trace(&format!(
                            "caps: 慢速对账兜底 → 物理位补一对对齐 {dir}（灯=状态可见）"
                        ));
                        MISMATCH.store(0, Relaxed);
                        LAST_TRY.store(now, Relaxed);
                    }
                }
            } else {
                MISMATCH.store(0, Relaxed);
            }
        }
        // 【Esc 双行为 2026-11】缓存引擎 esc_undo_ready（TestDown 空态
        // escape 预判用）：任何键响应 state 都可能翻转它（上屏后
        // 非空、撤光后空），就地下钻同步。
        {
            let eur = state
                .get("esc_undo_ready")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.esc_undo_ready != eur {
                trace(&format!("esc_undo_ready 同步: {eur}"));
            }
            g.esc_undo_ready = eur;
            // 完整双表同帧同步；与激活/现有状态刷新共用逐实例缓存。
            sync_keymaps(&mut g, &state);
            // 【Alt+修改 下线 2026-10-17】alt_symbols/alt_always 同步块与
            // LL 钩子快照刷新已随功能整体删除。
            // 【十七修·零锁快照 v2】从**本拍 state** 直读——旧版读 g.raw_last
            // 镜像恒滞后一拍（首字母组段的 caps 被放行=EmEditor 灯翻第一
            // 次的根；WPS 空组段被拦=F24 又不被转发=按键死的根）。raw
            // 非空=组段在身（提交/撤光后引擎回 raw=""）。keymap 两表解析
            // 完才动快照（kmi 在此可见）。
            let raw_cur = state.get("raw").and_then(|v| v.as_str()).unwrap_or("");
            CAPS_SNAP_COMP.store(
                !raw_cur.is_empty(),
                std::sync::atomic::Ordering::Release);
            let caps_mapped =
                g.keymap.contains_key("capslock") || g.keymap_idle.contains_key("capslock");
            CAPS_SNAP_MAPPED.store(caps_mapped, std::sync::atomic::Ordering::Release);
            // 【2026-11 安全阀】只在"本进程真的进入过中文组段"后才装全局 LL 钩子：
            // 全局键盘钩子装进游戏/视频等从不组段的进程 = 整机键路风险，也是反作弊
            // 最敏感的行为。caps 只在组段态消费，组段首键之后才装不影响虚拟化。
            if caps_mapped && !raw_cur.is_empty() {
                caps_hook_install();
            }
            // 【按住键可录·十三修】同帧解析三组合（freq/delete/export）
            // 为 VK 集缓存；旧引擎 state 无字段 → unwrap_or 默认串 =
            // 旧版行为，前向兼容。组合变了才 trace（每键一拍不刷屏）。
            let fh = state
                .get("freq_key")
                .and_then(|v| v.as_str())
                .unwrap_or("ctrl")
                .to_string();
            let dh = state
                .get("delete_key")
                .and_then(|v| v.as_str())
                .unwrap_or("ctrl+shift")
                .to_string();
            let ek = state
                .get("export_key")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let (fk, dk, xk) = (
                parse_key_combo(&fh),
                parse_key_combo(&dh),
                parse_key_combo(&ek),
            );
            if g.freq_key != fk || g.del_key != dk || g.export_key != xk {
                trace(&format!(
                    "keycombo 同步: freq={fh:?}→{fk:?} del={dh:?}→{dk:?} export={ek:?}→{xk:?}"
                ));
            }
            g.freq_key = fk;
            g.del_key = dk;
            g.export_key = xk;
            g.freq_key_raw = fh;
            g.del_key_raw = dh;
            g.export_key_raw = ek;
        }
        // 【回车立即收窗 2026-10-09】回车与 Shift 上屏同款：无论「回车
        // 清屏」勾否（清屏=清组段 / 未勾=编码字母上屏），候选一律立即
        // 消失，不走渐隐——用户口径「跟 Shift 一样的效果」。
        if name == "enter" && consumed && !test_only {
            self.shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .shift_now_hide = true;
        }
        // 【退格删空立即收窗 2026-10-09 四】与回车/Shift 同款：退格把
        // 编码删空的这一下（按前有码、按后空码）候选立即消失不走暂留
        //——删空=明确放弃，无确认意义。编码未删光（正常删一位）照常
        // 显示；空态退格（直通删宿主字符，consumed=false）不受影响。
        if name == "backspace" && consumed && !test_only {
            let now_empty = state
                .get("raw")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .is_empty();
            if now_empty {
                let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                if !g.raw_last.is_empty() {
                    g.shift_now_hide = true;
                }
            }
        }
        // 【选重闪帧 2026-10-09】数字键上屏（选重/锁提前上屏皆是「第 N
        // 项胜出」语义）→ 标记页内下标；引擎纯选重路径自带闪帧时
        // update_ui 优先用引擎帧，锁路径（state 空）用 last_show 自建。
        // 仅数字——；等符号选重键语义随方案配置（DLL 不知情），只走
        // 引擎闪帧路径。
        // 【闪帧误触修复 2026-09-29】排除 Shift 形态：引擎侧 Shift+数字
        // 永远是符号上屏（shift 分支在数字选重之前，lib.rs:1303→（）
        // ！＠＃等），不走选重——此处若照标 rank_flash，空帧分支的
        // last_show 兜底臂会把上一组段的旧候选重新 show 一帧再异步
        // hide，肉眼即「打括号时候选闪现一下」。m_shift 与引擎收到的
        // shift 同源（vk_to_name 双保险），门在此=闪帧只属于真选重。
        if consumed && !commit.is_empty() && !test_only && !m_shift {
            if let Some(idx) = rank_key_index(&name) {
                self.shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .rank_flash = Some(idx);
            }
        }
        // 【换方案即失效皮肤 2026-09-11】Ctrl+M 换方案后 entrance_anim
        // 等方案相关字段变化——键路径不拉皮肤（性能），不失效则缓存
        // 沿用到断段+2.5s（实测：单字切回整句后无入场动效，切窗才
        // 恢复）。server 在键响应 state 里带 schema_changed 标记。
        if state
            .get("schema_changed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            self.shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .skin_stale = true;
        }
        // 【T3-c 2026-11-07】每键必经：开关前置免急切格式化（输出不变）。
        if trace_on() {
            trace(&format!("pipe back consumed={consumed}"));
        }
        // Play metadata before the pass-through return: an idle number, space
        // or Backspace keeps its native editing behavior and still has sound.
        if !test_only || mode_key {
            if let Some(tag) = sound {
                let meta = unsafe { GetKeyState(0x5b) < 0 || GetKeyState(0x5c) < 0 };
                let extra = crate::sound::additional_typing_key(wparam, m_ctrl, m_alt, meta);
                let admit = !extra || {
                    let stamp =
                        unsafe { windows::Win32::UI::WindowsAndMessaging::GetMessageTime() };
                    self.shared
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .additional_sound_gate
                        .real(wparam, lparam, stamp)
                };
                if admit {
                    crate::sound::play(&tag, sound_vol, &sound_pack);
                }
            }
        }
        if !consumed {
            // 【中英失同步自愈 2026-09-11】直通键也回填模式缓存：
            // server 全局会话可能被其他进程切走（QQ 切英文→切 WPS，
            // WPS 本地 g.chinese 仍 true → TestDown 预判错报吞键 →
            // 信任 TestDown 的宿主（WPS）字符蒸发「连字母都没有」，
            // 且旧代码 consumed=false 提前返回永不回填→不自愈）。
            if !test_only {
                let zh = state
                    .get("chinese")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                if g.chinese != zh {
                    g.chinese = zh;
                    crate::langbar::set_mode(zh);
                    note_mode_applied();
                    trace(&format!("自愈: 本地中英态回填 chinese={zh}"));
                }
            }
            return BOOL(0);
        }
        if !test_only || mode_key {
            // 模式键豁免 test 挡板：TestDown 直发切换后必须回填
            // g.chinese/语言栏，否则预判用旧值、英文态错报 TRUE，
            // 宿主不产字（「caps 切换后英文打不进」）。切换响应
            // commit 为空、无组段副作用，update_ui 此时只做状态同步。
            // 【七十七修·回删替换两级通道】数字后 1. 再按 . → 删半角
            // 点+提交「。」。先走 TSF 扩选删除（QQ/记事本等正常宿主）；
            // 宿主 ShiftStart 哑（WinForms/WPS/VSCode 实测 hr=ok
            // moved=0）时回退键盘层注入：SendInput 退格×n + VK_PACKET
            // 文本，队列保序（先删后插），任何宿主通用。注入路径的
            // commit 不走 InsertTextAtSelection（避免插入先于删除的
            // 乱序），update_ui 收空 commit 仅做状态/候选刷新。
            if back > 0 {
                let tsf_ok = {
                    let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.delete_back_ok = false;
                    g
                };
                drop(tsf_ok);
                // 【Esc 撤回光标范围 2026-11】回删前提=焦点有光标——
                // TestDown 探测已过门才到这（esc_caret_ok=Some(true)）；
                // 防御性再核：无光标不回删（Op::DeleteBack 内
                // GetSelection 失败也会 Err，双保险）。
                let _ = run_session(&self.shared, Op::DeleteBack(back as u32), None);
                let deleted = {
                    let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                    let ok = g.delete_back_ok;
                    g.delete_back_ok = false;
                    ok
                };
                trace(&format!("77dbg: 回删 back={} TSF删除={} ", back, deleted));
                if deleted {
                    let _ = update_ui(self.shared.clone(), commit, state);
                } else {
                    Self::inject_back_and_text(back, &commit);
                    let _ = update_ui(self.shared.clone(), String::new(), state);
                }
            } else {
                let _ = update_ui(self.shared.clone(), commit, state);
            }
        }
        BOOL(1)
    }

    /// 【按住键可录·十三修】模态键路分派（dispatch 咽喉调用；模块
    /// 注释见 freq_enter 前）：
    /// · 组合成员落下：组合完整（其余成员皆按）→ 入模态（删词组合
    ///   优先）；不完整 → 回落原路径。成员抬起 → 重估（del 组合全按
    ///   =删词 / freq 组合全按 =调频 / 都散 =退出）。修饰键成员一律
    ///   直通宿主 BOOL(0)（纯修饰，宿主快捷键基座语义不变）；
    /// · 模态中主排数字（0x30-0x39）落下 → Test 层直执行（拾起/对调/
    ///   删除；80ms 同 vk 去重挡 KeyDown 二次到达），BOOL(1) 防宿主
    ///   自产数字；抬起直通。
    /// 返回 None = 非成员/模态未激活，走原路径。
    fn freq_modal_key(&self, wparam: usize, up: bool) -> Option<BOOL> {
        let (fk, dk, active, physical) = {
            let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (
                g.freq_key.clone(),
                g.del_key.clone(),
                g.freq_active,
                g.freq_ctrl_physical,
            )
        };
        let member = |vk: usize| fk.contains(&vk) || dk.contains(&vk);
        if up {
            if active && member(wparam) {
                // 成员抬起 → 重估：删词优先，两组合都散才退出。事件键
                // 的按态**不读 GetKeyState**（TestUp 时刻状态同步不保
                // 险）——含它的组合必不完整，不含它的组合不受本事件影响。
                // 【调频模态堵洞 2026-10-16】ctrl 抬起被本分支消费 →
                // 主分派的 Ctrl+Space 布防（3315 区）跑不到——此处补
                // 布防：space 仍按住则 armed=true，后到的 space up 照样
                // 走模式键通道切中英（默认 freq=ctrl 下「有候选按住
                // Ctrl → 先松 Ctrl 后松 Space」切换失败的病灶）。
                if wparam == 0x11 {
                    let space_held = unsafe { GetKeyState(VK_SPACE.0 as i32) < 0 };
                    ctrl_up_arm_space(&self.shared, space_held);
                }
                let del_held = !dk.contains(&wparam) && combo_held(&dk);
                let freq_held = !fk.contains(&wparam) && combo_held(&fk);
                if del_held {
                    freq_set_delete(&self.shared, true);
                } else if freq_held {
                    freq_set_delete(&self.shared, false);
                } else {
                    freq_exit(&self.shared);
                }
                return Some(BOOL(0));
            }
            // 数字抬起：直通吞掉（不走旧路径 composing 分支）
            if active && (0x30..=0x39).contains(&wparam) {
                return Some(BOOL(0));
            }
            return None;
        }
        // ── down ──
        if active {
            // 【僵尸模态防线】模态中任何**非成员**键到达而两组合物理
            // 全散（KeyUp 被宿主吞掉、模态悬死）：先退出门再放行本键。
            // 仅对物理进入的模态有效（纯 Test 注入宿主松开语义在 TestUp）。
            if !member(wparam) && physical && !combo_held(&fk) && !combo_held(&dk) {
                freq_exit(&self.shared);
                return None;
            }
            // 数字：Test 层直执行（拾起/对调/删除）
            if (0x30..=0x39).contains(&wparam) {
                let idx = if wparam == 0x30 {
                    9
                } else {
                    (wparam - 0x31) as usize
                };
                let dup = {
                    let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                    let d = matches!(&g.freq_last_digit, Some((vk, t))
                        if *vk == wparam && t.elapsed().as_millis() < 80);
                    if !d {
                        g.freq_last_digit = Some((wparam, std::time::Instant::now()));
                    }
                    d
                };
                if !dup {
                    freq_digit(&self.shared, idx);
                }
                return Some(BOOL(1));
            }
            // 成员 down（模态中按下另一组合键，如调频态按 Shift）→
            // 重估子模式（和弦：删词组合完整 → 删词）。事件键按态不读
            // GetKeyState（TestDown 时刻同步不保险）：含它=其余皆按即
            // 完整，不含它=照常逐键查。
            if member(wparam) {
                let del_held = if dk.contains(&wparam) {
                    combo_held_except(&dk, wparam)
                } else {
                    combo_held(&dk)
                };
                if del_held {
                    freq_set_delete(&self.shared, true);
                } else {
                    freq_set_delete(&self.shared, false);
                }
                return Some(BOOL(0));
            }
            return None;
        }
        // ── down 且模态未激活：入口判定（组合成员落下 + 组合完整）。
        if member(wparam) {
            let del_complete = dk.contains(&wparam) && combo_held_except(&dk, wparam);
            let freq_complete = fk.contains(&wparam) && combo_held_except(&fk, wparam);
            if del_complete || freq_complete {
                if stray_modifier_held(&fk, &dk) {
                    return None;
                }
                let keys = if del_complete { &dk } else { &fk };
                if freq_enter(&self.shared, keys, del_complete) {
                    return Some(BOOL(0));
                }
                return None; // 无候选/菜单开 → 回落原路径
            }
            // 成员但组合不完整（如默认下 Shift 先于 Ctrl 落下）→ 原路径
            //（Shift 单击切中英等既有语义不受扰）。
        }
        None
    }

    /// 【导出码表快捷键·十三修】组合命中（任意应用状态，不要求候选
    /// 在窗）：Test 层直执行 + 80ms 同组合去重，BOOL(1) 吃键防宿主
    /// 自产字符；抬起直通。命中即管道 export_schema（与托盘「导出
    /// 码表」同路径：当前方案 + 记忆格式 + 打开导出目录）。
    fn export_key_check(&self, wparam: usize, up: bool) -> Option<BOOL> {
        if up {
            return None;
        }
        let ek = {
            let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.export_key.is_empty() {
                return None;
            }
            g.export_key.clone()
        };
        if !ek.contains(&wparam) || !combo_held_except(&ek, wparam) {
            return None;
        }
        let dup = {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let d = matches!(&g.export_last, Some((vk, t))
                if *vk == wparam && t.elapsed().as_millis() < 80);
            if !d {
                g.export_last = Some((wparam, std::time::Instant::now()));
            }
            d
        };
        if !dup {
            trace("export: 快捷键命中 → 导出当前方案码表");
            let _ = crate::ipc::call(&serde_json::json!({ "op": "export_schema" }));
        }
        Some(BOOL(1))
    }

    /// 【七十六修·键盘层回删+注入】宿主 TSF ShiftStart 静默不动（WinForms/
    /// WPS 实测）时的回删替换通道：SendInput 退格×n + VK_PACKET 逐字符注入
    /// 文本。键盘队列保序（退格先删、文本后插），任何宿主通用。注入的退格
    /// 空态被 TestDown 放行（宿主自删）；VK_PACKET 直产字符不进 IME。
    fn inject_back_and_text(back: u8, text: &str) {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
            KEYEVENTF_KEYUP,
            KEYEVENTF_UNICODE, VIRTUAL_KEY, VK_BACK,
        };
        let kb = |vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let mut backs: Vec<INPUT> = Vec::new();
        for _ in 0..back {
            backs.push(kb(VK_BACK, 0, KEYBD_EVENT_FLAGS(0)));
            backs.push(kb(VK_BACK, 0, KEYEVENTF_KEYUP));
        }
        if !backs.is_empty() {
            unsafe {
                let n = SendInput(&backs, std::mem::size_of::<INPUT>() as i32);
                trace(&format!("77dbg: 注入退格 {} 键", n));
            }
            // 【拆段时序】VSCode（Chromium 异步输入管线）单批 [退格+文本]
            // 的文本先落、退格后删=删错字符（实测 1.。）——退格先发，隔
            // 40ms 让宿主处理完删除再收文本插入。
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        let mut texts: Vec<INPUT> = Vec::new();
        for ch in text.encode_utf16() {
            texts.push(kb(VIRTUAL_KEY(0), ch, KEYEVENTF_UNICODE));
            texts.push(kb(VIRTUAL_KEY(0), ch, KEYEVENTF_KEYUP | KEYEVENTF_UNICODE));
        }
        if !texts.is_empty() {
            unsafe {
                let n = SendInput(&texts, std::mem::size_of::<INPUT>() as i32);
                trace(&format!(
                    "77dbg: 注入文本 {} 键（back={} text={:?}）",
                    n, back, text
                ));
            }
        }
    }

    /// Ctrl+Shift+V 剪贴板上屏：管道取文本（server 校验配置/白名单），
    /// 有文本则插入光标处并吞键。
    fn paste_clipboard(&self, test_only: bool) -> BOOL {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let Some(text) = ipc::clipboard_request(&exe) else {
            return BOOL(0);
        };
        if text.is_empty() {
            return BOOL(0); // 未启用/白名单拒绝/剪贴板空 → 交给系统 Ctrl+Shift+V
        }
        if !test_only {
            let _ = run_session(&self.shared, Op::Insert(text), None);
        }
        BOOL(1)
    }
}

/// 冒烟测试直驱：vk_to_name + 管道引擎往返（不经 msctf/组段/候选窗）。
pub fn test_key(vk: u32) -> i32 {
    let shared = tl_shared().or_else(|| G_SHARED.get().map(|g| g.0.clone()));
    let Some((name, shift, ctrl, alt)) = vk_to_name(vk as usize, false, shared.as_ref()) else {
        eprintln!("hufu-tsf: test_key vk={vk} 无映射");
        return 0;
    };
    let _ = (shift, ctrl, alt);
    let r = ipc::key_request(&name, false, false, false, false, None);
    match r {
        Some((consumed, _commit, _back, _state, _sound, _vol, _pack)) => {
            eprintln!("hufu-tsf: test_key '{name}' → consumed={consumed}");
            if consumed { 1 } else { 0 }
        }
        None => {
            eprintln!("hufu-tsf: test_key '{name}' → 管道失败");
            0
        }
    }
}

/// VK → (引擎键名, shift, ctrl, alt)。不可识别返回 None（直通）。
/// vk → (基础键名, shift, ctrl, alt)。shift = GetKeyState 按下 ||
/// hint（本 DLL 跟踪的 TestDown/KeyDown 状态——32 位宿主 KeyDown 时刻
/// GetKeyState 偶发失准，双保险）。
fn vk_to_name(vk: usize, hint: bool, shared: Option<&SharedRef>,
) -> Option<(String, bool, bool, bool)> {
    let mapped = |name: &str| shared.is_some_and(|s| keymap_has(s, name));
    unsafe {
        let shift = GetKeyState(VK_SHIFT.0 as i32) < 0 || hint;
        let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
        let alt = GetKeyState(VK_MENU.0 as i32) < 0;
        let name = match vk {
            0x20 => "space".to_string(),
            0x0D => "enter".to_string(),
            0x08 => "backspace".to_string(),
            0x09 => "tab".to_string(),
            0x1B => "escape".to_string(),
            0x14 => "capslock".to_string(),
            0x10 => "shift".to_string(),
            0x11 => "ctrl".to_string(),
            0x12 => "alt".to_string(),
            0x25 => "left".to_string(),
            0x26 => "up".to_string(),
            0x27 => "right".to_string(),
            0x28 => "down".to_string(),
            0x21 => "pageup".to_string(),
            0x22 => "pagedown".to_string(),
            // 【全键盘按键映射 2026-11】Home/End/Delete：仅当用户在
            // 按键映射页映射过才返回名字（引擎 run_keymap 处理）；
            // 未映射 → None 直通，升级零差异。F1-F12 同理（VK 0x70-
            // 0x7B）。
            0x24 => {
                let km = mapped("home");
                if km { "home".to_string() } else { return None;
                }
            }
            0x23 => {
                let km = mapped("end");
                if km { "end".to_string() } else { return None;
                }
            }
            0x2E => {
                let km = mapped("delete");
                if km { "delete".to_string() } else { return None;
                }
            }
            0x70..=0x7B => {
                let n = vk - 0x6F;
                let name = format!("f{n}");
                if mapped(&name) { name } else { return None;
                }
            }
            // 【小键盘映射 2026-11】VK 0x60-0x69（NumLock 开启的小键盘
            // 数字）与 0x6A-0x6F（*/-+/.//Enter——NumLock 无关）：仅当
            // 用户映射过才递引擎（num5 等），未映射 None=直通，升级零
            // 差异。与主排数字（VK 0x30-0x39 → Char('5')）身份分开——
            // 主排数字是选重键，小键盘独立映射。数字锁定关闭的 0x60-
            // 0x69 是方向/Home/End 群（VK 0x23/0x24/…），不走本分支。
            0x60..=0x69 => {
                let name = format!("num{}", vk as u8 - 0x60);
                if mapped(&name) { name } else { return None;
                }
            }
            0x6A => { if mapped("nummul") { "nummul".to_string() } else { return None;
                } }
            0x6B => { if mapped("numadd") { "numadd".to_string() } else { return None;
                } }
            0x6D => { if mapped("numsub") { "numsub".to_string() } else { return None;
                } }
            0x6E => { if mapped("numdot") { "numdot".to_string() } else { return None;
                } }
            0x6F => { if mapped("numdiv") { "numdiv".to_string() } else { return None;
                } }
            // 【八十四修·Shift+字母传大写】字母键按 shift 实态保大小写：
            // 旧口径一律 |32 转小写（引擎只知道 shift=true），而引擎的
            // 大写通道（混输缓冲、大写直上屏）都认大写字符——小写+shift
            // 在 mixed_input 关闭时引擎无处落=passthrough，但 TestDown
            // 预判已吞键 → 信任 TestDown 的宿主（资源管理器重命名框等
            // CUAS）字符蒸发「Shift 按住打不出大写」。数字/标点维持
            // 基础键+shift 旧口径（引擎 shift_form 负责）。
            0x41..=0x5A => {
                let c = char::from_u32(vk as u32).unwrap_or(' ');
                (if shift { c } else { c.to_ascii_lowercase() }).to_string()
            }
            0x30..=0x39 => char::from_u32(vk as u32).unwrap_or(' ').to_string(),
            0xBA => ";".to_string(),
            0xBB => "=".to_string(),
            0xBC => ",".to_string(),
            0xBD => "-".to_string(),
            0xBE => ".".to_string(),
            0xBF => "/".to_string(),
            0xC0 => "`".to_string(),
            0xDE => "'".to_string(),
            // 【标点回归】0xDB/0xDC/0xDD 此前缺失 → vk_to_name 返回
            // None → 直通，中文态 [ ] 出不来【】（引擎映射表本就有）
            0xDB => "[".to_string(),
            0xDC => "\\".to_string(),
            0xDD => "]".to_string(),
            _ => return None,
        };
        Some((name, shift, ctrl, alt))
    }
}

#[cfg(test)]
mod keymap_instance_tests {
    use super::*;

    #[test]
    fn initial_state_routes_the_first_mapped_key_without_an_ordinary_key() {
        let shared = Arc::new(Mutex::new(Shared::new()));
        let state = serde_json::json!({
            "keymap": {"f1": "select1"},
            "keymap_idle": {"delete": "toggle"}
        });
        assert_eq!(vk_to_name(0x70, false, Some(&shared)), None);
        assert!(sync_keymaps(&mut shared.lock().unwrap(), &state));
        assert_eq!(vk_to_name(0x70, false, Some(&shared)).unwrap().0, "f1");
        assert_eq!(vk_to_name(0x2e, false, Some(&shared)).unwrap().0, "delete");
    }

    #[test]
    fn keymap_snapshots_replace_both_states_and_accept_explicit_empty_maps() {
        let mut g = Shared::new();
        let first = serde_json::json!({
            "keymap": {"f1": "select1"}, "keymap_idle": {"delete": "toggle"}
        });
        assert!(sync_keymaps(&mut g, &first));
        let old_value = g.keymap["f1"].as_ptr();
        assert!(!sync_keymaps(&mut g, &first));
        assert_eq!(g.keymap["f1"].as_ptr(), old_value);
        let changed = serde_json::json!({
            "keymap": {"f2": "select2"}, "keymap_idle": {"numenter": "commit"}
        });
        assert!(sync_keymaps(&mut g, &changed));
        assert!(!g.keymap.contains_key("f1"));
        assert!(!g.keymap_idle.contains_key("delete"));
        assert_eq!(g.keymap["f2"], "select2");
        assert_eq!(g.keymap_idle["numenter"], "commit");
        assert!(sync_keymaps(&mut g, &serde_json::json!({"keymap": {}, "keymap_idle": {}})));
        assert!(g.keymap.is_empty() && g.keymap_idle.is_empty());
    }

    #[test]
    fn incomplete_or_malformed_keymap_response_preserves_the_entire_snapshot() {
        let mut g = Shared::new();
        let valid = serde_json::json!({
            "keymap": {"f1": "select1"}, "keymap_idle": {"delete": "toggle"}
        });
        assert!(sync_keymaps(&mut g, &valid));
        let raw = g.keymap_last_raw.lock().unwrap().clone();
        let polled_at = g.keymap_polled_at;
        for invalid in [
            serde_json::json!({"error": "offline"}),
            serde_json::json!({"keymap": {"f2": "select2"}}),
            serde_json::json!({"keymap": null, "keymap_idle": {}}),
            serde_json::json!({"keymap": {}, "keymap_idle": []}),
            serde_json::json!({"keymap": {"f2": "select2"}, "keymap_idle": {"delete": 42}}),
            serde_json::json!({"error": "bad", "keymap": {}, "keymap_idle": {}}),
        ] {
            assert!(!sync_keymaps(&mut g, &invalid));
            assert_eq!(g.keymap.len(), 1);
            assert_eq!(g.keymap["f1"], "select1");
            assert_eq!(g.keymap_idle.len(), 1);
            assert_eq!(g.keymap_idle["delete"], "toggle");
            assert_eq!(*g.keymap_last_raw.lock().unwrap(), raw);
            assert_eq!(g.keymap_polled_at, polled_at);
        }
    }

    #[test]
    fn idle_keymap_refresh_attempt_is_throttled_even_without_a_response() {
        let mut first = Shared::new();
        let mut second = Shared::new();
        let now = std::time::Instant::now();
        assert!(keymap_poll_due(&mut first, now));
        assert!(!keymap_poll_due(&mut first, now + std::time::Duration::from_millis(4999)));
        assert!(keymap_poll_due(&mut first, now + std::time::Duration::from_secs(5)));
        assert!(!keymap_poll_due(&mut first, now + std::time::Duration::from_secs(5)));
        assert!(keymap_poll_due(&mut second, now));
    }

    #[test]
    fn conditional_key_routes_use_the_owning_shared_snapshot() {
        let first = Arc::new(Mutex::new(Shared::new()));
        let second = Arc::new(Mutex::new(Shared::new()));
        first.lock().unwrap().keymap.insert("f1".into(), "select1".into());
        {
            let mut g = second.lock().unwrap();
            g.keymap.insert("f2".into(), "select2".into());
            g.keymap.insert("num5".into(), "select5".into());
            g.keymap_idle.insert("delete".into(), "toggle".into());
            g.keymap_idle.insert("numenter".into(), "commit".into());
            g.keymap_idle.insert("shiftright".into(), "select2".into());
        }
        let route = |vk, shared| vk_to_name(vk, false, Some(shared)).map(|v| v.0);
        assert_eq!(route(0x70, &first).as_deref(), Some("f1"));
        assert_eq!(route(0x70, &second), None);
        assert_eq!(route(0x71, &first), None);
        assert_eq!(route(0x71, &second).as_deref(), Some("f2"));
        assert_eq!(route(0x65, &first), None);
        assert_eq!(route(0x65, &second).as_deref(), Some("num5"));
        assert_eq!(route(0x2e, &first), None);
        assert_eq!(route(0x2e, &second).as_deref(), Some("delete"));
        assert!(!keymap_has(&first, "numenter"));
        assert!(keymap_has(&second, "numenter"));
        assert!(!keymap_has(&first, "shift"));
        assert!(keymap_has(&second, "shift"));
        assert_eq!(vk_to_name(0x70, false, None), None);
    }
}

/// 【选重闪帧 2026-10-09】数字选重键 → 页内下标（1..9→0..8，0=第10→9）。
fn rank_key_index(name: &str) -> Option<usize> {
    let mut it = name.chars();
    let c = it.next()?;
    if it.next().is_some() {
        return None;
    }
    match c {
        '1'..='9' => Some(c as usize - '1' as usize),
        '0' => Some(9),
        _ => None,
    }
}

/// ── 编辑会话 ──────────────────────────────────────────────
enum Op {
    StartPreedit(String),
    SetPreedit(String),
    Commit(String),
    /// 焦点冲销专用（编码形态空冲销）：执行前先验选区是否仍在组段内
    /// ——未离段=宿主焦点抖动（Excel cell editor 组段后重声明焦点），
    /// 保组段不冲销；离段=真切换，空文本清段不落字母（防 WPS 残留）。
    CommitFocusRevoke,
    /// 【四十五修·切输入法收窗】无条件空冲销（切走输入法：清空组段
    /// 文本不落字母、结束组段——不做选区判定，切走即冲）。
    ClearComp,
    /// 提前上屏：先提交前缀（结束当前组段），再开新组段继续显示剩余
    CommitAndRepreedit(String, String),
    /// 无组段直接插入文本（剪贴板上屏）
    Insert(String),
    /// 回删已上屏字符（数字后「1.」再按 . 换「。」：先删旧点再提交句号）
    DeleteBack(u32),
    /// 【三十一修·反查提示窗锚】无组段帧（反查刚进入）的纯锚查询：
    /// 不建组段不动文本，只跑 query_caret（无组段分支走 selection
    /// 插入点）——提示窗锚=实时光标而非 sticky 旧位。
    QueryAnchor,
    /// 【Esc 撤回光标范围 2026-11】光标可用性探测：GetSelection 成功
    /// = 焦点有光标（可编辑）；失败（TF_E_NOSELECTION / 无上下文）
    /// = 无光标。结果写 shared.esc_caret_ok（Some(bool)），空态 Esc
    /// 撤回预判的第二道门。只读不动文本。
    QueryCaret,
    /// 【组段复活·recover 专用 2026-10-12 十次】与 SetPreedit 的死句柄
    /// 路同语义但**Ghost 不写**：读不到文档（裂脑档）时盲开组段=复制
    /// 字母（Notepad3 只写不读仓实锤）——报错重试到安定/窗口过期。键
    /// 路的 SetPreedit 不走本 op（用户键绝不能丢）。
    ResurrectPreedit(String),
}

#[implement(ITfEditSession)]
struct EditSession {
    shared: SharedRef,
    op: Op,
    /// 显式目标上下文（失焦冲销 = 旧文档；None = 当前焦点）。
    ctx_override: Option<ITfContext>,
    /// 【焦点代际 2026-09-09】请求时的 focus_epoch：异步档（0xA）会话
    /// 排队执行可能晚于焦点切换——ctx_override 是请求时的旧文档，
    /// 执行时若代际已变，继续写=文字/组段落进旧应用（切窗「打不出
    /// 字/候选漂移」残余竞态）。执行前比对，不符即丢弃本会话。
    epoch: u64,
    /// 【结果回传 2026-09-11】RequestEditSession 的返回值只反映「受理」
    /// 不反映执行——旧实现 run_session 把受理当成功上抛（状态假阳
    /// 性：上屏实际失败但调用方当成功清了本地状态）。回调把执行结果
    /// 写进槽位；同步档（0x6 回调内联）受理后即可读真实结果。
    /// None = 调用方不关心（焦点冲销等一次性路径）。
    result_slot: Option<std::sync::Arc<std::sync::Mutex<Option<bool>>>>,
    /// 【陈旧闸 2026-10-12】请求出生时刻：Chromium 系对同步请求也可能
    /// 回 TS_S_ASYNC 偷换排队——回调执行可能晚于宿主状态巨变（菜单
    /// 收场焦点风暴），此刻写组段/清孤儿=闪退（0xC0000409 实锤）。
    /// 写类 op 执行时超龄（>800ms）直接 no-op。键流会话恒内联执行
    /// （出生≈执行），永不触闸。
    born: std::time::Instant,
}

impl ITfEditSession_Impl for EditSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        trace("DoEditSession enter");
        // 【陈旧闸 2026-10-12】被宿主偷换排队的写类会话：执行时距出生
        // 已 >800ms=宿主状态早已巨变（菜单收场/焦点风暴），写组段/清
        // 孤儿在此刻执行=闪退实锤。直接 no-op（读类照跑无害）。
        if self.born.elapsed() > std::time::Duration::from_millis(800)
            && matches!(self.op, Op::SetPreedit(_) | Op::StartPreedit(_))
        {
            trace(&format!(
                "DoEditSession: 会话陈旧 {}ms → 丢弃（防过期写）",
                self.born.elapsed().as_millis()
            ));
            return Ok(());
        }
        // 【重入死锁防护 2026-09-09】标记本线程进入 edit session：
        // 期间宿主回调链内触发的 OnSetFocus 延迟（见 OnSetFocus 处），
        // 出口回放（此刻 shared 锁空闲、焦点状态已稳定）。
        edit_session_enter();
        let r = self.do_edit_session(ec);
        edit_session_exit();
        if let Some((f, p)) = take_deferred_focus() {
            trace("DoEditSession: 回放延迟焦点事件（session 内触发）");
            let _ = handle_set_focus(&self.shared, f.as_ref(), p.as_ref());
        }
        // 执行结果落槽（run_session 同步档受理后读取上抛）
        if let Some(slot) = &self.result_slot {
            if let Ok(mut s) = slot.lock() {
                *s = Some(r.is_ok());
            }
        }
        trace(&format!("DoEditSession exit ok={}", r.is_ok()));
        r
    }
}

impl EditSession_Impl {
    fn do_edit_session(&self, ec: u32) -> Result<()> {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        // 【焦点代际守卫 2026-09-09】请求→执行之间焦点已变（异步档排队/
        // 宿主消息泵延迟）：本会话的目标文档是旧焦点——丢弃，防止组段
        // 句柄/文字写进旧应用（g.composition 被指向旧文档后，下一键
        // SetText 打不进新应用=「打不出字」，候选锚新光标=「漂移」）。
        if g.focus_epoch != self.epoch {
            trace("edit session: 焦点代际不符——丢弃旧文档会话");
            return Err(Error::from(HRESULT(-2147467259)));
        }
        let ctx = match self.ctx_override.clone() {
            Some(c) => c,
            None => g
                .focus_context()
                .ok_or_else(|| Error::from(HRESULT(-2147467259)))?,
        };
        // 【四十一修·键路由上下文锁定】WPS 多标签（表格+文档同进程）实
        // 锤：GetFocus 中途反复报表格上下文（切换后焦点声明摇摆），补
        // 显/轮询帧经 run_session(None)→focus_context 拿到表格 → 候选
        // 窗在"文档光标"与"表格打过字的单元"间按一键一跳（用户实测
        // 步骤：表格打字→回文档打字→来回跳）。键会话真实 ctx 在此记
        // 录；后续无显式 ctx 的会话（poll 补显等）优先复用它——补显=
        // 重画键事件建立的会话状态，本就该用键的上下文。
        g.last_key_ctx = Some(ctx.clone());
        match &self.op {
            Op::QueryAnchor => {
                // 【三十一修】只查锚不动文本（无组段帧：反查提示窗）
                query_caret(&mut g, &ctx, ec);
                Ok(())
            }
            Op::QueryCaret => {
                // 【Esc 撤回光标范围 2026-11】GetSelection 成功=焦点有
                // 光标（可编辑，Esc 撤回可用）；失败=无光标（空态 Esc
                // 不吞=正常 Esc 功能）。结果落 esc_caret_ok 缓存。
                let ok = selection_range(&ctx, ec).is_ok();
                trace(&format!("esc caret probe: GetSelection ok={ok}"));
                g.esc_caret_ok = Some(ok);
                Ok(())
            }
            Op::ResurrectPreedit(text) => {
                // 【recover 专用复活 2026-10-12 十次】Ghost=读不到文档
                //（Notepad3 只写不读仓）→ 盲写=复制字母，拒绝并重试；
                // 可读（NotFound=自清/Cleared=清掉）才重组段。
                // 【嫌疑标记化 2026-10-12】只清杀段挂的嫌疑文本。
                let suspect = g.orphan_suspect.take().unwrap_or_default();
                drop(g);
                match clear_orphan_preedit(&ctx, ec, &suspect) {
                    OrphanResult::Ghost => {
                        trace("ResurrectPreedit: 裂脑档——拒绝盲写，待重试");
                        Err(Error::from(HRESULT(-2147467259)))
                    }
                    other => {
                        let _ = other;
                        trace("ResurrectPreedit: 文档可读——孤儿已处理，重组段");
                        start_preedit_on(&ctx, &self.shared, ec, &text)
                    }
                }
            }
            Op::StartPreedit(text) => {
                // 标准 IME 流程：选区范围 → StartComposition → 组段内 SetText。
                // （InsertTextAtSelection 在真实应用上下文会报 TF_E_SYNCHRONOUS）
                // 【孤儿回收·嫌疑标记化 2026-10-12 三次】只清杀段挂的
                // 嫌疑文本——正常上屏后 preedit_last 与正文同形，按它清
                // =吞字（用户实锤 d; d; 后「哪个」→「哪」）。
                {
                    let suspect = g.orphan_suspect.clone();
                    if let Some(old_preedit) = suspect.filter(|s| !s.is_empty()) {
                        trace("StartPreedit: 嫌疑孤儿回收（杀段挂标）");
                        let _ = g.orphan_suspect.take();
                        drop(g);
                        // 键路不阻塞：清尽力、写无条件（同 SetPreedit 路）。
                        let _ = clear_orphan_preedit(&ctx, ec, &old_preedit);
                        // 重新拿锁继续标准流程
                        g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                    }
                }
                let cc: ITfContextComposition = ctx.cast()?;
                trace("SP: cast ok");
                let range: ITfRange = selection_range(&ctx, ec)?;
                trace("SP: GetSelection ok");
                // 【幻影选区塌缩 2026-10-12】Chromium 系（QQ/VSCode）在
                // 上屏后把选区留在「已上屏词末字」上（1 字宽）——本键
                // SetText 会替换掉该字=吞字（用户实锤 d;d;「哪个哪个」→
                // 「哪哪个」；SP探针 读="个个"=选区盖着「个」）。塌缩它。
                // 【死锁修】末字从已持有的 g 读出传入，助手内不再拿锁。
                let phantom_tail = g
                    .last_commit_text
                    .chars()
                    .last()
                    .map(|c| c.to_string());
                if phantom_tail.is_some()
                    && collapse_phantom_selection(phantom_tail, &ctx, ec, &range)
                {
                    trace("SP: 幻影选区（上屏末字残留）——塌缩到光标");
                }
                let sink: ITfCompositionSink = CompSinkObj {
                    shared: self.shared.clone(),
                }
                .into();
                let comp: ITfComposition = match unsafe { cc.StartComposition(ec, &range, &sink) } {
                    Ok(c) => c,
                    Err(e) => {
                        trace(&format!(
                            "SP: StartComposition err 0x{:08X}",
                            e.code().0 as u32
                        ));
                        return Err(e);
                    }
                };
                trace("SP: StartComposition ok");
                // 新段：首键重新真实锚定
                g.seg_key_index = 1;
                // 【QQ 首键滞后·新段 est 基数重置 2026-10-08】est_x 在段
                // 起点（上屏已前移/Esc 光标回段起点），本段 0 键——若不
                // 归零，旧段遗留 last_raw>0 使新段首键 d_est=0 → lag=0
                // → 滞后签名永不触发，QQ 冷启动后被钉死在段起点（trace
                // 实锤 seg1sel est=(421,759)=rect.left 连环 lag=0）。
                g.caret_est_last_raw = 0;
                let crange: ITfRange = unsafe { comp.GetRange()? };
                let wstr: Vec<u16> = text.encode_utf16().collect();
                unsafe { crange.SetText(ec, 0, &wstr)? };
                trace("SP: SetText ok");
                // 【组段下划线·CUAS】编码文本打上「输入中」属性——
                // 32 位/UWP/开始菜单（CUAS 渲染）据此画下划线。
                unsafe { crate::displayattr::mark_range_input(ec, &ctx, &crange) };
                // 选区跟随到组段末尾（否则下次插入点停在开头）
                let _ = set_selection_at_end(&ctx, ec, &crange);
                // 【十七次修正·SP 同步 raw】监控实锤（04:11:19）：SP 不更
                // 新 cur_raw_len，重校把旧段 last_raw=19 当新段基准，下一
                // 键 d=2-19=-17 → est 跳 -188px（窗被拽出屏）。
                g.cur_raw_len = text.chars().filter(|c| c.is_ascii()).count();
                g.composition = Some(comp);
                // 【特化删除 2026-11】虎魄 qie 首键分支已删——统一
                // query_caret 标准链。
                query_caret(&mut g, &ctx, ec);
                Ok(())
            }
            Op::SetPreedit(text) => {
                // 【组段漂移自愈 2026-09-09】选区已离段（用户点了别处，
                // 宿主未按契约终止组段）——弃旧段在当前光标处重组段，
                // 否则本键的预编辑写进旧位置（「首键不在光标处」）。
                if composition_drifted(&g, &ctx, ec) {
                    trace("SetPreedit: 选区离段——重组段跟随光标");
                    if let Some(comp) = g.composition.clone() {
                        end_comp_clear(ec, &comp);
                    }
                    g.composition = None;
                    drop(g);
                    return start_preedit_on(&ctx, &self.shared, ec, &text);
                }
                let comp = match g.composition.clone() {
                    Some(c) => c,
                    // 【组段复活·None 路 2026-10-12】宿主终止回调已把
                    // 句柄清空（点击候选窗/菜单抢焦点的标准时序）——
                    // 本键带文本即复活：孤儿回收后原位重组段（poll 复活
                    // 与次键自愈同一出口）。【四次·去 composing 依赖】
                    // 菜单收场后 composing 旗也会被各路清理置假（自动
                    // 测试实锤：退格路 SetPreedit 静默落 E_FAIL=字母
                    // 残留主因）——句柄死+有文本就复活，旗不可信。
                    None if !text.is_empty() => {
                        trace("SetPreedit: 组段句柄已被终止清空——孤儿回收后重组段");
                        let old_preedit = g.orphan_suspect.take().unwrap_or_default();
                        drop(g);
                        // 【读可用宿主尽力清 2026-10-12 十次】Notepad3 类
                        // 仓只写不读（GetText 恒空）——Ghost 也是常态，
                        // 绝不能阻塞用户键：清尽力（Chromium 系能清），
                        // 写无条件。【嫌疑标记化】无标记=正常上屏后=不清。
                        if !old_preedit.is_empty() {
                            let _ = clear_orphan_preedit(&ctx, ec, &old_preedit);
                        }
                        return start_preedit_on(&ctx, &self.shared, ec, &text);
                    }
                    None => return Err(Error::from(HRESULT(-2147467259))),
                };
                let range: ITfRange = unsafe { comp.GetRange()? };
                let wstr: Vec<u16> = text.encode_utf16().collect();
                if unsafe { range.SetText(ec, 0, &wstr) }.is_err() {
                    // 自愈：组段已被应用/焦点切换单方面终止（SetText 失败）——
                    // 弃死句柄，在当前上下文全新 StartComposition
                    // （此前表现为「有候选但中文永远上不了屏」）。
                    // 【孤儿字母回收·嫌疑标记化 2026-10-12】只清杀段挂的
                    // 嫌疑文本（EndComposition 自愈路组段刚死，preedit_last
                    // 与正文同形是常态——按它清=吞字）。
                    trace("SetPreedit: 死组段，自愈重开");
                    let _ = unsafe { comp.EndComposition(ec) };
                    g.composition = None;
                    let old_preedit = g.orphan_suspect.take().unwrap_or_default();
                    drop(g);
                    // 同 None 路：清尽力、写无条件（键路不阻塞）。
                    if !old_preedit.is_empty() {
                        let _ = clear_orphan_preedit(&ctx, ec, &old_preedit);
                    }
                    return start_preedit_on(&ctx, &self.shared, ec, text);
                }
                // 【组段下划线·CUAS】编码更新后重打属性（SetText 会
                // 重置 range 属性——每键重标）。
                unsafe { crate::displayattr::mark_range_input(ec, &ctx, &range) };
                // 【逐键跟随最新光标 2026-09-12 定版】用户拍板：打一个
                // 编码/字母，窗就跟到最新光标处（不是旧的「上屏动一
                // 次、段内钉住」）。段内每键两步：
                // ①SetSelection 推选区到编码尾——宿主随之移动插入符
                //（Chromium 系实测有效：Typora 键 u→r 锚 184→195 前进；
                // Win11 记事本插入符也只按 selection 画）。
                // ②查锚：打包/UWP 壳走系统插入符（其 GetTextExt
                // 常态失败；①已推 caret 到编码尾）；其余走
                // GetTextExt 编码尾。失败回落系统插入符，再失败保留
                // 旧锚并武装 60ms 重查（Chromium 布局跨帧竞态自愈：
                // SetText 后同帧双查也等不到，60ms 后必得新位置）。
                let _ = set_selection_at_end(&ctx, ec, &range);
                // 估算链输入：当前编码长（失败帧推算用）。
                g.cur_raw_len = text.chars().filter(|c| c.is_ascii()).count();
                g.seg_key_index += 1;
                // 【特化删除 2026-11】跟打器（虎魄 qie 段模型/晴pain est
                // 豁免）分支已删——统一标准链：打包/UWP 壳走系统插入
                // 符，其余（含全部跟打器）query_caret。
                if host_is_packaged() || focus_is_uwp_shell() {
                    if let Some(r) = gui_caret_fallback() {
                        g.caret = Some(r);
                    } else {
                        query_caret(&mut g, &ctx, ec);
                    }
                } else {
                    query_caret(&mut g, &ctx, ec);
                }
                Ok(())
            }
            Op::CommitFocusRevoke => {
                // 【Excel 保组段 2026-09-12 三修】焦点冲销专用变体：冲销
                // 前先验选区——仍在组段内=焦点从未真正离开（Excel cell
                // editor 组段后重声明焦点：即时 4ms 型与首格 256ms 型
                // 两型实测；docmgr 每次新建对象身份判定无效；时窗放宽
                // 会误吞真切换）——保组段直接返回。真切换/切格选区必被
                // 宿主挪走（drifted）→ 照旧冲销（空文本清段不落字母，
                // 防 WPS A1 残留）。空格清屏走普通 Commit 不受影响。
                let drifted = composition_drifted(&g, &ctx, ec);
                if !drifted && g.composition.is_some() && !g.preedit_last.is_empty() {
                    trace("CommitFocusRevoke: 选区在段内（宿主焦点抖动）——保组段");
                    g.focus_revoke_kept = true;
                    return Ok(());
                }
                trace("CommitFocusRevoke: 选区离段——真切换冲销");
                if let Some(comp) = g.composition.clone() {
                    if drifted {
                        end_comp_clear(ec, &comp);
                    } else if let Ok(range) = unsafe { comp.GetRange() } {
                        let empty: Vec<u16> = Vec::new();
                        let _ = unsafe { range.SetText(ec, 0, &empty) };
                        let _ = unsafe { comp.EndComposition(ec) };
                    }
                }
                g.composition = None;
                Ok(())
            }
            // 【四十五修·切输入法收窗】无条件清段：组段文本置空 + 结束
            //（切走输入法 = 拼音不落文档，微软拼音同款行为）。
            Op::ClearComp => {
                trace("ClearComp: 切输入法空冲销");
                if let Some(comp) = g.composition.clone() {
                    if let Ok(range) = unsafe { comp.GetRange() } {
                        let empty: Vec<u16> = Vec::new();
                        let _ = unsafe { range.SetText(ec, 0, &empty) };
                        let _ = unsafe { comp.EndComposition(ec) };
                    }
                }
                g.composition = None;
                Ok(())
            }
            Op::Commit(text) => {
                // 【功能词拦截 2026-09-06】{加词}：不上屏，弹加词小窗
                //（词+码 → server /api/user_word/add）；{加权}：不上屏，
                // 弹加权小窗（/jq → server 反查最优码提权）；{隐藏候选}：
                // 不上屏，只收起候选窗。三者都先把组段清空结束（preedit
                // 里的 /jc 之类不落文档）。
                if text == "{加词}" || text == "{加权}" || text == "{隐藏候选}" {
                    if let Some(comp) = g.composition.clone() {
                        if let Ok(range) = unsafe { comp.GetRange() } {
                            let empty: Vec<u16> = Vec::new();
                            let _ = unsafe { range.SetText(ec, 0, &empty) };
                            let _ = unsafe { comp.EndComposition(ec) };
                        }
                    }
                    g.composition = None;
                    // 【弹窗前清残留 2026-09-12 十四修】功能词
                    // 上屏瞬间 update_ui 已渲染过（终极门此刻未生效——
                    // is_open 尚为 false），主线程候选窗（「加权」候选
                    // 残留）会一直挂到小窗关闭。自动复现实锤：弹窗后
                    // 两个可见候选窗（记事本光标处残留 + 词框 TL）。
                    // 【清 last_show 2026-09-12 二十三修】用户实锤「词框
                    // 打什么编码都显示「、」」——弹窗前的旧候选帧
                    //（「/」的顿号候选）留在 g.last_show，词框首键前
                    // tick 复渲染拿它=「、」闪显/污染。弹窗即清。
                    if text == "{加词}" {
                        g.last_show = None;
                        if let Some(c) = g.cand2.as_mut() {
                            c.hide_now();
                        }
                        drop(g);
                        // 【server 会话重置 2026-09-12 二十四修】用户实锤
                        // 「词框打什么编码都显示「、」」——主文档与词框共用
                        // 同一个 server session，「/」的顿号候选（或探测键
                        // 残留 raw，实测 w 首帧返回「得」「怎么」=d 残留）
                        // 会污染词框首键候选。弹窗即 reset，词框从干净
                        // 会话开始。
                        let _ = crate::ipc::call(&serde_json::json!({"op": "reset"}));
                        crate::addword::open();
                    } else if text == "{加权}" {
                        g.last_show = None;
                        if let Some(c) = g.cand2.as_mut() {
                            c.hide_now();
                        }
                        drop(g);
                        let _ = crate::ipc::call(&serde_json::json!({"op": "reset"}));
                        crate::addword::open_weight();
                    } else {
                        if crate::addword::in_window_thread() {
                            tl_cand_hide();
                        } else if let Some(c) = g.cand2.as_mut() {
                            c.hide();
                        }
                    }
                    return Ok(());
                }
                // 【组段漂移自愈 2026-09-09】上屏前同款检测：选区离段
                //（用户点击别处、宿主未终止组段）时旧段锚在旧位——弃段
                // 走下方「无组段直插」在光标处落字，否则整词上到旧位置。
                if composition_drifted(&g, &ctx, ec) {
                    trace("Commit: 选区离段——弃旧段改光标直插");
                    if let Some(comp) = g.composition.clone() {
                        end_comp_clear(ec, &comp);
                    }
                    g.composition = None;
                }
                // 【特效退役 2026-09-22】上屏包围盒采集(GetTextExt)与
                // learn/maybe_fire 全撤——提交路径少两次范围查询,更快。
                if let Some(comp) = g.composition.clone() {
                    let range: ITfRange = unsafe { comp.GetRange()? };
                    let wstr: Vec<u16> = text.encode_utf16().collect();
                    // 【空格清屏修复 2026-09-09】组段 SetText 失败（焦点
                    // 已切/组段被宿主终止）原实现直接 ? 上抛：server 端
                    // session 已清（空格已消费）而文本没落进文档——候选
                    // 有字但屏清了（多人实录，切窗恢复）。自愈：终止死组
                    // 段后在当前 context 直插保字（照 SetPreedit 自愈先例）。
                    let set_ok = unsafe {
                        // 【组段下划线·CUAS】提交前清「输入中」属性——
                        // 否则下划线残留到已上屏文本（属性跟 range 走）。
                        crate::displayattr::unmark_range(ec, &ctx, &range);
                        range.SetText(ec, 0, &wstr).is_ok()
                    };
                    if set_ok {
                        let _ = unsafe { comp.EndComposition(ec) };
                        // 提交后选区放到已提交文本之后
                        let _ = set_selection_at_end(&ctx, ec, &range);
                        // 【幻影选区识别数据 2026-10-12】Chromium 会把选
                        // 区推回「末字 1 字宽」——下一键塌缩识别用。
                        g.last_commit_text = text.clone();
                    } else {
                        trace("Commit: 死组段 SetText 失败——自愈直插保字");
                        let _ = unsafe { comp.EndComposition(ec) };
                        // 【孤儿字母回收·嫌疑标记化 2026-10-12】只清杀段
                        // 挂的嫌疑文本（正常上屏后 preedit_last 与正文同
                        // 形——按它清=吞字，用户实锤 d; d; 「哪个」→「哪」）。
                        let old_preedit = g.orphan_suspect.take().unwrap_or_default();
                        if !old_preedit.is_empty() {
                            let _ = clear_orphan_preedit(&ctx, ec, &old_preedit);
                        }
                        if !text.is_empty() {
                            if let Ok(r2) = selection_range(&ctx, ec) {
                                let _ = unsafe { r2.SetText(ec, 0, &wstr) };
                                let _ = set_selection_at_end(&ctx, ec, &r2);
                            }
                        }
                        g.last_commit_text = text.clone();
                    }
                } else if !text.is_empty() {
                    // 无活动组段的直接提交（如开头标点「，」）：
                    // 在当前选区（插入点）处插入文本，等价于 StartPreedit 的定位流程但不开组段
                    // 【孤儿回收·嫌疑标记化 2026-10-12 八次】只清杀段挂的
                    // 嫌疑文本。原「死句柄+preedit_last 非空即清」在正常
                    // 上屏后同样成立（上屏清句柄、preedit_last 留旧词）=
                    // 下一键把刚上屏的词当孤儿删掉（吞字）。杀段挂标是唯
                    // 一可信的孤儿信号。
                    if g.composition.is_none() {
                        let old_preedit = g.orphan_suspect.take().unwrap_or_default();
                        if !old_preedit.is_empty() {
                            drop(g);
                            // Ghost 时也照插（写会落真文档，上屏字不能丢）；
                            // 孤儿等下一拍 recover 安定后补清。
                            let _ = clear_orphan_preedit(&ctx, ec, &old_preedit);
                            g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                        }
                    }
                    let range = selection_range(&ctx, ec)?;
                    let wstr: Vec<u16> = text.encode_utf16().collect();
                    unsafe {
                        range.SetText(ec, 0, &wstr)?;
                    }
                    let _ = set_selection_at_end(&ctx, ec, &range);
                    g.last_commit_text = text.clone();
                }
                g.composition = None;
                // 【增量估算 2026-09-12 十一次修正·记事本同款数据流】
                // 上屏文本宽度直接加进步进位置（0.6 全角/0.41 半角×行
                // 高）；新段编码从 0 起数。est 不算绝对位置只算步进——
                // 每键一个 +N 矩形，与记事本真实查询的数据流同形。
                // 【特化删除 2026-11】hupo_had_commit 句内顶屏标记
                //（虎魄 qie 段模型专用）已随特化链删除。
                // 【三十四修·段间键宽自校准】单 CJK 字上屏 → 记待采样旗：
                // 下一段首键锚点 − 本段 sticky 落点 = 真实全角字宽（观察
                // 量，零估算），半之即半角键宽。多字/整句上屏不采样。
                if text.chars().count() == 1
                    && is_cjk_fullwidth(text.chars().next().unwrap_or(' '))
                {
                    g.commit_cjk1 = true;
                }
                if g.caret_est_line_h > 0 {
                    let mut w = 0.0f32;
                    for c in text.chars() {
                        // 【三十四修·估宽用校准键宽】全角=2×unit（校准后即
                        // 真实字宽）、半角=unit——替代 0.41/0.6×行高的粗略
                        // 系数（实测 WPS 行高 18 时估 10.8 vs 真实 22，est
                        // 落后真值 → 过期 GetTextExt 被放行=回弹温床）。
                        w += if c.is_ascii() {
                            if g.caret_est_unit_w > 0.5 {
                                g.caret_est_unit_w
                            } else {
                                g.caret_est_line_h as f32 * 0.41
                            }
                        } else if g.caret_est_unit_w > 0.5 {
                            g.caret_est_unit_w * 2.0
                        } else {
                            g.caret_est_line_h as f32 * 0.6
                        };
                    }
                    g.caret_est_x += w as i32;
                    g.caret_est_wrap += w as i32;
                    g.caret_est_last_raw = 0;
                    // 【三十八修补】上屏重置步宽校准采样点为哨兵
                    //（est 前移是估算值不能当基准，下个重校只记点
                    // 不出样本——新段需要两个真实重校才有干净样本）。
                    g.caret_est_cal_raw = -1;
                    g.caret_est_cal_x = 0;
                }
                Ok(())
            }
            Op::CommitAndRepreedit(commit_text, preedit) => {
                // 【功能词拦截 2026-09-06b】提前上屏路径（pending 收口+
                // 新编码并存）也会带出 {加权}/{加词}——不落文档：弹窗，
                // 剩余 preedit 继续组句（与 Op::Commit 拦截同语义）。
                if commit_text == "{加词}" || commit_text == "{加权}" || commit_text == "{隐藏候选}"
                {
                    // 先处理剩余 preedit / 候选窗（用 g），最后才 drop 弹窗
                    if !preedit.is_empty() {
                        let cc: ITfContextComposition = ctx.cast()?;
                        let range: ITfRange = selection_range(&ctx, ec)?;
                        let sink: ITfCompositionSink = CompSinkObj {
                            shared: self.shared.clone(),
                        }
                        .into();
                        let comp: ITfComposition =
                            unsafe { cc.StartComposition(ec, &range, &sink)? };
                        let crange: ITfRange = unsafe { comp.GetRange()? };
                        let wstr2: Vec<u16> = preedit.encode_utf16().collect();
                        unsafe { crange.SetText(ec, 0, &wstr2)? };
                        let _ = set_selection_at_end(&ctx, ec, &crange);
                        g.composition = Some(comp);
                        // 【十四次修正】C&R 顶屏重开段不重置键计数（同
                        // 位置续打，首查也过连续性过滤）。
                        // 【十七次修正】raw 同步（防重校吸入旧段 last_raw）。
                        g.cur_raw_len = preedit.chars().filter(|c| c.is_ascii()).count();
                        query_caret(&mut g, &ctx, ec);
                    } else {
                        g.composition = None;
                    }
                    if commit_text == "{隐藏候选}" {
                        if let Some(c) = g.cand2.as_mut() {
                            c.hide_now();
                        }
                    } else {
                        let weighted = commit_text == "{加权}";
                        drop(g);
                        crate::tsf::trace("CommitAndRepreedit 拦截功能词（提前上屏路径）");
                        if weighted {
                            crate::addword::open_weight();
                        } else {
                            crate::addword::open();
                        }
                    }
                    return Ok(());
                }
                // 1) 提交前缀：组段文本置为 commit → EndComposition 落地
                // 【空格清屏修复】与 Op::Commit 同款自愈：死组段 SetText
                // 失败时直插保字，不让已消费的 commit 丢失。
                // 【组段漂移自愈 2026-09-09】选区离段同款：弃段走直插，
                // 重开组段（第 2 步）本就读当前选区=剩余编码落在光标处。
                if composition_drifted(&g, &ctx, ec) {
                    trace("C&R: 选区离段——弃旧段改光标直插");
                    if let Some(comp) = g.composition.clone() {
                        end_comp_clear(ec, &comp);
                    }
                    g.composition = None;
                }
                // 【特效退役 2026-09-22】包围盒采集与 learn/fire 撤除
                if let Some(comp) = g.composition.clone() {
                    let range: ITfRange = unsafe { comp.GetRange()? };
                    let wstr: Vec<u16> = commit_text.encode_utf16().collect();
                    let set_ok = unsafe {
                        // 【组段下划线·CUAS】顶屏提交前同样清属性。
                        crate::displayattr::unmark_range(ec, &ctx, &range);
                        range.SetText(ec, 0, &wstr).is_ok()
                    };
                    if set_ok {
                        // 【增量估算 2026-09-12 十一次修正】不再做上屏
                        // 瞬间重校（真实/估算两套位置交替=抖动与远跳的
                        // 根源，用户拍板「按记事本那样」）。估算=纯步进：
                        // 上屏加 commit 宽，新段编码从 0 起数；点击后首
                        // 段真实查询天然重校。
                        let _ = unsafe { comp.EndComposition(ec) };
                        let _ = set_selection_at_end(&ctx, ec, &range);
                    } else {
                        trace("C&R: 死组段 SetText 失败——自愈直插保字");
                        let _ = unsafe { comp.EndComposition(ec) };
                        if !commit_text.is_empty() {
                            if let Ok(r2) = selection_range(&ctx, ec) {
                                let _ = unsafe { r2.SetText(ec, 0, &wstr) };
                                let _ = set_selection_at_end(&ctx, ec, &r2);
                            }
                        }
                    }
                } else if !commit_text.is_empty() {
                    let range = selection_range(&ctx, ec)?;
                    let wstr: Vec<u16> = commit_text.encode_utf16().collect();
                    unsafe {
                        range.SetText(ec, 0, &wstr)?;
                    }
                    let _ = set_selection_at_end(&ctx, ec, &range);
                }
                g.composition = None;
                // 2) 重开组段显示剩余预编辑
                // 【二十四次修正】顶屏上屏「字宽<编码宽」光标回退——置
                // 顶屏钳位许可：候选窗原地等光标追回再跟（点击换位的
                // SP 路径不置，不受影响）。
                if let Some(c) = g.cand2.as_mut() {
                    c.forward_hold = true;
                }
                // 【增量估算】上屏宽度直接加进步进位置；新段编码从 0 数。
                if g.caret_est_line_h > 0 && !commit_text.is_empty() {
                    let mut w = 0.0f32;
                    for c in commit_text.chars() {
                        w += if c.is_ascii() {
                            g.caret_est_line_h as f32 * 0.41
                        } else {
                            g.caret_est_line_h as f32 * 0.6
                        };
                    }
                    g.caret_est_x += w as i32;
                    g.caret_est_wrap += w as i32;
                    g.caret_est_last_raw = 0;
                    // 【三十八修补】C&R 上屏同样重置为哨兵（估算值不作
                    // 采样基准）。
                    g.caret_est_cal_raw = -1;
                    g.caret_est_cal_x = 0;
                }
                let cc: ITfContextComposition = ctx.cast()?;
                let range: ITfRange = selection_range(&ctx, ec)?;
                let sink: ITfCompositionSink = CompSinkObj {
                    shared: self.shared.clone(),
                }
                .into();
                let comp: ITfComposition = unsafe { cc.StartComposition(ec, &range, &sink)? };
                let crange: ITfRange = unsafe { comp.GetRange()? };
                let wstr2: Vec<u16> = preedit.encode_utf16().collect();
                unsafe { crange.SetText(ec, 0, &wstr2)? };
                let _ = set_selection_at_end(&ctx, ec, &crange);
                g.composition = Some(comp);
                // 【十四次修正】C&R 顶屏重开段=同位置续打，不重置段内
                // 键计数——重开后的首查也过连续性过滤（est 已含 commit
                // 宽，位置连续；烂锚走 est）。重置会让顶屏那键成为漏
                // 网之鱼（用户实锤 f 键跳）。
                // 【十七次修正】raw 同步（防重校吸入旧段 last_raw）。
                g.cur_raw_len = preedit.chars().filter(|c| c.is_ascii()).count();
                query_caret(&mut g, &ctx, ec);
                Ok(())
            }
            Op::Insert(text) => {
                // 无组段：光标处直接插入（剪贴板上屏）
                if g.composition.is_some() {
                    // 有活动组段先结束（清空段内文本——裸 EndComposition
                    // 会把旧 preedit 留在文档，Ctrl+Shift+V 粘贴时编码
                    // 字母落地文档旧位置）
                    if let Some(comp) = g.composition.clone() {
                        end_comp_clear(ec, &comp);
                    }
                    g.composition = None;
                }
                let ins: ITfInsertAtSelection = ctx.cast()?;
                let wstr: Vec<u16> = text.encode_utf16().collect();
                unsafe {
                    ins.InsertTextAtSelection(ec, INSERT_TEXT_AT_SELECTION_FLAGS(0), &wstr)?;
                }
                Ok(())
            }
            Op::DeleteBack(n) => {
                // 回删已上屏字符（composition 之外）：选区起点向前扩 n
                // 字符后清空该范围。「1.」再按 . → 删半角点 → 提交「。」
                if g.composition.is_some() {
                    // 有活动组段先结束（正常不该发生，防御；清空段内
                    // 文本——同 Op::Insert 注记）
                    if let Some(comp) = g.composition.clone() {
                        end_comp_clear(ec, &comp);
                    }
                    g.composition = None;
                }
                let range: ITfRange = selection_range(&ctx, ec)?;
                let mut total_moved: i32 = 0;
                for _ in 0..*n {
                    let mut moved: i32 = 0;
                    let hr = unsafe { range.ShiftStart(ec, -1, &mut moved, std::ptr::null_mut()) };
                    if hr.is_err() || moved == 0 {
                        trace(&format!(
                            "77dbg: ShiftStart 停 err={} moved={} total={}",
                            hr.is_err(),
                            moved,
                            total_moved
                        ));
                        break;
                    }
                    total_moved += moved;
                }
                // 【七十七修】扩选没动=宿主 TSF 哑（WinForms/WPS/VSCode）
                // ——先试 ACP 通道（ITfContextACP::CreateRange 直接按文档
                // 位置建删除范围——VSCode/Chromium 是 ACP 文档模型，比
                // ShiftStart 可靠），再不行才回键盘注入。
                // 【七十七修】扩选没动=宿主 TSF 哑（WinForms/WPS/VSCode）
                // ——回报 false 走键盘注入。（ACP SetExtent 借用宿主选区
                // range 改范围再删——WinForms 64 实测键流乱（轮次数据
                // 错乱），弃用；注入退格在 VSCode 被忽略的问题由注入拆
                // 段时序解决。）
                if total_moved == 0 {
                    g.delete_back_ok = false;
                    return Ok(());
                }
                let empty: Vec<u16> = Vec::new();
                let hr2 = unsafe { range.SetText(ec, 0, &empty) };
                let ok = hr2.is_ok();
                trace(&format!(
                    "77dbg: DeleteBack n={} moved={} SetText ok={}",
                    n, total_moved, ok
                ));
                g.delete_back_ok = ok;
                Ok(())
            }
        }
    }
}

/// 【交互孤儿字母回收 2026-10-12】组段被宿主单方面终止（候选窗点击/右
/// 键菜单抢焦点——CUAS 随焦点抖动终止组段）时，内联预编辑字母已成孤
/// 儿文本留在插入点左侧；死组段自愈（Commit 直插/SetPreedit 重开）在其
/// 上再落新文本=「字母+词一起上屏」（BUG① 右键路径用户实锤：能上屏但
/// 编码字母跟着上）。回收：ShiftStart 扩选 n 个字符、GetText 校验与旧
/// 预编辑一致才清空（宿主已自清/用户已改动时放弃——绝不误删用户文
/// 本）；哑宿主（扩选 0 动）保持旧行为不回归。
/// 孤儿回收结果。【Ghost=裂脑档 2026-10-12 八次】菜单模态/收场风暴期
/// Notepad3 实测「读全空、写落真文档」——此刻绝不能盲写组段（复制
/// 字母的根因）；上层收到 Ghost 必须放弃写入并重试到安定。
enum OrphanResult {
    /// 孤儿已删（左或右侧命中并清除）
    Cleared,
    /// 文档可读但没有匹配孤儿（宿主自清/用户改过——正常态）
    NotFound,
    /// 文档不可读（左右扩选全 0=裂脑档）——禁止盲写
    Ghost,
}

/// 【ACP 路 2026-10-12 九次】校验 range 当前范围的文本与期望一致
///（fetched 钳制到缓冲长——拆家态宿主乱填不越界切片）。
fn orphan_text_matches(range: &ITfRange, ec: u32, want: &[u16]) -> bool {
    let mut buf = vec![0u16; want.len() + 1];
    let mut fetched = 0u32;
    if unsafe { range.GetText(ec, 0, &mut buf, &mut fetched) }.is_err() {
        return false;
    }
    let fetched = (fetched as usize).min(buf.len());
    let ok = &buf[..fetched] == want;
    trace(&format!(
        "orphan: 校验实际={:?} 期望={:?} 匹配={ok}",
        String::from_utf16_lossy(&buf[..fetched]),
        String::from_utf16_lossy(want)
    ));
    ok
}

/// 校验通过后的删除（SetText 空串）。
fn orphan_delete(range: &ITfRange, ec: u32, side: &str) -> OrphanResult {
    let empty: Vec<u16> = Vec::new();
    let ok = unsafe { range.SetText(ec, 0, &empty) }.is_ok();
    trace(&format!("orphan: {side}侧 ACP 回收 ok={ok}"));
    if ok {
        OrphanResult::Cleared
    } else {
        OrphanResult::NotFound
    }
}

fn clear_orphan_preedit(ctx: &ITfContext, ec: u32, old_preedit: &str) -> OrphanResult {
    let want: Vec<u16> = old_preedit.encode_utf16().collect();
    if want.is_empty() {
        return OrphanResult::NotFound;
    }
    let Ok(range) = selection_range(ctx, ec) else {
        trace("orphan: selection_range 失败——放弃回收");
        return OrphanResult::NotFound;
    };
    // 【ACP 面 2026-10-12 九次】Scintilla 系（Notepad3）的 range.Shift
    // 常态失效（自动测试实锤「左移0 右移0」，与菜单无关）——ITfRangeACP
    // 的 GetExtent/SetExtent 是唯一可扩展面；ACP 失败再回落 Shift
    //（Chromium 系 Shift 可用）。
    if let Ok(acp) = range.cast::<ITfRangeACP>() {
        let (mut anchor, mut cch) = (0i32, 0i32);
        if unsafe { acp.GetExtent(&mut anchor, &mut cch) }.is_ok() {
            let n = want.len() as i32;
            // 左侧 [anchor-n, n)：光标在段尾的常规孤儿位。
            if anchor >= n
                && unsafe { acp.SetExtent(anchor - n, n) }.is_ok()
                && orphan_text_matches(&range, ec, &want)
            {
                return orphan_delete(&range, ec, "左");
            }
            // 右侧 [anchor, n)：杀段后光标落在段首（Notepad3/Chromium
            // 实锤「左侧扩选 0 字」）——孤儿在插入点右侧。
            if unsafe { acp.SetExtent(anchor, n) }.is_ok()
                && orphan_text_matches(&range, ec, &want)
            {
                return orphan_delete(&range, ec, "右");
            }
            trace("orphan: ACP 双侧无匹配孤儿（自清或已改动）");
            return OrphanResult::NotFound;
        }
        trace("orphan: ACP GetExtent 失败——回落 Shift 路");
    }
    // —— Shift 回落路（原实现）——
    let Ok(range) = selection_range(ctx, ec) else {
        trace("orphan: 右侧检查无法重建选区——放弃回收");
        return OrphanResult::NotFound;
    };
    let mut total = 0i32;
    for _ in 0..want.len() {
        let mut moved = 0i32;
        if unsafe { range.ShiftStart(ec, -1, &mut moved, std::ptr::null_mut()) }.is_err()
            || moved == 0
        {
            break;
        }
        total += moved;
    }
    if total == 0 {
        // 【左侧 0 字→转右侧 2026-10-12 四次】Notepad3/Chromium 杀段后
        // 光标落在段首（自动测试实锤「左侧扩选 0 字」连环 4 次=孤儿全
        // 在右侧）——左侧 0 字不再短路，无条件试右侧收编。
        trace("orphan: 左侧扩选 0 字（光标在段首？）→ 转查右侧");
    } else {
        // 校验：扩出来的文本与旧预编辑一致才删（宿主已自清/字母被用户改
        // 过——宁残留不错删）。fetched 钳制到缓冲长（拆家态宿主可能乱填
        // ——越界切片 panic 跨 COM=abort=闪退 0xC0000409 实锤防线）。
        let mut buf = vec![0u16; total as usize + 1];
        let mut fetched = 0u32;
        let hr = unsafe { range.GetText(ec, 0, &mut buf, &mut fetched) };
        let fetched = (fetched as usize).min(buf.len()) as u32;
        if hr.is_err() {
            return OrphanResult::NotFound;
        }
        let got = &buf[..fetched as usize];
        trace(&format!(
            "orphan: 左侧实际={:?} 期望={:?}",
            String::from_utf16_lossy(got),
            old_preedit
        ));
        if got == want.as_slice() {
            let empty: Vec<u16> = Vec::new();
            let ok = unsafe { range.SetText(ec, 0, &empty) }.is_ok();
            trace(&format!("orphan: 回收 {} 个字母 ok={}", total, ok));
            return OrphanResult::Cleared;
        }
    }
    // 【右侧收编 2026-10-12 二次】杀段后光标在段首——孤儿字母在插入点
    // 【右侧】。同款校验式回收：ShiftEnd 扩选 n 字、GetText 一致才清，
    // 绝不误删。
    let Ok(range2) = selection_range(ctx, ec) else {
        trace("orphan: 右侧检查无法重建选区——放弃回收");
        return OrphanResult::NotFound;
    };
    let mut total2 = 0i32;
    for _ in 0..want.len() {
        let mut moved = 0i32;
        if unsafe { range2.ShiftEnd(ec, 1, &mut moved, std::ptr::null_mut()) }.is_err()
            || moved == 0
        {
            break;
        }
        total2 += moved;
    }
    if total2 == 0 {
        // 【裂脑档检测 2026-10-12 八次】左右双向都扩不动一个字=文档
        // 不可读（非空文档的正常选区至少单向能扩）。此刻写会落进真
        // 文档而读不到旧孤儿——复制字母实锤路径。上报 Ghost：上层
        // 拒绝盲写、重试到安定。
        trace("orphan: 裂脑档（左右双向扩 0 字）——禁止盲写，待安定重试");
        return OrphanResult::Ghost;
    }
    let mut buf2 = vec![0u16; total2 as usize + 1];
    let mut fetched2 = 0u32;
    if unsafe { range2.GetText(ec, 0, &mut buf2, &mut fetched2) }.is_err() {
        return OrphanResult::NotFound;
    }
    let fetched2 = (fetched2 as usize).min(buf2.len()) as u32;
    trace(&format!(
        "orphan: 右侧实际={:?} 期望={:?}",
        String::from_utf16_lossy(&buf2[..fetched2 as usize]),
        old_preedit
    ));
    if &buf2[..fetched2 as usize] != want.as_slice() {
        trace("orphan: 右侧也与旧预编辑不符——放弃回收（防误删）");
        return OrphanResult::NotFound;
    }
    let empty: Vec<u16> = Vec::new();
    let ok = unsafe { range2.SetText(ec, 0, &empty) }.is_ok();
    trace(&format!("orphan: 右侧回收 {} 个字母 ok={}", total2, ok));
    OrphanResult::Cleared
}

/// 【弃段清文本 2026-09-11】结束组段前先清空段内文本，再
/// EndComposition。裸 EndComposition 会把组段里的旧预编辑（编码
/// 字母）残留在文档旧位置——跨进程焦点竞态实测 A 侧 'uj' 残留的
/// 机制根因；Op::End 此前就是「清空再结束」（正确样板），全部弃段
/// 路径（漂移自愈 ×3、Insert/DeleteBack 防御 ×2）统一收敛到这。
/// 清空失败（宿主只读等）也无害：EndComposition 照发，残留风险
/// 至少不高于旧实现。
fn end_comp_clear(ec: u32, comp: &ITfComposition) {
    unsafe {
        if let Ok(range) = comp.GetRange() {
            let empty: Vec<u16> = Vec::new();
            let _ = range.SetText(ec, 0, &empty);
        }
        let _ = comp.EndComposition(ec);
    }
}

/// 在指定上下文当前选区新开组段并写入预编辑（StartPreedit 主体 + 死组段自愈复用）。
fn start_preedit_on(ctx: &ITfContext, shared: &SharedRef, ec: u32, text: &str) -> Result<()> {
    let cc: ITfContextComposition = ctx.cast()?;
    let range: ITfRange = selection_range(ctx, ec)?;
    // 【幻影选区塌缩 2026-10-12】同 SP 主路径（自愈/重开/复活路一样
    // 会吞掉 Chromium 残留的上屏末字）。此刻未持 g——短暂拿锁读末字。
    let phantom_tail = {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.last_commit_text.chars().last().map(|c| c.to_string())
    };
    if phantom_tail.is_some() && collapse_phantom_selection(phantom_tail, ctx, ec, &range) {
        trace("SP自愈: 幻影选区——塌缩到光标");
    }
    let sink: ITfCompositionSink = CompSinkObj {
        shared: shared.clone(),
    }
    .into();
    let comp: ITfComposition = unsafe { cc.StartComposition(ec, &range, &sink)? };
    let crange: ITfRange = unsafe { comp.GetRange()? };
    let wstr: Vec<u16> = text.encode_utf16().collect();
    unsafe { crange.SetText(ec, 0, &wstr)? };
    // 【组段下划线·CUAS】自愈/重开路径同样打属性（无标记则 CUAS
    // 宿主线缺——与 SP 主路径同款）。
    unsafe { crate::displayattr::mark_range_input(ec, ctx, &crange) };
    let _ = set_selection_at_end(ctx, ec, &crange);
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    g.composition = Some(comp);
    // 新段：首键重新真实锚定（raw 同步，防旧段 last_raw 污染 est）
    // 【特化删除 2026-11】hupo_had_commit/adopt_key 平移连续链（虎魄
    // qie 段模型专用）已删——统一 seg_key_index 归 1（标准链段首
    // selection 优先自会真实锚定）。
    g.seg_key_index = 1;
    // 【QQ 首键滞后·新段 est 基数重置 2026-10-08】同 SP 主路径：段首
    // est_last_raw 归零，否则旧段遗留值使 d_est=0、滞后签名失效。
    g.caret_est_last_raw = 0;
    g.cur_raw_len = text.chars().filter(|c| c.is_ascii()).count();
    query_caret(&mut g, ctx, ec);
    Ok(())
}

/// 【幻影选区塌缩 2026-10-12】Chromium 系宿主（QQ/VSCode——凡文档可
/// 读者皆中招；Notepad3 只写不读、读必空=天然免疫）在本 IME 上屏后把
/// TSF 选区留在「已上屏词的最后一个字」上（恰 1 字宽）——下一键开组
/// 段 StartComposition+SetText 会把该字替换掉=吞字（用户实锤 d;d; 连打
/// 「哪个哪个」变「哪哪个」，SP探针 读="个个"=选区盖着「个」实锤）。
/// 判定签名：选区非折叠 + 恰 1 字 + 等于刚上屏文本的末字 → 原地塌缩
/// 到末尾并把塌缩选区推回宿主（光标回上屏后的正确位置）。真实用户
/// 选中等长同字的塌缩是非破坏性的（不删字，只是改插入点）。
/// 【死锁修 2026-10-12】不在此拿锁——SP 主路径调用点已持 g，二次
/// lock 同一线程=互斥锁死（任何程序打字未响应的根因）。末字由调用
/// 方读出传入。
fn collapse_phantom_selection(
    tail: Option<String>,
    ctx: &ITfContext,
    ec: u32,
    range: &ITfRange,
) -> bool {
    let Some(tail) = tail else { return false };
    // 读选区内容（上限 4 单元——幻影恒 1 字；读到更长=真选区不动）
    let mut buf = [0u16; 4];
    let mut fetched = 0u32;
    if unsafe { range.GetText(ec, 0, &mut buf, &mut fetched) }.is_err() || fetched == 0 {
        return false; // 折叠选区（正常态）或读失败（Notepad3）——不动
    }
    let got = String::from_utf16_lossy(&buf[..(fetched as usize).min(buf.len())]);
    if got.chars().count() != 1 || got != tail {
        return false; // 非幻影签名（真选区/别的残留）——按原样走（标准替换行为）
    }
    // 原地塌缩 + 推回宿主
    if unsafe { range.Collapse(ec, TF_ANCHOR_END) }.is_err() {
        return false;
    }
    let r: ITfRange = match unsafe { range.Clone() } {
        Ok(r) => r,
        Err(_) => return false,
    };
    let mut sel = [TF_SELECTION {
        range: core::mem::ManuallyDrop::new(Some(r)),
        style: TF_SELECTIONSTYLE {
            ase: TF_AE_NONE,
            fInterimChar: BOOL(0),
        },
    }];
    let hr = unsafe { ctx.SetSelection(ec, &sel) };
    unsafe { core::mem::ManuallyDrop::drop(&mut sel[0].range) };
    hr.is_ok()
}

/// 把选区放到指定范围末尾（折叠），保证后续插入点跟随。
fn set_selection_at_end(ctx: &ITfContext, ec: u32, range: &ITfRange) -> Result<()> {
    let r: ITfRange = unsafe { range.Clone()? };
    unsafe { r.Collapse(ec, TF_ANCHOR_END)? };
    let mut sel = [TF_SELECTION {
        range: core::mem::ManuallyDrop::new(Some(r)),
        style: TF_SELECTIONSTYLE {
            ase: TF_AE_NONE,
            fInterimChar: BOOL(0),
        },
    }];
    let hr = unsafe { ctx.SetSelection(ec, &sel) };
    // 【COM 泄漏修复 2026-09-09】ManuallyDrop 包裹的克隆 ITfRange 引用
    // 计数永不释放——每建段/上屏泄漏一个 COM 对象（全天打字数千次）。
    // SetSelection 无论成败都接管不了所有权（COM 数组约定：调用方
    // 保留所有权），必须手动 drop。
    unsafe { core::mem::ManuallyDrop::drop(&mut sel[0].range) };
    hr?;
    Ok(())
}

/// 【组段漂移检测 2026-09-09】当前选区是否已离开组段范围——用户点击
/// 别处而宿主未按 TSF 契约终止组段（OnCompositionTerminated 空实现收
/// 不到/收了也不清句柄）时，组段仍活且锚在旧位：继续 SetText/上屏全
/// 部落在旧位置而非光标处（实测「选候选后首键不在光标处」）。
/// 判定=选区起点在段 [start,end] 之外（两端含）；正常打字选区恒在
/// 段内（建段时设过一次选区、跟随宿主自行走到段尾，皆在界内）。
/// GetSelection/CompareStart 是纯文档锚点查询（无布局无通知链），
/// 逐键一次的代价远低于已剔除的 GetTextExt/SetSelection。
fn composition_drifted(g: &Shared, ctx: &ITfContext, ec: u32) -> bool {
    let Some(comp) = g.composition.as_ref() else {
        return false;
    };
    let Ok(range) = (unsafe { comp.GetRange() }) else {
        return true; // 句柄已死，交上层重开/直插
    };
    let Ok(sel) = selection_range(ctx, ec) else {
        return false; // 查不到选区：保守不动
    };
    let (before, after) = unsafe {
        (
            sel.CompareStart(ec, &range, TF_ANCHOR_START),
            sel.CompareStart(ec, &range, TF_ANCHOR_END),
        )
    };
    let (Ok(before), Ok(after)) = (before, after) else {
        return false; // 比较失败：保守不动
    };
    before < 0 || after > 0
}

/// 当前选区（= 光标插入点）克隆出的范围，作为组段起点。
fn selection_range(ctx: &ITfContext, ec: u32) -> Result<ITfRange> {
    let mut sel = [TF_SELECTION::default()];
    let mut fetched: u32 = 0;
    unsafe {
        // 【ulCount=TF_DEFAULT_SELECTION 2026-09-11 回滚】审计建议改
        // 实数 1（担心 WPS 对 -1 校验失败）——实测 WinForms/EDIT 宿主
        // 传 1 反而 GetSelection 失败（TF_E_NOSELECTION 类），组段
        // 建不起来=打字全不上屏（真机 jav+空格 edit 零字实录）。
        // u32::MAX 是 v1.5.1 全量装机验证过的写法，以实测为准回滚；
        // WPS 兼容顾虑无实锤，若将来 WPS 出问题再按宿主名单分派。
        ctx.GetSelection(ec, u32::MAX, &mut sel, &mut fetched)?;
    }
    if fetched == 0 {
        return Err(Error::from(HRESULT(-2147467259)));
    }
    let r = unsafe { core::mem::ManuallyDrop::take(&mut sel[0].range) };
    // 【panic 修复 2026-09-09】宿主返回 fetched>0 但 range=NULL（病态
    // 宿主/竞态）时原 expect 在 DoEditSession（COM 回调）内 panic
    // =宿主进程崩溃。改为 Err 走上层重试/降级。
    r.ok_or_else(|| Error::from(HRESULT(-2147467259)))
}

/// 【增量估算步进 2026-09-12 十二次修正】单源锚：每键 x += (raw 增量)
/// ×0.41×行高；行内累计超行宽（前台窗宽-160）折行：y+=行高、x 回行
/// 首。上屏宽度由 Commit/C&R 直接累加（0.6 全角/0.41 半角）。成功查询
/// （段首键）对齐真实矩形。candwin 收到=每键 +N 矩形，与记事本同形。
fn est_step(g: &mut Shared) {
    if g.caret_est_line_h <= 0 {
        return;
    }
    // 【est 未初始化跳过 2026-09-12 七修】切格后 est 归零无基线——
    // 无基线步进只会从 (0,0) 累积出屏外垃圾坐标，等真实帧建基线。
    // 【三十四修·半基线】焦点清理归零后折行分支可能只重建 x（y 仍
    // 0，trace 实锤 est=(1289,0) 从屏顶步进）——y 无基线同样不步进。
    if g.caret_est_x == 0 && g.caret_est_y == 0 {
        return;
    }
    if g.caret_est_y == 0 {
        return;
    }
    let lh = g.caret_est_line_h;
    let d = g.cur_raw_len as i32 - g.caret_est_last_raw;
    // 【三十八修·步宽自适应】优先用实测校准的每键宽（虎魄 caret 高
    // 140px 的宿主上 0.41×行高=57px/键 vs 真实 ~7px，est 疯狂超前=
    // 乱飞主源）；未校准（unit_w<=0）退旧行高系数。
    let unit = if g.caret_est_unit_w > 0.5 {
        g.caret_est_unit_w
    } else {
        lh as f32 * 0.41
    };
    let step = (d as f32 * unit) as i32;
    g.caret_est_x += step;
    g.caret_est_wrap += step;
    g.caret_est_last_raw = g.cur_raw_len as i32;
    let mut est = RECT {
        left: g.caret_est_x,
        top: g.caret_est_y,
        right: g.caret_est_x + 2,
        bottom: g.caret_est_y + lh,
    };
    let fg = unsafe { GetForegroundWindow() };
    if !fg.0.is_null() {
        let mut wr = RECT::default();
        if unsafe { GetWindowRect(fg, &mut wr) }.is_ok() && wr.right > wr.left {
            // 【特化删除 2026-11】虎魄专属折行校准（ind=24/1.42×lh/
            // Y 轴钉底）已删——全宿主统一通用折行参数。
            let line_w = (wr.right - wr.left - 160).max(240);
            let ind = 90;
            let lh_w = lh;
            let mut wrapped = false;
            while g.caret_est_wrap > line_w {
                g.caret_est_wrap -= line_w;
                g.caret_est_y += lh_w;
                wrapped = true;
            }
            if wrapped {
                g.caret_est_x = wr.left + ind + g.caret_est_wrap;
                est = RECT {
                    left: g.caret_est_x,
                    top: g.caret_est_y,
                    right: g.caret_est_x + 2,
                    bottom: g.caret_est_y + lh,
                };
            }
        }
    }
    g.caret = Some(est);
    trace(&format!(
        "qc: est=({},{}) step={} raw={}",
        est.left, est.top, step, g.cur_raw_len
    ));
}

/// 组段内文本的屏幕矩形（插入点跟随）。
/// 量的是**组段末尾折叠后的零宽范围**=光标点本身，不是整段矩形——
/// 整段矩形的左缘是组段起点、宽度随打字膨胀、换行时上下跳行，
/// 拿它当锚点正是候选框水平/垂直抖动的病根。
/// 【三十一修·反查提示窗锚】selection 插入点的屏幕矩形（GetTextExt）。
/// 无组段帧（反查/命令刚进入：仅 aux 提示、raw 空）的实时锚——旧实现
/// 只能退旧值/系统插入符，Store 记事本等 XAML 宿主两者皆无 → 提示窗
/// 钉在 sticky 旧位（用户实锤「首键反查候选位置不准」，Δy=90px）。
/// selection 不依赖组段（GetSelection 任何时候可查），插入点矩形由
/// 宿主文本引擎即时给出——即真实光标。
fn selection_caret_rect(ctx: &ITfContext, ec: u32) -> Option<RECT> {
    let range = selection_range(ctx, ec).ok()?;
    let view = (unsafe { ctx.GetActiveView() }).ok()?;
    let mut clipped = BOOL(0);
    for _ in 0..2 {
        let mut rect = RECT::default();
        if unsafe { view.GetTextExt(ec, &range, &mut rect, &mut clipped) }.is_ok() {
            let degenerate = rect.bottom <= rect.top
                || rect.right < rect.left
                || (rect.left == 0 && rect.top == 0 && rect.right == 0 && rect.bottom == 0);
            if !degenerate {
                return Some(rect);
            }
        }
    }
    None
}

/// 【三十四修·chase 实验通道】追赶式跟随开关：C:\ProgramData\HuFu\diag\chase
/// 旗标文件存在=启用（指数逼近+限速，替代 pos_anim 逐段插值）。即开即
/// 关：每次 show 现查文件，下一次首显生效，无需重启宿主。生产默认关。
/// 【三十六修】show() 每帧调用 → 500ms 时间戳节流（同 trace_on 口径，
/// 旗标仍秒级热生效，热路径零 stat）。
pub fn chase_on() -> bool {
    use std::sync::atomic::{AtomicI8, AtomicU64, Ordering};
    static STATE: AtomicI8 = AtomicI8::new(-1);
    static LAST_CHECK_MS: AtomicU64 = AtomicU64::new(0);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_CHECK_MS.load(Ordering::Relaxed);
    if STATE.load(Ordering::Relaxed) < 0 || now_ms < last || now_ms - last > 500 {
        let on = std::path::Path::new(r"C:\ProgramData\HuFu\diag\chase").exists();
        STATE.store(if on { 1 } else { 0 }, Ordering::Relaxed);
        LAST_CHECK_MS.store(now_ms, Ordering::Relaxed);
    }
    STATE.load(Ordering::Relaxed) == 1
}

/// 【三十四修·段间键宽自校准】CJK 全角字判定（上屏宽度采样配对用）。
pub(crate) fn is_cjk_fullwidth(c: char) -> bool {
    matches!(c as u32,
        0x3000..=0x303F   // CJK 标点
        | 0x3400..=0x4DBF // 扩展 A
        | 0x4E00..=0x9FFF // 基本区
        | 0xF900..=0xFAFF // 兼容
        | 0xFF00..=0xFF60 // 全角形式
    )
}

/// 【三十四修·selection 播种 est】组段首键 selection 锚被采纳时，把 est
/// 基线一并播种到该真值（x/y/行高/校准采样点）——否则 est 停在上屏估宽
/// 推进的位置（0.6×行高/字，系统性小于真实字宽），下一键 WPS 惰性
/// GetTextExt 返回的过期位置相对落后 est 仅几 px 被连续性过滤器放行，
/// 锚点序列倒退（trace 实锤 963→937=chase 回弹）。播种后：过期值相对真
/// 值倒退超阈被拒，est 步进从真值出发前推；下一键标准链重校自然接管。
/// 【QQ 段首滞后·指纹前移 2026-10-08】指纹宿主（本进程 fire 过一次=
/// 已证实「段首 selection=pre-insertion 滞后一键」）的段首锚统一前移
/// cur_raw_len 键宽并挂 +60ms 重查——覆盖 est 失参照的全部路径（旧布
/// 局拦截/est_ok 出带/无基线 near/无基线 far）。同步宿主（记事本/
/// WPS）指纹恒 false，恒返回 false 行为不变。返回 true=已采纳猜测锚。
/// 【虎魄矮锚高度修 2026-10-08】guess_rect 几何必须取**归一后**矩形
/// （r_norm）：矮锚宿主（虎魄 14×16 默认度量锚）的 r_raw 高度=16px，
/// 按它落位候选窗首键抬高约一整行（trace 实锤 seed rect bottom=1118
/// vs 行高 124 应为 1226）——x 仍按 r_raw.left+raw×unit（与矮锚归一
/// 同式），top/bottom 用 r_norm（矮锚归一已补整行高）。
fn seg1_jump_guess(g: &mut Shared, r_raw: &RECT, r_norm: &RECT, via: &str) -> bool {
    if !g.composition.is_some() || !g.seg1_lag_host || g.cur_raw_len < 1 {
        return false;
    }
    let unit = if g.caret_est_unit_w > 4.0 {
        g.caret_est_unit_w
    } else {
        est_unit_mem()
    };
    if unit <= 4.0 {
        return false;
    }
    let adv = (g.cur_raw_len as f32 * unit).round() as i32;
    let gx = r_raw.left + adv;
    let gh = (r_norm.bottom - r_norm.top).max(r_raw.bottom - r_raw.top).max(8);
    let guess_rect = RECT {
        left: gx,
        top: r_norm.top,
        right: gx + 2,
        bottom: r_norm.top + gh,
    };
    seed_est_from_anchor(g, &guess_rect, via);
    // 猜测锚含 cur_raw_len 键、段起点=0 键：校准对归 (0, 段起点) 防
    // 键宽样本翻倍（同 seg1 selection 播种校准对修正）。
    g.caret_est_cal_raw = 0;
    g.caret_est_cal_x = r_raw.left;
    arm_caret_recheck_timer();
    if crate::tsf::trace_on() {
        trace(&format!(
            "qc: 段首指纹前移({via}) → 锚=段起点+{}键宽 ({},{}) +60ms 重查",
            g.cur_raw_len, gx, r_raw.top
        ));
    }
    g.caret = Some(guess_rect);
    true
}

fn seed_est_from_anchor(g: &mut Shared, r: &RECT, via: &str) {
    g.caret_est_x = r.left;
    g.caret_est_y = r.top;
    // 【行高防毒化·虎魄二修】矮锚（16px）不得把已学真行高降级覆盖。
    update_est_line_h(g, r);
    g.caret_est_wrap = 0;
    g.caret_est_last_raw = g.cur_raw_len as i32;
    // 校准采样点=本锚：下一键标准链成功查询时 Δraw=1 出干净键宽样本。
    g.caret_est_cal_raw = g.cur_raw_len as i32;
    g.caret_est_cal_x = r.left;
    // 【九十修·写入全观测 2026-09-25】est 基线此前有两条零日志写入路
    //（seg1 selection 两分支）——垃圾基线无法归因，三轮盲修门都装不
    // 中。此后每次播种都打一行：via=来源分支、rect=播种值。
    // 【发布收口】trace_on() 前置——format! 求值不进生产热路径。
    if crate::tsf::trace_on() {
        trace(&format!(
            "qc: seed est via={} rect=({},{},{},{}) → base=({},{})",
            via, r.left, r.top, r.right, r.bottom, g.caret_est_x, g.caret_est_y
        ));
    }
}

/// 【虎魄首键矮锚归一 2026-11·BUG8 特化删除后首修】trace 实锤（虎魄
/// PyQt5 ACP）：组段首键瞬间 selection 与组段 END 两条 GetTextExt 都
/// 返回「默认字体度量」矮锚（实测 14×16，top 正确、bottom=787）；第
/// 二键起宿主布局追平，返回整行高盒（123px，bottom=894）。候选窗按
/// 锚.bottom+4 落位 → 首键窗比第二键高约一整行（用户实锤「首键 y 高
/// 一点、第二键正常；上屏后新编码首键同样偏高」）。修（通用，非特
/// 化）：采纳前若 est 已知本宿主行高（lh≥8）、矮锚高度 < 50% 行高、
/// 且 top 与 est 基线同带（|Δtop|<lh，防换行/换控件误拉伸），把
/// bottom 拉到 top+lh——x/top 本就正确，只补全行高几何，est 播种行
/// 高/候选窗落位全链吃到真值。正常宿主 caret 高≈行高（≥50%）不触发。
// （一修版本已由下方二修版本取代——见 normalize_short_anchor 二修。）

/// 【矮锚归一·进程级行高记忆】est_line_h 会被矮锚毒化（seed/采纳把
/// 16px 写进行高）或冷启动为 0——记忆一份本进程学到的「真行高」作
/// 兜底。只在确认 ≥18（真实行高量级，矮锚 16 不写入）时更新。
static SHORT_ANCHOR_MEM_LH: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// 【QQ 首键滞后·进程级键宽记忆 2026-10-08】est 基线是线程级（焦点
/// 清理/新聊天线程会归零），但同进程的键宽（字体度量）稳定——每次
/// 校准采样后记忆 unit（×16 定点），供无基线冷启动的滞后检测用
///（仿 SHORT_ANCHOR_MEM_LH 先例）。跨宿主进程各自独立，无串扰。
static EST_UNIT_MEM: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
fn est_unit_mem_update(u: f32) {
    if u >= 5.0 && u <= 80.0 {
        EST_UNIT_MEM.store((u * 16.0) as u32, std::sync::atomic::Ordering::Relaxed);
    }
}
fn est_unit_mem() -> f32 {
    EST_UNIT_MEM.load(std::sync::atomic::Ordering::Relaxed) as f32 / 16.0
}

/// 【虎魄首键矮锚归一·二修 2026-11·BUG8】trace 实锤（虎魄 PyQt5 ACP）：
/// 组段首键瞬间 selection 与组段 END 两条 GetTextExt 都返回「默认字
/// 体度量」矮锚（实测 14×16：高度 16、宽度 14/字符），top/left 正确；
/// 第二键起宿主布局追平，返回整行高窄锚（2×123）。两个症状：
/// ①候选按锚.bottom+4 落位 → 首键窗比第二键高约一行（「y 高一点」）；
/// ②锚右缘=left+14，真实插入点=left+0.41×行高（ASCII 半宽）→ 首键
/// 候选偏左约 1/3 字宽（「第一键偏左，第二键正常」——一修只补了高
/// 度，x 没补，用户实测复现）。
/// 一修的三处漏网（本修）：a) est=(x,0) 半哨兵（垃圾 seed 只清 y 不清
/// x）绕过 (0,0) 判定 → 带宽校验拦死归一；b) 冷启动/重启后 est_line_h
/// 还没学到（=0），矮锚直进 seed → 行高被毒化成 16，后续 h<lh/2 恒
/// 假 → 永不归一（用户「高度问题出现得比刚刚少了但还有」）；c) x 从
/// 未归一。
/// 修（通用，非特化·三修 2026-11）：h<lh/2（纯比例判定，随显示器
/// DPI 缩放自适配——正常宿主插入符高占行高相当比例，比例与缩放无
/// 关；默认字体度量矮锚 16/123≈13% 远低于任何正常比例）→
/// ①bottom=top+lh；②锚平移到真实插入点并整形零宽竖线。二修的教训
/// （用户实测「还是偏左」）：六处候选定位调用点全部读 r.left（见
/// `(r.left, r.bottom + 4)` 搜索）——二修只拉 r.right，left 仍是组
/// 段起点，x 根本没修掉。矮锚几何实锤（trace 三例）：left=组段起点
/// 真值，宽=过期默认字体度量（14/16px），真实插入点=left+步长×n
///（第二键折叠锚 left=首键 left+2×48）。平移：left+=步长×n，
/// right=left+2（与第二键锚同形）。步长优先用同宿主实测校准
/// unit_w（物理 px 随缩放等比=不同缩放同效果），未校准退 0.41×行高
/// 启发式（行高亦随缩放）。仅对文本度量盒形锚（宽≥8）平移：零宽
/// 竖线锚的 left 本就是插入点，只补高度不动 x。行高 lh=max
/// (est_line_h, 进程记忆) 取≥8；带宽校验仅 est_y≠0 时生效（y=0=无
/// 基线/半哨兵，放行）。归一成功同步更新记忆。正常宿主零影响。
fn normalize_short_anchor(g: &Shared, r: &mut RECT) {
    use std::sync::atomic::Ordering;
    let h = r.bottom - r.top;
    if h <= 0 {
        return;
    }
    let lh_est = g.caret_est_line_h;
    let lh_mem = SHORT_ANCHOR_MEM_LH.load(Ordering::Relaxed);
    let lh = if lh_est >= lh_mem { lh_est } else { lh_mem };
    if lh < 8 {
        return; // 无行高知识（冷启动首段）：不敢拉，等全高锚建行高
    }
    if h >= lh / 2 {
        return; // 非矮锚（插入符高占行高相当比例——比例随缩放恒定）
    }
    // 带宽校验：est_y 有效（≠0）时要求同带，防换行/换控件帧误拉伸；
    // est_y==0（无基线/半哨兵）放行——首段帧本无参照。
    if g.caret_est_y != 0 && (r.top - g.caret_est_y).abs() >= lh {
        return;
    }
    let w = r.right - r.left;
    r.bottom = r.top + lh;
    // x 归一：文本度量盒形矮锚（宽≥8）平移 left 到真实插入点、整形
    // 零宽竖线（与第二键锚同形）；零宽竖线矮锚的 left 本就是插入点，
    // 不动。
    if w >= 8 {
        let n = (g.cur_raw_len.max(1)) as i32;
        let unit = if g.caret_est_unit_w > 0.5 {
            g.caret_est_unit_w
        } else {
            0.41 * lh as f32
        };
        r.left += (unit * n as f32) as i32;
        r.right = r.left + 2;
    }
    SHORT_ANCHOR_MEM_LH.store(lh, Ordering::Relaxed);
    if crate::tsf::trace_on() {
        trace(&format!(
            "qc: 矮锚归一 h={} w={}→行高{} 插入点=({},{})",
            h,
            w,
            lh,
            r.left,
            r.top
        ));
    }
}

/// 【行高防毒化】seed/采纳把锚高写进 est_line_h——矮锚（h<18）不得
/// 把已学到的真行高（≥18）降级覆盖（否则 h<lh/2 恒假=归一永久失效，
/// 一修 b 漏网根因）。真实小字号宿主（行高真 <18）不受影响：旧值
/// 本来就 <18，照常更新。
fn update_est_line_h(g: &mut Shared, r: &RECT) {
    let h_new = (r.bottom - r.top).max(8);
    if h_new >= 18 || g.caret_est_line_h < 18 {
        g.caret_est_line_h = h_new;
        if h_new >= 18 && h_new > SHORT_ANCHOR_MEM_LH.load(std::sync::atomic::Ordering::Relaxed) {
            SHORT_ANCHOR_MEM_LH.store(h_new, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// 焦点视图窗类名（宿主编辑内核判定用：Scintilla 系锚语义特判）。
/// 【死锁修复 2026-09-30】勿走 focus_view_hwnd——其内 TL shared.lock()
/// 在 query_caret（edit session 持锁中）调用=同线程二次上锁自锁
///（std Mutex 不可重入，Notepad3 首键未响应实录）。改 GUITHREADINFO
/// 直查焦点窗：纯 Win32 零锁，qc 本就跑在宿主 UI 线程，hwndFocus 即
/// 正在输入的编辑窗（与 candwin2 四十七修锚对照同源）。
fn focus_view_class() -> Option<String> {
    use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
    unsafe {
        let mut gi = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(0, &mut gi).is_ok() && !gi.hwndFocus.0.is_null() {
            let mut buf = [0u16; 64];
            let n = GetClassNameW(gi.hwndFocus, &mut buf);
            if n > 0 {
                return Some(String::from_utf16_lossy(&buf[..n as usize]));
            }
        }
    }
    None
}

/// 【旧版 conhost 锚 2026-10-15】经典控制台（ConsoleWindowClass）锚点
/// 直读：conhost 的 GetTextExt 在旧版控制台模式（ForceV2=0 / Win10 老
/// 宿主）返回垃圾——实测锚在窗口首行（横幅行 y≈40），光标实际在下面
/// 第 4 行（y≈110+），候选离光标数百 px（现场反馈「cmd 里候选离光标
/// 比较远 X 轴」的复现根源：本机切旧版控制台模式 + 逐行像素对照实
/// 锤；新版 conhost/Windows Terminal 的 GetTextExt 正常，不受影响）。
/// DLL 载在 conhost 进程内——先试直读控制台光标缓冲格位+字体格度换
/// 算像素锚；句柄在 conhost 内不可得（它自己是服务端不是客户端，
/// GetStdHandle/CONOUT$ 双通道实测皆拒）→ 旧版模式锚=客户区左下，
/// 新版落回标准链（实测正确）。
/// 【旧版控制台判定 2026-10-15】HKCU\Console\ForceV2==0 = 用户（或组策
/// 略）切了「使用旧版控制台」——该模式 conhost 的 GetTextExt 返回垃圾
///（实测锚在首行横幅，光标实际在下面第 4 行）。进程级缓存一次：该设
/// 置只对新开控制台生效，变更本来就要重开窗口（=新进程）。
/// 【2026-10-15 门控拆除】ForceV2 不再决定通道选择（管理员 V2 cmd 实锤
/// 同样出垃圾锚，见 query 链注释）——保留函数作诊断参考。
#[allow(dead_code)]
fn console_legacy_mode() -> bool {
    static LEGACY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *LEGACY.get_or_init(|| {
        use windows::core::PCWSTR;
        use windows::Win32::System::Registry::{
            RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
            REG_VALUE_TYPE,
        };
        let sub: Vec<u16> = "Console\0".encode_utf16().collect();
        let name: Vec<u16> = "ForceV2\0".encode_utf16().collect();
        unsafe {
            let mut hk = HKEY::default();
            if RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(sub.as_ptr()),
                0,
                KEY_READ,
                &mut hk,
            )
            .is_err()
            {
                return false; // 无键 = 默认新版
            }
            let mut v: u32 = 0;
            let mut sz: u32 = 4;
            let mut ty = REG_VALUE_TYPE(0);
            let ok = RegQueryValueExW(
                hk,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut ty),
                Some(&mut v as *mut u32 as *mut u8),
                Some(&mut sz),
            )
            .is_ok();
            // 句柄不关：进程级一次查询、conhost 生命周期一个 key 句柄
            //（RegCloseKey 在 Wdk feature，为一次 close 引入 WDK 不值）
            ok && ty == REG_DWORD && v == 0
        }
    })
}

/// 【MSAA 光标锚 2026-10-15】旧版控制台拿真光标的正规通道：读屏软件
/// （NVDA/JAWS）定位经典控制台光标就是走它——控制台窗口线程响应
/// WM_GETOBJECT(OBJID_CARET) 返回 IAccessible，accLocation 给出光标
/// 的**屏幕像素** rect。进程内句柄双通道（GetStdHandle/CONOUT$）在
/// conhost 里是死的（它是服务端不是客户端），但 MSAA 是跨线程窗口
/// 消息——conhost 自己的窗口自己答，畅通。X/Y 全跟真光标（含打字
/// 逐列右移）。失败/出界回 None（落左下兜底）。
fn console_msaa_caret_rect() -> Option<RECT> {
    use windows::core::{Interface, VARIANT};
    use windows::Win32::UI::Accessibility::{AccessibleObjectFromWindow, IAccessible};
    unsafe {
        // 焦点窗=控制台窗（调用方已验类名 ConsoleWindowClass）
        let mut gi = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(0, &mut gi).is_err() || gi.hwndFocus.0.is_null() {
            return None;
        }
        let hwnd = gi.hwndFocus;
        // OBJID_CARET = 0xFFFFFFF8
        let mut punk: *mut core::ffi::c_void = std::ptr::null_mut();
        let hr = AccessibleObjectFromWindow(
            hwnd,
            0xFFFF_FFF8,
            &IAccessible::IID,
            &mut punk as *mut *mut _ as *mut *mut core::ffi::c_void,
        );
        if hr.is_err() || punk.is_null() {
            trace(&format!("qc/console-msaa: 取 IAccessible 失败 hr={hr:?}"));
            return None;
        }
        let acc: IAccessible = std::mem::transmute(punk);
        let (mut l, mut t, mut w, mut h) = (0i32, 0i32, 0i32, 0i32);
        // 子参数=CHILDID_SELF（VT_I4 0）——VARIANT::default() 是
        // VT_EMPTY，IAccessible 按规范拒之（实测「失败」的根源在此，
        // 非接口不支持）。
        let child = VARIANT::from(0i32);
        if acc
            .accLocation(&mut l, &mut t, &mut w, &mut h, &child)
            .is_err()
            || w <= 0
            || h <= 0
        {
            trace("qc/console-msaa: accLocation 失败/空 → 标准链");
            return None;
        }
        // 合理性：锚须落在控制台窗口（含边距）内——防陈旧/垃圾值
        if let Some(fr) = focus_window_rect() {
            if l < fr.left - 64 || l > fr.right || t < fr.top - 64 || t > fr.bottom {
                trace(&format!(
                    "qc/console-msaa: rect=({l},{t},{w},{h}) 出窗界({},{},{},{}) → 弃",
                    fr.left, fr.top, fr.right, fr.bottom
                ));
                return None;
            }
        }
        trace(&format!("qc/console-msaa: 光标 rect=({l},{t},{w},{h})"));
        Some(RECT {
            left: l,
            top: t,
            right: l + w,
            bottom: t + h,
        })
    }
}

/// 【server 通道真光标 2026-10-15】DLL 载在 conhost 内（服务端），进程
/// 内读光标双通道死、MSAA 不给坐标——借 server（外部进程）AttachConsole
/// 到本控制台的客户端（conhost 父进程）读光标格+字体格度换算像素 rect。
/// 后台通道 150ms 预算；80ms 节流。失败 None → 标准链（不钉位）。
fn console_caret_rect_via_server() -> Option<RECT> {
    use std::sync::Mutex;
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    {
        let mut g = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = *g {
            if t.elapsed().as_millis() < 80 {
                return None; // 节流窗内（上一轮刚问过/失败过）
            }
        }
        *g = Some(std::time::Instant::now());
    }
    let resp = match ipc::call(&serde_json::json!({
        "op": "console_caret",
        "pid": std::process::id(),
    })) {
        Some(r) => r,
        None => {
            trace("qc/console-srv: pipe 无响应");
            return None;
        }
    };
    let r = match resp.get("rect").and_then(|v| v.as_array()) {
        Some(a) if a.len() == 4 => a,
        _ => {
            let err = resp.get("err").and_then(|v| v.as_str()).unwrap_or("?");
            trace(&format!("qc/console-srv: 服务端失败 err={err}"));
            return None;
        }
    };
    let v: Vec<i32> = r.iter().filter_map(|x| x.as_i64().map(|n| n as i32)).collect();
    if v.len() != 4 || v[2] <= v[0] || v[3] <= v[1] {
        trace("qc/console-srv: rect 数据畸形");
        return None;
    }
    trace(&format!(
        "qc/console-srv: 光标 rect=({},{},{},{})",
        v[0], v[1], v[2], v[3]
    ));
    Some(RECT {
        left: v[0],
        top: v[1],
        right: v[2],
        bottom: v[3],
    })
}

/// 【console 直读锚 2026-10-15】进程内读控制台光标缓冲格位（最佳情
/// 形——句柄可得时新旧模式同真）。见上方总注释。
fn console_caret_rect() -> Option<RECT> {    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::System::Console::{
        GetConsoleScreenBufferInfo, GetConsoleWindow, GetCurrentConsoleFont, GetStdHandle,
        CONSOLE_FONT_INFO, CONSOLE_SCREEN_BUFFER_INFO, STD_OUTPUT_HANDLE,
    };
    unsafe {
        // 【失败缓存】句柄双通道死后不再每帧重试（CreateFile 失败也是
        // 系统调用开销）——进程级一次定局。
        static API_DEAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if API_DEAD.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        // 通道1：进程标准输出句柄（conhost 内多半没有——试探即知）
        let h = match GetStdHandle(STD_OUTPUT_HANDLE) {
            Ok(h) if !h.is_invalid() => h,
            _ => HANDLE::default(),
        };
        // 通道2：conhost 是控制台服务端不是客户端——标准句柄大概率无，
        // 直开 CONOUT$ 设备（打开走 condrv 路由，进程内未必放行，试探）
        let h = if !h.is_invalid() {
            h
        } else {
            use windows::Win32::Foundation::GENERIC_READ;
            use windows::Win32::Storage::FileSystem::{
                CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
                OPEN_EXISTING,
            };
            let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
            match CreateFileW(
                windows::core::PCWSTR(name.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            ) {
                Ok(h) if !h.is_invalid() => h,
                _ => {
                    trace("qc/console: GetStdHandle/CONOUT$ 均无句柄 → 左下回退/标准链");
                    API_DEAD.store(true, std::sync::atomic::Ordering::Relaxed);
                    return None;
                }
            }
        };
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        if GetConsoleScreenBufferInfo(h, &mut info).is_err() {
            trace("qc/console: GetConsoleScreenBufferInfo 失败 → 标准链");
            return None;
        }
        let mut cfi = CONSOLE_FONT_INFO::default();
        if GetCurrentConsoleFont(h, false, &mut cfi).is_err() {
            trace("qc/console: GetCurrentConsoleFont 失败 → 标准链");
            return None;
        }
        let hwnd = GetConsoleWindow();
        if hwnd.0.is_null() {
            trace("qc/console: GetConsoleWindow 空 → 标准链");
            return None;
        }
        let mut org = POINT { x: 0, y: 0 };
        if !ClientToScreen(hwnd, &mut org).as_bool() {
            trace("qc/console: ClientToScreen 失败 → 标准链");
            return None;
        }
        // 缓冲坐标 → 视口内行列（滚动回滚时 srWindow 是可见窗）
        let vx = (info.dwCursorPosition.X - info.srWindow.Left) as i32;
        let vy = (info.dwCursorPosition.Y - info.srWindow.Top) as i32;
        let cell_w = cfi.dwFontSize.X.max(4) as i32;
        let cell_h = cfi.dwFontSize.Y.max(4) as i32;
        if vx < 0 || vy < 0 || vx > 500 || vy > 200 {
            trace(&format!(
                "qc/console: 光标视口位异常 ({vx},{vy}) → 标准链"
            ));
            return None;
        }
        let left = org.x + vx * cell_w;
        let top = org.y + vy * cell_h;
        let rect = RECT {
            left,
            top,
            right: left + cell_w,
            bottom: top + cell_h,
        };
        trace(&format!(
            "qc/console: 光标格=({},{}) 视口=({},{}) 格度=({},{}) → rect=({},{},{},{})",
            info.dwCursorPosition.X, info.dwCursorPosition.Y, vx, vy, cell_w, cell_h,
            rect.left, rect.top, rect.right, rect.bottom
        ));
        Some(rect)
    }
}

fn query_caret(g: &mut Shared, ctx: &ITfContext, ec: u32) {
    // 【QQ 首键滞后·猜测锚贯穿 2026-10-08】每帧清零：seg1 滞后签名命中
    // 时记录（猜测锚x, 段起点x）后不直接采纳、落入标准链跑组段末探
    // 针——探针真值被正常采纳（零蹦跳）；仍滞后则在采纳点用猜测锚覆
    // 盖（见采纳重校处）。
    g.seg1_stale_guess = None;
    // 【旧锚点快照 2026-09-11】旧实现开头即 g.caret=None，末尾失败
    // 分支却注释「保留旧 caret」——实际锚点已丢（候选窗闪回兜底位）。
    // 先快照，失败时真恢复。
    let prev_caret = g.caret;
    let prev_line_end = g.line_end;
    g.caret = None;
    // 【旧版 conhost 锚 2026-10-15】经典控制台走直读锚（见函数头注释
    // ——旧版模式 GetTextExt 垃圾）；直读失败（句柄不可得——conhost 是
    // 服务端，进程内双通道均死，实测 GetStdHandle/CONOUT$ 皆拒）且是
    // 旧版控制台（HKCU\Console ForceV2=0，实测该模式 GetTextExt 锚在
    // 窗口首行=横幅行而光标在第 4 行）→ MSAA 无障碍通道取真光标
    //（OBJID_CARET+CHILDID_SELF，读屏软件同款；X/Y 全跟）。取不到就
    // 落标准链（【左下固定已取消 2026-10-15】用户拍板：不许钉位——宁
    // 可退回系统原始锚）。新版 conhost（ForceV2=1）GetTextExt 实测正
    // 确——落标准链零改动。仅 ConsoleWindowClass 门控。
    if focus_view_class().as_deref() == Some("ConsoleWindowClass") {
        // 【分通道取证 2026-10-15】三通道各自落 rect（含失败），一次打字
        // 即可定位谁在给垃圾锚。direct 通道原先无痕。
        let r_direct = console_caret_rect();
        trace(&format!(
            "qc/console 通道取证: direct={}",
            r_direct
                .map(|r| format!("({},{},{},{})", r.left, r.top, r.right, r.bottom))
                .unwrap_or_else(|| "无".into())
        ));
        if let Some(rect) = r_direct {
            seed_est_from_anchor(g, &rect, "console");
            g.caret = Some(rect);
            return;
        }
        let r_msaa = console_msaa_caret_rect();
        trace(&format!(
            "qc/console 通道取证: msaa={}",
            r_msaa
                .map(|r| format!("({},{},{},{})", r.left, r.top, r.right, r.bottom))
                .unwrap_or_else(|| "无".into())
        ));
        if let Some(rect) = r_msaa {
            seed_est_from_anchor(g, &rect, "console-msaa");
            g.caret = Some(rect);
            return;
        }
        let r_srv = console_caret_rect_via_server();
        trace(&format!(
            "qc/console 通道取证: srv={}",
            r_srv
                .map(|r| format!("({},{},{},{})", r.left, r.top, r.right, r.bottom))
                .unwrap_or_else(|| "无".into())
        ));
        if let Some(rect) = r_srv {
            seed_est_from_anchor(g, &rect, "console-srv");
            g.caret = Some(rect);
            return;
        }
        trace("qc/console: 三通道皆无真光标 → 标准链（不钉位）");
    }
    // 【特化删除 2026-11】跟打器（虎魄 qie 段模型/晴 pain est 豁免链）
    // 入口分派已删——全部宿主统一走下方标准链。
    // 【单源锚·连续性过滤 2026-09-12 十三次修正】不再在入口拦查询
    //（曾因差一错误第二键未被拦——用户实锤「第二个编码跳一下」）。
    // 改为：段内第 2 键起，成功矩形必须「步进合理」才采纳——同行
    // dx∈[-15,+45]（单键合理步进）或 y 下移>26（换行/下移段）；y 上
    // 移>26=烂锚，同行大幅倒退/猛进=旧布局或 START 矩形。烂锚一律走
    // est 步进（单一位置源，不跳不漂）。首键（seg=1）自由采纳（点击
    // 换位/新段合法大跳）。记事本每键 +11px 全过，无感。
    let Some(comp) = g.composition.clone() else {
        // 【三十一修·反查提示窗锚】无组段帧：查 selection 插入点（实时
        // 光标——反查提示窗的正确锚）；查不出（宿主拒绝/退化）保旧值
        // （比 None→sticky 旧位强：至少是最近的查询值）。
        if let Some(r) = selection_caret_rect(ctx, ec) {
            g.caret = Some(r);
        } else {
            g.caret = prev_caret;
        }
        return;
    };
    let Ok(range) = (unsafe { comp.GetRange() }) else {
        trace("qc: GetRange 失败");
        // 【三十六修】中段失败恢复旧锚：开头快照注释承诺「失败时真
        // 恢复」，此前只有最末失败分支做到——这四个早退把锚丢成 None，
        // 本帧走 no_anchor 抑制链白付一轮 35ms 补显。
        g.caret = prev_caret;
        g.line_end = prev_line_end;
        return;
    };
    let Ok(caret) = (unsafe { range.Clone() }) else {
        trace("qc: Clone 失败");
        // 【三十六修】同上：恢复旧锚
        g.caret = prev_caret;
        g.line_end = prev_line_end;
        return;
    };
    // 【三十一修·首键锚 selection 优先】组段首键（seg=1）GetTextExt 对
    // 含文本的组段范围常返回旧行框（SetText 后布局未更——WPS 首键跳位
    // 同源病，Store 记事本实测反查首键 Δy 偏 31~90px）。selection 是
    // 空 range（纯插入点），宿主即时给出真实位置；查不出（退化/拒绝）
    // 落组段 GetTextExt 老链，行为不劣于旧版。
    // 【三十七修·段首 selection 连续性过滤 2026-09-13】QQ 实锤：上屏
    // 后新段首键的 selection 矩形仍为旧布局值（上屏 14 全角字真实光
    // 标 +210px，selection 报上屏前位置——候选钉在旧位落后 210px，
    // 用户「偏到别处」）。est 基线在上屏帧已 +commit 宽（Op::Commit/
    // C&R 的 est 前移），比异步旧布局 selection 可信：两者差超阈
    //（dx>80 / dy>60，留真换行余量）判旧布局——弃 selection 落标
    // 准链（GetTextExt 段末→est 兜底），并补观测行（旧路径静默无
    // trace 是本案诊断盲区）。
    // 【四十三修补·虎魄豁免】Qt ACP 宿主上 selection 的 GetTextExt
    // 会先触发一次内部布局调用——虎魄（PyQt5）上它失败且疑似连坐
    // 后续组段主查询（43c 实测 START 双查也被拒）。v1.5.2 该宿主
    // 段首直查组段 START 恒成功——虎魄跳过 selection 优先。
    // 【Scintilla selection 弃用 2026-09-30 三轮】一轮 live 直替治了
    // 空文档行首；用户实测「第二行复现」+二轮三分支实测暴露 selection
    // 宽盒/活插入符在 Notepad3（Scintilla）上**各有滞后时刻**：Enter
    // 换行后首键盒滞后（live 即时，517626 帧）、点击后首键 live 滞后
    //（盒即时，6049374 帧）、退格清组字重打双滞后（6050323 帧）——
    // 盒/live/est 三源逐帧轮换错，没有稳定优先级；其间还埋过
    // focus_view_class 走 shared.lock 的同线程自锁（Notepad3 未响应
    // 实录，已改 GUITHREADINFO 无锁版）。而组段 END 折叠点查询在该
    // 宿主 2 键起全程即时准确（用户「二键回正」实锤）→Scintilla 系
    // seg1 整体跳过 selection 优先直接落标准链（43 修虎魄 qie 同款
    // 决策）；查询失败仍有系统插入符/est/60ms 重查兜底。
    if g.seg_key_index == 1
        && !focus_view_class().is_some_and(|c| c.contains("Scintilla"))
    {
        if let Some(r) = selection_caret_rect(ctx, ec) {
            // 【九十修·观测 2026-09-25】seg1 selection 每次返回全量打点：
            // 值 + 活插入符 + 上一锚 + est 现值——与各采纳/拦截分支日志
            // 对照即可完整归因垃圾入口（此前该块两分支零日志=盲区）。
            if crate::tsf::trace_on() {
                let lv = gui_caret_fallback();
                trace(&format!(
                    "qc: seg1sel rect=({},{},{},{}) live=[{}] prev=[{}] est=({},{})",
                    r.left, r.top, r.right, r.bottom,
                    lv.as_ref().map(|x| format!("({},{},{},{})", x.left, x.top, x.right, x.bottom)).unwrap_or_default(),
                    prev_caret.as_ref().map(|x| format!("({},{})", x.left, x.top)).unwrap_or_default(),
                    g.caret_est_x, g.caret_est_y
                ));
            }
            // 【Notepad3 首键宽盒修·二轮 2026-09-30】一轮修（盒内 live
            // 直替）治了空文档行首，用户实测「第二行又复现」——trace 实
            // 锤两型滞后：① 焦点切换/点击后首键（6049374 帧）：selection
            // 宽盒即时（y=本行、中心=插入点），live 插入符滞留上一行（盒
            // 外）→一轮修不触发，宽盒原样采纳（锚位=右缘=插入点+21 右
            // 偏）；② 退格清组字立即重打（6050323 帧）：盒与 live 双双滞
            // 后一拍（y=上一行），live 恰在盒内→一轮修把滞后的 live 当真
            // 值采纳。Scintilla 宽盒语义两轮实测=以插入点为中心（首轮
            // 中心 254↔插入符 252；本轮中心 298=点击处），据此三分支：
            // A live 全在盒内且与 est 基线同带（无基线免检）→live（即时
            //   窄真值，一轮语义保留，全宿主）；
            // B Scintilla 系+est 有基线+盒(live 同错)相对基线整体偏移≈一
            //   行、x 中心贴近 est→布局/caret 双滞后帧，est 基线（上段延
            //   续）才是真值——锚=est 现值并武装 60ms 重查校准；
            // C Scintilla 系其余（live 盒外/缺席）→锚=盒中心 x（插入点）。
            // 非 Scintilla 宿主宽盒保持一轮行为（live 命中即替、否则原
            // 样），影响面不扩大。
            let r = if r.right - r.left > 10 {
                let lh = if g.caret_est_line_h > 0 {
                    g.caret_est_line_h
                } else {
                    (r.bottom - r.top).max(8)
                };
                let est_has =
                    g.caret_est_line_h > 0 && !(g.caret_est_x == 0 && g.caret_est_y == 0);
                let scintilla = focus_view_class()
                    .is_some_and(|c| c.contains("Scintilla"));
                match gui_caret_fallback() {
                    Some(lv)
                        if lv.left >= r.left
                            && lv.right <= r.right
                            && lv.bottom - lv.top > 2
                            && (!est_has || (lv.top - g.caret_est_y).abs() < lh * 6 / 10) =>
                    {
                        if crate::tsf::trace_on() {
                            trace(&format!(
                                "qc: seg1 selection 宽盒{}px→盒内活插入符 ({},{},{},{})",
                                r.right - r.left, lv.left, lv.top, lv.right, lv.bottom
                            ));
                        }
                        lv
                    }
                    _ if scintilla
                        && est_has
                        && (r.top - g.caret_est_y).abs() >= lh * 5 / 10
                        && (r.top - g.caret_est_y).abs() <= lh * 16 / 10
                        && ((r.left + r.right) / 2 - g.caret_est_x).abs() < 40 =>
                    {
                        if crate::tsf::trace_on() {
                            trace(&format!(
                                "qc: seg1 selection 宽盒滞后帧（盒 top={} vs est_y={}）→est 延续锚 ({},{})",
                                r.top,
                                g.caret_est_y,
                                g.caret_est_x,
                                g.caret_est_y
                            ));
                        }
                        arm_caret_recheck_timer();
                        RECT {
                            left: g.caret_est_x,
                            top: g.caret_est_y,
                            right: g.caret_est_x + 2,
                            bottom: g.caret_est_y + lh,
                        }
                    }
                    _ if scintilla => {
                        let cx = (r.left + r.right) / 2;
                        if crate::tsf::trace_on() {
                            trace(&format!(
                                "qc: seg1 selection 宽盒{}px→中心锚 x={}（live 盒外/缺席）",
                                r.right - r.left,
                                cx
                            ));
                        }
                        RECT { left: cx, right: cx, ..r }
                    }
                    _ => r,
                }
            } else {
                r
            };
            // 【虎魄首键矮锚归一】（见 normalize_short_anchor 注释）——
            // seg1 selection 采纳前统一补全矮锚行高。
            // 【BUG8 四修·原始左缘留存】归一会平移 left——est 基线与校
            // 准采样点必须记归一前的原始盒（宿主本帧真实汇报值），显示
            // 锚（g.caret）才用归一后矩形。否则归一平移量混进采样基准
            // 被记成键宽（标准链 raw_left 注释同款毒化，373px 实锤）。
            let mut r = r;
            let r_raw = r;
            normalize_short_anchor(g, &mut r);
            // 【八十八修·播种几何门 2026-09-25】WPS 表格双轮 trace 实锤
            //（18:36 与 18:43 两轮，40 次 d≈700-1180px 大跳瞬落）：组段
            // 建立瞬间 selection GetTextExt 偶发返回文档原点带（EXCEL7
            // 左上 (93,241) 族）或跨标签坐标（(2486,1816) 族，四十二修
            // 多标签摇摆同源）——此刻 prev_caret 已被上屏后的 OnSetFocus
            // 清空、est 已归零，下方 near 恒 true，垃圾被**零日志**采纳
            // 并 seed 进 est 基线；随后 GetTextExt 真值全被极端锚拦截
            //（dx>800）拒收=est 死锁，首显帧靠活插入符救场、非首显帧吃
            // 垃圾 est → 候选窗在格位与左上角之间来回瞬落。门：表格编
            // 辑框（EXCEL6）在位时，selection 结果必须落在框 ±40/±60px
            // 内——报的是本格才准采纳/播种（anchor_in_cell 同款判据）；
            // 框外=垃圾，弃用落标准链（组段 GetTextExt 后方还有极端拦
            // 截防线兜着）。ed6=None（框未建/非表格宿主）不拦，行为不
            // 变。B 方案（est 死锁自愈）因被动等帧响应慢被用户否决——
            // 本门在播种源头一帧拦掉，零等待。
            let gate_block = match excel6_anchor() {
                Some(e) => {
                    let in_cell = r.left >= e.left - 40
                        && r.left <= e.right + 40
                        && r.top >= e.top - 40
                        && r.bottom <= e.bottom + 60;
                    if !in_cell {
                        trace(&format!(
                            "qc: seg1 selection 框外垃圾拦截 rect=({},{},{},{}) 框=({},{},{},{})——弃用落标准链",
                            r.left, r.top, r.right, r.bottom,
                            e.left, e.top, e.right, e.bottom
                        ));
                    }
                    !in_cell
                }
                None => {
                    // 【八十九修 B·焦点窗归属验证 2026-09-25】无编辑框形态
                    //（焦点=表格视图 EXCEL7，单击选中直接打字）第二轮 trace
                    // 实锤：seg1 selection 返回跨标签垃圾 (1858,1273)（焦
                    // 点窗 EXCEL7 右/下界之外），prev=None 近邻防线恒过 →
                    // 零日志播种 est=垃圾 → 23 次极端拦截 + 12 次大跳瞬落。
                    // 修：selection 锚必须落在焦点窗矩形内——真光标必在焦
                    // 点编辑区内，垃圾坐标系必在外。±8px 容差；焦点窗/矩形
                    // 取不到时不拦（行为不变）。
                    let mut block = false;
                    unsafe {
                        let fg0 = GetForegroundWindow();
                        if !fg0.0.is_null() {
                            let tid0 = GetWindowThreadProcessId(fg0, None);
                            let mut gi = GUITHREADINFO {
                                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                                ..Default::default()
                            };
                            if GetGUIThreadInfo(tid0, &mut gi).is_ok()
                                && !gi.hwndFocus.0.is_null()
                            {
                                if is_hufu_family_window(gi.hwndFocus) {
                                    // 【候选窗焦点矫正 2026-10-12】"焦点
                                    // 窗"是本输入法候选窗（点击/菜单收场
                                    // 的焦点回落）——不是宿主几何参照，
                                    // 窗外拦截豁免：真光标矩形照常采纳
                                    // （此前被误拒 → 落标准链陈旧锚 →
                                    // 候选窗大跳=「飘/下移」）。
                                    trace("qc: seg1 selection 焦点窗=本输入法窗口——窗外拦截豁免");
                                } else {
                                    let mut fr = RECT::default();
                                    if GetWindowRect(gi.hwndFocus, &mut fr).is_ok()
                                        && fr.right > fr.left
                                    {
                                        let inside = r.left >= fr.left - 8
                                            && r.left <= fr.right + 8
                                            && r.top >= fr.top - 8
                                            && r.bottom <= fr.bottom + 8;
                                        if !inside {
                                            trace(&format!(
                                            "qc: seg1 selection 焦点窗外垃圾拦截 rect=({},{},{},{}) 焦点窗=({},{},{},{})——弃用落标准链",
                                            r.left, r.top, r.right, r.bottom,
                                            fr.left, fr.top, fr.right, fr.bottom
                                        ));
                                            block = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    block
                }
            };
            if !gate_block {
                let est_ok =
                    g.caret_est_line_h > 0 && !(g.caret_est_x == 0 && g.caret_est_y == 0);
                if est_ok {
                    let dx = r.left - g.caret_est_x;
                    let dy = r.top - g.caret_est_y;
                    if dx.abs() > 80 || dy.abs() > 60 {
                        // 【QQ 跳位滞后·拦截路径指纹门 2026-10-08】大跳
                        //（换聊天窗/点击移位/Esc 多键）使 est 失参照，原样
                        // 拦落标准链=裸采纳陈旧锚（trace 实锤 dx=-99 跳位
                        // 帧裸采纳 → 窗偏左 ~1 键宽）。指纹宿主前移+重查。
                        if seg1_jump_guess(g, &r_raw, &r, "seg1sel_jumpdx") {
                            return;
                        }
                        trace(&format!(
                            "qc: seg1 selection 旧布局拦截 dx={} dy={}（走标准链）",
                            dx, dy
                        ));
                    } else {
                        // 【QQ 首键锚滞后一拍 2026-11】QQ 等异步布局宿主组段
                        // 首键的 selection 查询常报**插入前**位置（段起点）：
                        // selection 虽已被 set_selection_at_end 推到段尾，宿主
                        // 异步布局未追平（真实插入点=段起点+raw×键宽）。
                        // 像素实锤（QQ 用户截图）：首键候选钉在编码左端
                        //（=锚=段起点），第二键 END 查询追平真实光标=「首键
                        // 偏左一格+次键右窜」——QQ 抖动观感的 x 分量同源；
                        // 记事本同步布局 lag≈0 无此症状。签名：同带（|dy|≤
                        // 半行）且恰落后「预期插入点」（est+Δraw×unit，
                        // est_step 同款步进数）0.4-2.6 键宽。
                        // 【锚基准二修 2026-10-08】QQ 单键实测 trace：陈旧锚
                        // =空闲布局段起点（精确），est 链基准被历史采纳值污
                        // 染（实测 +12px）→ est+Δraw 作锚冲过头 15px，+55ms
                        // poll 采纳真锚倒滑 17px=「一蹦一蹦」。锚改陈旧锚+
                        // cur_raw_len×unit；est 链重置到（段起点,0 键）再
                        // est_step——校准采样对同步归零（段起点=0 键状态，
                        // seed_est_from_anchor 的「锚含 cur_raw_len 键」语
                        // 义不符，直接播种会把下键 unit 采样翻倍），下键真
                        // 键给出干净 unit 样本。+60ms 重查自愈照旧；折行假
                        // 警报（步进跨行）退回原样采纳。上限 4 次防空转。
                        let unit = g.caret_est_unit_w;
                        let lh = g.caret_est_line_h.max(8);
                        // 【反查首帧误触修 2026-10-08】组段不存在（反查/
                        // 命令/退格空段的 aux 帧）时 cur_raw_len 是上一段
                        // 残留——d_est 数学全错：滞後签名会凭空命中（残留=1
                        // 时 lag 恰≈1 键），把反查提示窗锚点右推一键宽、est
                        // 被空推一步毒化下段。必须本段组段存在（SetText 已
                        // 跑过）才允许检测。
                        let d_est = if g.composition.is_some() {
                            g.cur_raw_len as i32 - g.caret_est_last_raw
                        } else {
                            0
                        };
                        let expected_x = g.caret_est_x as f32 + d_est as f32 * unit;
                        let lag = expected_x - r.left as f32;
                        let mut lag_fallthrough = false;
                        if g.composition.is_some()
                            && g.caret_est_y != 0
                            && unit > 4.0
                            && g.seg1_stale_retry < 4
                            && (r.top - g.caret_est_y).abs() <= lh / 2
                            && lag >= unit * 0.4
                            && lag <= unit * 2.6
                        {
                            // 基准重置：est=（真段起点, 0 键），校准采样对归零
                            g.caret_est_x = r_raw.left;
                            g.caret_est_last_raw = 0;
                            g.caret_est_cal_x = r_raw.left;
                            g.caret_est_cal_raw = 0;
                            g.caret_est_wrap = 0;
                            est_step(g);
                            if (g.caret_est_y - r_raw.top).abs() <= lh / 2 {
                                g.seg1_stale_retry += 1;
                                g.seg1_lag_host = true;
                                arm_caret_recheck_timer();
                                if crate::tsf::trace_on() {
                                    trace(&format!(
                                        "qc: seg1 selection 滞后一拍 lag={:.1}≈{:.1}键 → 猜测锚=段起点+{}键宽 ({},{}) 贯穿探针",
                                        lag,
                                        lag / unit,
                                        g.cur_raw_len,
                                        g.caret_est_x,
                                        g.caret_est_y
                                    ));
                                }
                                // 【猜测锚贯穿 2026-10-08】不在此采纳——记
                                // （猜测锚, 段起点）落入下方标准链跑组段末
                                // 探针：探针真值被正常采纳（零蹦跳，且采样
                                // 块用的 cal=(0,段起点) 恰好出干净键宽样
                                // 本）；探针仍滞后（本帧布局整体未追平）则
                                // 在采纳点用猜测锚覆盖（见采纳重校处）。
                                g.seg1_stale_guess = Some((g.caret_est_x, r_raw.left));
                                // 【三修·fire 即写猜测锚】并发读者（管道线
                                // update_ui）与标准链任何中途失败路径都应
                                // 见猜测值而非空/陈旧——裁决块未追平时再
                                // 重申一次。
                                g.caret = Some(RECT {
                                    left: g.caret_est_x,
                                    top: g.caret_est_y,
                                    right: g.caret_est_x + 2,
                                    bottom: g.caret_est_y + lh,
                                });
                                lag_fallthrough = true;
                            }
                            // 折行假警报：est 步进跨行——退回原样采纳
                            //（下方 seed 会把 est 重校回本帧盒）。
                        }
                        if !lag_fallthrough {
                            // 【QQ 跳位滞后·est_ok 路径指纹门 2026-10-08】
                            // lag 出带只说明 est 停在旧位判不了，不说明锚新
                            // 鲜——指纹宿主前移 raw 键宽+挂重查（见
                            // seg1_jump_guess）。
                            if seg1_jump_guess(g, &r_raw, &r, "seg1sel_jump") {
                                return;
                            }
                            seed_est_from_anchor(g, &r_raw, "seg1sel_estok");
                            // 【seg1 selection 播种校准对修正 2026-10-08】
                            // 陈旧锚=0 键位置，seed 的 cal=(cur_raw_len, x)
                            // 语义错位——次键采样跨两键=unit 系统性 2 倍毒
                            //（QQ trace 实锤 24.7 vs 真实 12.7，历史 unit
                            // 偏大即此源）。seg1 selection 播种一律 cal=
                            // (0, 段起点)：次键 draw=2 跳过采样（不毒），
                            // 键3+ 从标准链自身的重置点出干净样本。真值宿
                            // 主（记事本）r 本含 cur_raw_len 键，同样只损
                            // 失一次采样机会、无污染。
                            g.caret_est_cal_raw = 0;
                            g.caret_est_cal_x = r_raw.left;
                            g.caret = Some(r);
                            return;
                        }
                        // lag_fallthrough：滞后帧贯穿，落入下方标准链（组段末探针）
                    }
                } else {
                    // 【四十二修·无基线段首防摇摆】est 无基线时段首 selection
                    // 原为无条件采纳——WPS 多标签 GetSelection 摇摆（表格标
                    // 签值混入）直达 g.caret（且采纳即 return 使 est 永远建不
                    // 了基线，过滤恒失效）。加与最近锚(prev_caret)的连续性：
                    // 差>100/60 判非本文档值，弃 selection 落标准链（GetTextExt
                    // 段末建基线——此后 est_ok=true 走正常过滤，自愈）。
                    let near = match prev_caret {
                        Some(p) => (r.left - p.left).abs() <= 100 && (r.top - p.top).abs() <= 60,
                        None => true,
                    };
                    // 【QQ 首键滞后·冷启动层 2026-10-08】est 无基线（焦点
                    // 清理/新线程）时上面的 near 会把 QQ 陈旧锚（=段起点，
                    // 在 prev 后方 0.4-2.6 键宽）原样采纳=「首键偏左」冷启
                    // 动形态。用进程级键宽记忆做同款滞后签名：r 恰在 prev
                    // 后方该量级且同带（折行的跨行 Δtop 由行高记忆挡掉）
                    // → 锚=段起点+cur_raw_len×记忆宽，est 按真锚语义播种
                    //（锚含 cur_raw_len 键，seed 语义此处成立），校准采样
                    // 对随 seed 建立，下键真锚即出干净样本。真值宿主（记
                    // 事本等）r 必在 prev 前方 ≥1 真键宽，不在带内不触发。
                    if g.composition.is_some() {
                        if let Some(p) = prev_caret {
                            let u_mem = est_unit_mem();
                            let mem_lh = SHORT_ANCHOR_MEM_LH
                                .load(std::sync::atomic::Ordering::Relaxed)
                                .max(24);
                            let dx = r.left - p.left;
                            let dy_lag = (r.top - p.top).abs() as f32;
                            if u_mem >= 5.0
                                && g.seg1_stale_retry < 4
                                && dx <= (-(u_mem * 0.4)) as i32
                                && dx >= (-(u_mem * 2.6)) as i32
                                && dy_lag <= mem_lh as f32 / 2.0
                            {
                                let adv =
                                    (g.cur_raw_len as f32 * u_mem).round() as i32;
                                let ar = RECT {
                                    left: r_raw.left + adv,
                                    top: r_raw.top,
                                    right: r_raw.left + adv + 2,
                                    bottom: r_raw.bottom,
                                };
                                g.seg1_stale_retry += 1;
                                arm_caret_recheck_timer();
                                if crate::tsf::trace_on() {
                                    trace(&format!(
                                        "qc: seg1 selection 冷启动滞后 dx={dx}≈{:.1}键(记忆宽{u_mem:.1}) → 锚=段起点+{}键宽 ({},{}) +60ms 重查",
                                        dx as f32 / u_mem,
                                        g.cur_raw_len,
                                        ar.left,
                                        ar.top
                                    ));
                                }
                                seed_est_from_anchor(g, &ar, "seg1sel_coldlag");
                                g.caret = Some(ar);
                                return;
                            }
                        }
                    }
                    if near {
                        // 【QQ 冷启动滞后·near 路径指纹门 2026-10-08】无基
                        // 线帧无从判滞后——指纹宿主前移（见 seg1_jump_guess，
                        // unit 用进程记忆兜底）；同步宿主 near 采纳+重查兜
                        // 底不变。
                        if seg1_jump_guess(g, &r_raw, &r, "seg1sel_coldfp") {
                            return;
                        }
                        // 【三十四修·selection 播种 est】同上
                        // 【BUG8 四修】播种用原始盒（同 estok 分支）。
                        seed_est_from_anchor(g, &r_raw, "seg1sel_near");
                        // 【seg1 selection 播种校准对修正 2026-10-08】同
                        // estok 分支：陈旧锚=0 键位置，cal 对归 (0, 段起点)
                        // 防 2 倍 unit 毒（次键 draw=2 跳过采样）。
                        g.caret_est_cal_raw = 0;
                        g.caret_est_cal_x = r_raw.left;
                        // 【QQ 冷启动滞后·near 采纳挂重查 2026-10-08】无基
                        // 线帧无从判滞后（QQ 首键此处采到的常是陈旧锚，
                        // trace 实锤 est=(0,0) 冷启动连环 near 采纳=窗口钉
                        // 死旧位置）。+60ms 重查：真锚到达即滑正（一次小
                        // 滑，好过钉死）；同步宿主重查同值=无感。
                        arm_caret_recheck_timer();
                        g.caret = Some(r);
                        return;
                    }
                    // 【QQ 冷启动滞后·far 路径指纹门 2026-10-08】无基线远距
                    //（跳位后首键且 est 恰被清）同样前移（见 seg1_jump_guess）。
                    if seg1_jump_guess(g, &r_raw, &r, "seg1sel_coldfar") {
                        return;
                    }
                    trace("qc: seg1 selection 摇摆拦截（无基线，走标准链）");
                }
            }
        }
    }
    // 【锚=编码尾 2026-09-12 定版】逐键跟随：SetSelection 已把选区推
    // 到段末，collapse END 量的就是编码尾（Chromium 按 selection 返回
    // ——实测键 u→r 锚 184→195 前进；EDIT 型返回 END 折叠点同义）。
    // 【特化删除 2026-11】虎魄 START 锚分支已删——全宿主统一 END。
    let anchor = TF_ANCHOR_END;
    if unsafe { caret.Collapse(ec, anchor) }.is_err() {
        trace("qc: Collapse 失败");
        return;
    }
    let Ok(view) = (unsafe { ctx.GetActiveView() }) else {
        trace("qc: GetActiveView 失败");
        // 【三十六修】同 GetRange/Clone 早退：恢复旧锚，不掉成 None
        g.caret = prev_caret;
        g.line_end = prev_line_end;
        return;
    };
    let mut clipped = BOOL(0);
    // 【静打锚·定版教训 2026-11】v6~v10 在此处加过「stub 换算+早退」
    // 块——早退跳过标准链后被实锤打断组段 SetText 链（面板窗在、内容
    // 空、无候选），整条线废弃。静打锚点唯一存活方案=candwin2 show()
    // 内的像素差分探针（纯定位消费，不碰文本管线）；此处保持全宿主
    // 统一标准链，零静打特判。
    // 双查取末次：部分应用（如跟打器）文本布局异步——按键后第一次
    // 查询常返回旧布局（前一位置），第二次才反映新光标。锚点在旧/新
    // 之间交替正是候选窗「中间→下面→中间」跳动的病根。连查两次取
    // 末次非退化结果，迫使懒布局在本次渲染前完成。
    // 【二十五修·自适应单查】双查的第二查为懒布局宿主强制收敛；布局
    // 已稳的宿主两查恒同值=白付一次宿主布局回调（WPS Qt 布局锁下
    // 10-30ms/次，逐键 ×2 是全键延迟大头）。连续 3 帧双查同值 →
    // 转单查；单查被判烂锚/失败 → 清计数回双查。
    // 【特化删除 2026-11】跟打器 single-probe 建基线帧标记已删——
    // 只剩自适应单查（qc_probe_steady≥3）一条路。
    let probes: u32 = if g.qc_probe_steady >= 3 {
        1
    } else {
        2
    };
    let mut prev_ok: Option<RECT> = None;
    let mut last_ok: Option<RECT> = None;
    for _ in 0..probes {
        let mut rect = RECT::default();
        if unsafe { view.GetTextExt(ec, &caret, &mut rect, &mut clipped) }.is_ok() {
            // 【撤销 64px 高度过滤 2026-09-08】跟打器大字号行高 ~135px、
            // 竖线 caret 宽 2px——此前误判为「整行框」全量丢弃，导致
            // 跟打器锚点永远缺失、候选框被抑制（QQ 行高正常不受影响，
            // 用户实测「QQ 里有、跟打器里没有」）。高行高宿主 caret
            // 本就如此，bottom=行底即正确视觉位置；只保留几何退化
            //（零/反转）判据。
            let degenerate = rect.bottom <= rect.top
                || rect.right < rect.left
                || (rect.left == 0 && rect.top == 0 && rect.right == 0 && rect.bottom == 0);
            // 【Excel 首键整框矩形 2026-09-12】Excel cell editor 首键
            // GetTextExt 返回**整个编辑框**矩形（trace 实测宽 1584px，
            // left=框左缘≠点击处，候选框「太偏」）——竖线 caret 锚恒窄
            //（2-65px），超宽=整框烂锚：丢弃走系统插入符/est。Excel
            // 第二键起返回正常窄矩形（60px）不受影响；正常宿主竖线
            // 锚不会 >300 宽，零误伤。
            let too_wide = rect.right - rect.left > 300;
            if !degenerate && !too_wide {
                prev_ok = last_ok;
                last_ok = Some(rect);
            }
        }
    }
    // 自适应计数：双查两值同 → 稳态计数 +1（3 帧后转单查省一半
    // 宿主布局回调）；不同/缺值 → 归零（懒布局仍在抖，保双查）。
    if probes == 2 {
        g.qc_probe_steady = match (prev_ok, last_ok) {
            (Some(a), Some(b)) if a.left == b.left && a.top == b.top => {
                g.qc_probe_steady.saturating_add(1)
            }
            _ => 0,
        };
    }
    // 【虎魄首键矮锚归一】组段 END 链成功值同样先归一（虎魄首段帧
    // 返回 14×16 矮盒，与 selection 链同源同病）。
    // 【BUG8 四修·原始左缘留存】归一会平移 left（+unit×n）——步宽校准
    // 采样必须量「原始值→原始值」：归一后的合成位置一旦混进采样基准，
    // 平移量本身被记成键宽（实测：首锚 1442→归一 1477，下一键 raw=1850，
    // 被记成"一键 373px"→unit_w=373 毒化，之后每词首锚=真起点+373，
    // 右飘 300+px，trace 三例实锤）。先留存归一前 left。
    let mut raw_left: i32 = 0;
    if let Some(ref mut r) = last_ok {
        raw_left = r.left;
        normalize_short_anchor(g, r);
    }
    let Some(mut rect) = last_ok else {
        g.qc_probe_steady = 0; // 单查失败可能是布局未收敛——回双查
        // 两次均失败/退化：先试系统插入符（打包宿主 GetTextExt 常态
        // 失败——但段内 SetSelection 已把插入符推到段尾/上屏后 commit
        // 尾，系统插入符恰是要的锚点）。
        // 【十四次修正·gui 兜底也过滤】用户实锤「第二键跳走、打几个
        // 又跳回、回来后不贴」仍复现——Chromium 偶发残留/错位的系统
        // 插入符从这层直接采纳（无过滤）把窗拉走；后续键它消失、est
        // 接管跳回但坐标已偏。est 已有位置时 gui 矩形同样过连续性
        //（同行 dx∈[-15,+45] 或 y 下移换行），烂的弃用走 est。打包/
        // UWP 宿主 est_line_h=0（GetTextExt 恒失败）不受影响，照旧。
        // 【十五次修正】gui 兜底同放宽：仅极端疯狂值拦（正常倒退=
        // 位置真相，est 超前时真实拉回是纠偏不是烂锚）。
        if let Some(r) = gui_caret_fallback() {
            // 【三十七修·首键活锚直采 2026-10-21】段首（seg=1）est 基线
            // 还是上一格/上一文档的旧值——换格/切焦后真实插入符与 est
            // 的差常超 dx 阈被拦（Excel 换格 dx 可达数百 px），活插入符
            // 被 est 旧值否决=首键锚停在旧位。首键活锚无条件采
            //（GUITHREADINFO 独立于宿主布局，GetTextExt 双失败帧它是
            // 唯一真值）；段内（≥2 键）维持原连续性过滤不变。
            let plausible_gui = if g.seg_key_index >= 2 && g.caret_est_line_h > 0 {
                let dy = r.top - g.caret_est_y;
                let dx = r.left - g.caret_est_x;
                !(dx > 800 || dx < -300 || dy < -300)
            } else {
                true
            };
            if plausible_gui {
                g.caret = Some(r);
                trace("qc: GetTextExt 失败，系统插入符兜底");
                return;
            }
            trace("qc: 系统插入符烂锚拦截（走 est）");
        }
        // 【增量估算 2026-09-12 十一次修正·记事本同款数据流】用户拍板
        // 「按记事本那样弄好」——记事本流畅的本质=每键一个真实矩形、
        // 步进均匀。旧估算（绝对位置=基准+累计）两宗罪：①与任何成功
        // 查询交替出现时位置来回跳（syf 的 f 抖动）；②x 不折行、累计
        // 宽越过行尾后窗飞到屏幕边（「一下跳的好远」）。改纯增量：每
        // 键 x += (raw 增量)×0.41×行高；上屏 x += commit 宽（0.6 全角
        // /0.41 半角）；行内累计宽超行宽（前台窗宽-160）即折行：y +=
        // 行高、x 回行首。任何成功查询（点击后首段）天然重校为真实
        // 位置。candwin 收到的=每键 +N 的矩形序列，与记事本同形。
        if g.caret_est_line_h > 0 {
            est_step(g);
            // 【十九次修正·est 帧恢复 60ms 重查】监控实锤（04:16:48-51）：
            // 打字中 poll 查询必失败（Chromium 布局未完成），est 步宽系
            // 数与真实差 3-6px/键渐增，窗滞后 30-60px 攒到停顿才被真实
            // 帧一次拉回（用户「分两段才跟上，中间有间隔」）。恢复 est
            // 帧重查：60ms 后布局完成，重查成功→真实校准（双向滑动+
            // 2px 死区+动态时长可平滑消化拉回，不似旧瞬移时代会抖）。
            // 重查失败→est_step 幂等（d=0 位置不变），无害。
            // 【特化删除 2026-11】跟打器豁免已删——全宿主统一武装。
            arm_caret_recheck_timer();
            return;
        }
        g.caret = prev_caret;
        g.line_end = prev_line_end;
        // 【Chromium 跨帧竞态自愈 2026-09-12】SetText 后立即 GetTextExt
        // 可能失败（渲染进程异步布局，同帧双查也等不到——Typora 第三
        // 键实录）：武装 60ms 重查定时器，到点强制 update_ui 重跑本键
        // SetPreedit（CARET_TIMER 已置 caret_force），跨帧拿到新锚。
        // 【特化删除 2026-11】跟打器豁免已删——全宿主统一武装。
        arm_caret_recheck_timer();
        trace("qc: GetTextExt 失败，武装 60ms 跨帧重查");
        return;
    };
    // GetTextExt 返回屏幕坐标（MSDN）——不再做客户区→屏幕转换
    // 【三十次修正·WPS 坐标系 2026-09-12】WPS（32 位 Qt）的 GetTextExt
    // 返回「页面坐标」：绝对值既非屏幕也非主窗客户区（主窗原点平移
    // 实测更偏），动态标定见下方；此宿主的锚修正走 3513 域注释。
    trace(&format!(
        "qc: raw=({},{},{},{})",
        rect.left, rect.top, rect.right, rect.bottom
    ));
    // 【十五次修正·真实优先 2026-09-12】深度诊断（verify33）实锤：
    // Typora 真实查询全程存活（670 帧 vs est 1024 帧的交替=est 超前
    // 40px 后真实拉回被「烂锚拦截」拒收形成死锁——「跳走/跳回/不
    // 贴」的真正根因是我自己的过滤）。改为：真实成功即采纳重校
    //（est 短基线归零，误差累积不过一键），仅极端疯狂值（错窗口/
    // 错控件级）拦截。est 只在真失败时兜底。
    // 【虎魄死锁修 2026-09-12 三修】trace 实锤（43.28-43.56 时段）：
    // 跟打器 est 飞到 2333-2881（出窗），真实帧 1002-1452 每键 +50px
    // 步进稳定却全被 dx<-300 拦截——**est 超前型死锁**：真实帧永远
    // 进不来，est 永不重校，候选挂窗右缘不贴光标（用户实测「没有
    // 发行版效果好」——发行版靠 est 折行周期性侥幸自救）。跟打器
    // GetTextExt 步进全程可靠（trace 全段证明），虎魄 dx 下限放宽到
    // -3000：真实优先，死锁解。
    if g.seg_key_index >= 2 && g.caret_est_line_h > 0 && !(g.caret_est_x == 0 && g.caret_est_y == 0)
    {
        // 【est 未初始化跳过 2026-09-12 七修】切格后 est 已归零（无基
        // 线哨兵 x=y=0）——此时无锚可拦：真实帧直接采纳（否则拿 (0,0)
        // 比较出的巨大 dx 会拦死真实帧，锁死无效 est）。
        let dy = rect.top - g.caret_est_y;
        let dx = rect.left - g.caret_est_x;
        // 【三十六修·QQ est 超前死锁 2026-09-13】用户实锤 QQ 里
        // 「Ctrl+A 删光重打，候选偏到别处」：已上屏文本的删除不经组段，
        // est 不可见（est 只跟组段 raw_len），新段继承旧段终点；真实
        // 光标已大幅回退（trace：est=2425 vs raw=1991，dx=-434）——原
        // 非跟打器阈 -300 把真实帧拦死，est 永不重校=死锁错位。真实帧
        // 是事实、est 是猜测：非跟打器阈放宽到 -1500（拦真疯狂值
        // 错窗口级），QQ 类删除/重排场景 dx∈[-1500,0] 的真实帧一律
        // 放行重校。【特化删除 2026-11】跟打器 -3000 特例已删——
        // 全宿主统一 -1500。
        let lo = -1500;
        if dx > 800 || dx < lo || dy < -300 {
            // 【九十二修·归属仲裁 2026-09-25】九十一修的活插入符仲裁在
            // 本宿主从未触发（live=[] 结构性缺失，九十修插桩实锤）。改
            // 焦点窗归属（live-free）：被拦值若落在焦点窗矩形内=被冤枉
            // 的真值——WPS 表格换格不发 OnSetFocus（同文档焦点窗不变），
            // est 基线跨组段存活，新格真值与旧格基线差恒定（实锤 dy=-446
            // 每帧恒判烂锚=死锁，show 侧两格交替=AB 来回）。窗内 → est
            // 重校为本帧真值并采纳，死锁一帧解除；窗外=真垃圾维持拦截
            //（dy<-300 防线对窗外垃圾语义不变）。
            if let Some(fr) = focus_window_rect() {
                let inside = rect.left >= fr.left - 8
                    && rect.left <= fr.right + 8
                    && rect.top >= fr.top - 8
                    && rect.bottom <= fr.bottom + 8;
                if inside {
                    trace(&format!(
                        "qc: 换格归属仲裁 rect=({},{}) 焦点窗=({},{},{},{}) → 重校采纳",
                        rect.left, rect.top, fr.left, fr.top, fr.right, fr.bottom
                    ));
                    seed_est_from_anchor(g, &rect, "recell_focus");
                    g.caret = Some(rect);
                    return;
                }
            }
            g.qc_probe_steady = 0; // 烂锚：单查拿到旧布局值，回双查
            trace(&format!("qc: 极端锚拦截 dx={} dy={}（est 步进）", dx, dy));
            est_step(g);
            return;
        }
    }
    // 成功查询=增量估算重校点：步进位置对齐真实矩形。
    // 【特化删除 2026-11】虎魄文档坐标钳制（hupo_clamp）已删。
    // 【Scintilla 折叠点宽盒·suppress 2026-09-30 三轮】seg1 跳过
    // selection 后实测：组段 END 折叠点查询在组段刚建瞬间返回的仍是
    // **上次提交处的旧布局盒**（实测 (299,182,339,202) y/x=上一行「玉
    // 玉玉」末尾，而组字已换行）——该内核组段建立到布局生效有 ~60ms
    // 滞后，期间一切即时查询（selection/组段折叠点）都是旧值；seg2
    // 窄盒准是因为布局早已追平。修：seg1 查询回宽盒（>10px）→本帧
    // suppress（g.caret=None 走显示层抑制链）+武装 60ms 重查；布局
    // 追平后的重查帧/第二键窄盒自然正确。suppress 至多 2 帧，第 3 帧
    // 中心化采纳（(left+right)/2≈插入点，两轮实证）防慢打场景候选
    // 永不出。快打不受影响（第二键窄盒直出）。
    if rect.right - rect.left > 10
        && focus_view_class().is_some_and(|c| c.contains("Scintilla"))
    {
        if g.seg_key_index == 1 && g.seg1_wide_suppress < 2 {
            g.seg1_wide_suppress += 1;
            arm_caret_recheck_timer();
            if crate::tsf::trace_on() {
                trace(&format!(
                    "qc: 组段折叠点宽盒{}px（y={}）→seg1 suppress 等布局（第{}帧）",
                    rect.right - rect.left,
                    rect.top,
                    g.seg1_wide_suppress
                ));
            }
            return; // g.caret=None → 显示层抑制 + 60ms 重查
        }
        let cx = (rect.left + rect.right) / 2;
        if crate::tsf::trace_on() {
            trace(&format!(
                "qc: 组段折叠点宽盒{}px→中心化 x={}（插={}..{}）",
                rect.right - rect.left,
                cx,
                rect.left,
                rect.right
            ));
        }
        rect.left = cx;
        rect.right = cx;
    }
    g.seg1_wide_suppress = 0;
    g.seg1_stale_retry = 0;
    // 【九十二修·无基线归属验证 2026-09-25】八十九修的活插入符交叉
    // 验证在本宿主结构性失效（Qt 自绘光标，系统插入符恒缺失——九十
    // 修插桩实锤 seg1sel 39 帧 live=[] 全空，该门一次未触发），标准
    // 链无基线采纳点因此裸奔：垃圾 (1265,1928)（焦点窗外 612px）直
    // 进 est 基线 → 真值全被极端拦截拒收=死锁+大跳瞬落。改用焦点窗
    // 归属（live-free）：est 无基线时，GetTextExt 结果必须落在焦点窗
    // 矩形内（±8）——真光标必在焦点编辑区，垃圾坐标系必在外。窗外=
    // 垃圾，恢复旧锚不重校（真值帧随后到来自然采纳）。
    if host_is_wps() && g.caret_est_x == 0 && g.caret_est_y == 0 {
        if let Some(fr) = focus_window_rect() {
            let inside = rect.left >= fr.left - 8
                && rect.left <= fr.right + 8
                && rect.top >= fr.top - 8
                && rect.bottom <= fr.bottom + 8;
            if !inside {
                trace(&format!(
                    "qc: 无基线归属拦截 rect=({},{},{},{}) 焦点窗=({},{},{},{})——恢复旧锚",
                    rect.left, rect.top, rect.right, rect.bottom,
                    fr.left, fr.top, fr.right, fr.bottom
                ));
                g.caret = prev_caret;
                g.line_end = prev_line_end;
                return;
            }
        }
    }
    // 【三十八修·步宽校准采样】重校点间距=真实位移——与上次采样点
    //（同段内，键数差 d>0）的 (Δx/Δraw)=真实每键宽样本，指数平滑进
    // unit_w（样本须同向合理：0<Δx<400，防上屏换行/点击混入）。上
    // 屏/断段已重置 cal 点，跨段样本不会进来。首个样本直接采用。
    // 【三十八修补】cal_raw=-1=哨兵（上屏 est 前移是估算值，不能当
    // 采样基准——否则首个样本混入 commit 估宽误差，虎魄 lh=140 时
    // 污染 ~70px/字）。哨兵帧只重记采样点不出样本。
    // 【BUG8 四修·三保险】①基准与分子都改用归一前 raw_left（合成位
    // 置混进基准=把归一平移量记成键宽，373px 毒化 trace 三例实锤）；
    // ②样本上限从 400 收紧到 1.25×行高（同向一键位移显著超行高物理
    // 不可能——惰性布局宿主的过期追赶值 dx=408/441 一类全拒；行高是
    // 比例量随 DPI 缩放等比=不同缩放同一效果；1.25 系数容紧凑行距
    // 宿主全角步进）；③仅采相邻键对（draw==1）——跳键对（draw≥2，
    // 中间帧失败/被拦）的 Δx 可能只是「部分追赶」（trace 实锤：14 键
    // 长编码布局只追 68px，dxr/draw=9.7px 毒小样本），每键真宽不可
    // 分解；相邻对 Δx=恰一键推进，无歧义。牺牲：WPS 类「打字中恒失
    // 败、停顿才成功」的稀疏宿主不再采样——退 0.41×行高启发式（即
    // 三十八修前的长期行为，无回归）。
    // 【发布收口】采样热路径——trace_on() 前置。
    // 【BUG8 四修·滞后追赶值不采】惰性布局宿主过期追赶帧（raw 停留
    // 旧值、下一帧跳两个键位）连「相邻键对」都会污染：本帧与上采样
    // 点同 raw（无键增量）时把采样点推到本帧 raw_left 等于把过期值
    // 记成新键的基线。防守：基线更新无条件（含失败帧后的成功帧），
    // 但采样只在上点 raw 严格小于本帧 raw（=本帧新鲜）时出——上点
    // 本身过期的场景由 ②的上限一并兜底。
    {
        let draw = g.cur_raw_len as i32 - g.caret_est_cal_raw;
        // 【QQ 首键滞后·防脏采样 2026-10-08】猜测锚帧：仅当采纳值≈猜
        // 测锚（真插入点，样本=真键宽×raw 干净）才允许采样；仍落后的
        // 部分追赶值（段起点+ε，ε 非整键宽）会出脏样本毒 unit。
        let guess_near = match g.seg1_stale_guess {
            Some((gx, _)) => {
                (raw_left as f32 - gx as f32).abs() <= g.caret_est_unit_w.max(4.0) * 0.6
            }
            None => true,
        };
        if draw == 1 && g.caret_est_cal_raw >= 0 && guess_near {
            let dxr = (raw_left - g.caret_est_cal_x) as f32;
            let dx_cap = if g.caret_est_line_h >= 8 {
                g.caret_est_line_h as f32 * 1.25
            } else {
                400.0
            };
            if dxr > 0.0 && dxr < dx_cap {
                let sample = dxr;
                let old = g.caret_est_unit_w;
                g.caret_est_unit_w = if old <= 0.5 {
                    sample
                } else {
                    old * 0.6 + sample * 0.4
                };
                // 【QQ 首键滞后·进程级记忆】见 EST_UNIT_MEM 注释。
                est_unit_mem_update(g.caret_est_unit_w);
                if crate::tsf::trace_on() {
                    trace(&format!(
                        "qc: 步宽采样 raw {}→{} → unit {:.1}",
                        g.caret_est_cal_x, raw_left, g.caret_est_unit_w
                    ));
                }
            }
        }
    }
    g.caret_est_cal_raw = g.cur_raw_len as i32;
    g.caret_est_cal_x = raw_left;
    // 【九十修·观测】标准链成功采纳（重校）点显式打行——原只有前置
    // 的 qc: raw（成功/被拦都打），采纳与拦截无法区分。
    // 【发布收口】trace_on() 前置——每键热路径，format! 不进生产。
    if crate::tsf::trace_on() {
        trace(&format!(
            "qc: 采纳重校 rect=({},{},{},{}) seg={}",
            rect.left, rect.top, rect.right, rect.bottom, g.seg_key_index
        ));
    }
    g.caret_est_x = rect.left;
    g.caret_est_y = rect.top;
    g.caret_est_wrap = 0;
    g.caret_est_last_raw = g.cur_raw_len as i32;
    // 【行高防毒化·虎魄二修】采纳重校同 seed：矮锚不降级真行高。
    update_est_line_h(g, &rect);
    // 【QQ 首键滞后·猜测锚裁决 2026-10-08】滞后签名命中帧贯穿到此处：
    // 探针采纳值仍≈段起点（±0.3 键内=本帧布局整体未追平，返回的还是
    // 旧值系）→ 用猜测锚（段起点+已键入宽）覆盖，est/校准对同步对齐
    //（+60ms 重查真锚时 draw=1 出干净键宽样本）；探针已给出段起点以
    // 外的新值（哪怕只追平一半）→ 信探针（已正常采纳+干净采样），零
    // 蹦跳，猜测锚丢弃。判据用「≈段起点」而非「落后猜测锚」：猜测锚
    // 本身带 unit 误差，真值也可能落后它半键——只有「探针返回的还是
    // 段起点」才证明布局没追平。
    // 【QQ 首键滞后·猜测帧跳过常规写 2026-10-08 三修】此前裁决块插在
    // 常规写之前，常规写无条件把 g.caret 刷回陈旧值=覆盖永远失效
    //（trace 实锤：覆盖为猜测锚 (1241) 后 2ms show[入] 锚=1231）。猜
    // 测帧的 caret 由裁决块统一定值（未追平=猜测锚/追平=真锚），常规
    // 写跳过。flag 必须在裁决块 .take() 消耗前捕获。
    let seg1_guess_frame = g.seg1_stale_guess.is_some();
    if let Some((gx, sx)) = g.seg1_stale_guess.take() {
        let u = g.caret_est_unit_w.max(4.0);
        if (rect.left - sx).abs() as f32 <= u * 0.3 {
            let lh2 = g.caret_est_line_h.max(8);
            g.caret = Some(RECT {
                left: gx,
                top: rect.top,
                right: gx + 2,
                bottom: rect.top + lh2,
            });
            g.caret_est_x = gx;
            g.caret_est_wrap = 0;
            g.caret_est_last_raw = g.cur_raw_len as i32;
            g.caret_est_cal_x = sx;
            g.caret_est_cal_raw = 0;
            if crate::tsf::trace_on() {
                trace(&format!(
                    "qc: 滞后探针未追平 采纳=({},{}) → 覆盖为猜测锚 ({},{})",
                    rect.left, rect.top, gx, rect.top
                ));
            }
        } else {
            // 探针已追平（真值）：显式写真值（本帧下方 4632 常规写因
            // 猜测帧跳过，由这里接手）。
            g.caret = Some(rect);
            if crate::tsf::trace_on() {
                trace(&format!(
                    "qc: 滞后探针已追平 真锚=({},{}) 采纳（猜测锚废弃）",
                    rect.left, rect.top
                ));
            }
        }
    }
    // 【BUG8 四修B·推进规则撤除】四修的「滞后布局推进」（组段内锚至
    // 少推进到 上锚+unit×draw）基于「组段内光标必随键右移」假设——
    // snap13 trace 实锤该假设在跟打器不成立：整个编码渲染在一个格
    // 内，组段内真光标恒在 段首+1格（seg2..k 的 raw 恒=start+84 冻结
    // ——那是真值不是过期布局）；按键推进把显示锚每键顶出 +84 → 候
    // 选逐键右飘（用户实测「向右移动太多、太飘」）。撤除推进：成功
    // 帧显示锚=宿主汇报值（组段内恒定=真光标恒定），词首由矮锚归一
    //（+unit×1=首键真插入点）负责，段间由上屏前移+新词重归一接力。
    // unit_w 仍按格宽校准（实测 84=一格），供词首归一/est 失败帧兜底。
    // 【QQ 首键滞后·猜测帧跳过常规写（flag 见上方裁决块前捕获）】
    if !seg1_guess_frame {
        g.caret = Some(rect);
    }
    // 【三十六次修正】查询时间戳：click 黏性的解除要求「本段内新查过」
    //（防止置位帧的上一段旧查询值 near-自吞黏性）。
    // 【行尾检测】caret 右缘距前台窗口右缘 < 56px（≈2-3 个全角字 +
    // 滚动条余量，二者同为屏幕物理像素可直接比）→ 软换行边界将至。
    // 页面视图/分栏等行宽 < 窗口宽的宿主检测不到（不触发，无害）；
    // 误触发时提前上屏的仍是同一置信前缀，语义安全。
    g.line_end = unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            false
        } else {
            let mut wr = RECT::default();
            if GetWindowRect(fg, &mut wr).is_ok() {
                wr.right - rect.right < 56 && rect.right <= wr.right
            } else {
                false
            }
        }
    };
}

/// 空组段接收器。
/// 【终止回调实装 2026-09-11】此前 OnCompositionTerminated 空实现——
/// 宿主单方面终止组段后 g.composition 悬挂死句柄，全靠漂移检测 +
/// SetText 失败自愈兜底。现在回调里 try_lock 清引用（抢不到锁说明
/// 正在 edit session 内持锁——自愈链会处理，不死锁）。
#[implement(ITfCompositionSink)]
struct CompSinkObj {
    shared: SharedRef,
}

impl ITfCompositionSink_Impl for CompSinkObj_Impl {
    fn OnCompositionTerminated(
        &self,
        _ecwrite: u32,
        _pcomposition: Option<&ITfComposition>,
    ) -> Result<()> {
        if let Ok(mut g) = self.shared.try_lock() {
            if g.composition.is_some() {
                trace("OnCompositionTerminated: 宿主终止组段——清悬挂句柄");
                // 【孤儿嫌疑挂标 2026-10-12】杀段时组段文本可能被宿主
                // 留在文档里（孤儿字母）。挂嫌疑标记（被杀文本）——
                // 后续键路的孤儿清理只认它，正常上屏永不清（吞字修）。
                let killed = g.preedit_last.clone();
                if !killed.is_empty() {
                    g.orphan_suspect = Some(killed);
                }
                g.composition = None;
                // 注：Chromium 系宿主在按下候选窗时杀组段+blur 编辑器
                //（caret 消失）——曾试过合成点击焦点自愈，实测反噬
                //（合成点击再触发焦点清理把候选窗藏掉），已按用户拍板
                // 移除：拖动不要求光标存活，用户自己点回，位置由
                // CAND_PINNED 锁定（见 candwin2 0x202 pin 双保险）。
            }
        }
        Ok(())
    }
}

/// 引擎结果 → 组段与候选窗更新。
// 【死代码清扫 2026-10-26 审计】dbg_tid（T4 排查残留，零调用）已删。
pub(crate) fn update_ui(shared: SharedRef, commit: String, state: serde_json::Value) -> Result<()> {
    crate::candidate_ui::publish(&state);
    // 【T8 用户铁律·框内永不画编码 2026-10-07 终局】候选框只画候选，
    // 编码段不画（编码以内联预编辑在宿主文本里，本就有——框内再画
    // 一遍是重复显示）。所有自绘窗渲染点统一用 raw_disp（恒空）；
    // g.last_show 仍存**真 raw**（右键菜单 ipc 的 raw_req 依赖它）。
    // 此前按会话真相画 raw：组词/上屏/调频帧宽度来回变=「编码冒出
    // 来+框挪一下」的全部观感来源。
    // 【反查提示回归修 2026-10-08】T8 把住在编码行里的模式提示
    // 「·〔反查〕/〔命令〕」一并杀掉——提示从不内联（内联的是拼音），
    // 反查态框内无任何指示、裸按 ` 时 cands=0+空行=空窗。例外放行：
    // aux 非空帧 raw_disp=提示串（编码仍不画，不违 T8 本意）。
    let raw_disp = state
        .get("aux")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // 【Shared 同源登记·二十六修】本帧渲染（含 tl_cand_show 写
    // last_show）用的锁登记线程局部——fade/expand tick 的 TL 分支取
    // tl_shared() 与本帧同源，动画数据不再读错实例。
    CUR_UPDATE_SHARED.with(|s| *s.borrow_mut() = Some(shared.clone()));
    // 【函数级终极门 2026-09-12 十三修】小窗打开期间，主线程的
    // update_ui **一律直接返回**——十二修只堵 dispatch 入口，实测
    // 「、」候选窗仍在 VSCode 光标处出现（渲染入口比预想多：timer/
    // poll/焦点路径都可能到达）。update_ui 是唯一渲染入口，函数头
    // 一刀切死最稳。小窗线程不受影响（词框候选/组段照常）。副作用：
    // 主线程的组段操作（commit 冲销等）也被跳过——但小窗期间主文档
    // 本就不该有组段活动（键全被直通门放行），commit 为空即无操作。
    if crate::addword::is_open() && !crate::addword::in_window_thread() {
        trace("update_ui: 主线程·小窗期间——终极门拦截");
        return Ok(());
    }
    // 【六十修·熔断】失活窗口期（切走后到下次 Activate 前）：任何来源
    // 的渲染请求（停顿轮询/上屏暂留帧/迟到引擎应答/焦点回放）一律
    // 早退——trace 实锤：藏窗落地后 171ms 的 raw='' 暂留帧把候选窗
    // 复活成「切输入法残留」。
    if shared.lock().unwrap_or_else(|e| e.into_inner()).ime_dead {
        trace("update_ui: 失活熔断——丢弃渲染（切输入法窗口期）");
        return Ok(());
    }
    // 【E4·游戏内联】游戏宿主：绝不进组段/写会话路径（在 CUAS 文档
    // 上组段=武装主文档吞键，23:42/23:49 两次实锤不可逆，升降级/卸载
    // /HIMC 全救不回）。聊天焦点=注入派渲染（候选推 server 跨进程窗+
    // 上屏 WM_CHAR 投递）；主文档焦点=直接丢弃（聊天外无组段语义，
    // 焦点残留 commit 也不写主文档）。
    if GAME_HOST_MODE.with(|c| c.get()) {
        if GAME_CHAT_OPEN.with(|c| c.get()) {
            game_inline_ui(&shared, &commit, &state);
        }
        return Ok(());
    }
    // 停顿期轮询武装（幂等；进程内一次）+ 记录本次展示签名
    poll_arm(&shared);
    {
        let mut g0 = shared.lock().unwrap_or_else(|e| e.into_inner());
        g0.cand_sig_last = state_sig(&state);
    }
    // 【二十六修·闪帧免二次渲染】闪帧帧（raw 空+候选非空+无 aux）在
    // 下方 op 派生块内的闪帧臂里渲染并装 0.15s 收场钟——尾部渲染
    // lanes（OWNED/常规）的 c.show 是「新内容」级 show，show 头会杀
    // 收场钟（trace 实锤：bu; 后 Op::Commit 落地，尾部 OWNED 分支又
    // show 一次，收场钟被合法击杀，窗口残留到 2 秒宿主资格窗过期）。
    // 置位后尾部两条 cand2 渲染 lanes 跳过。
    // 【选重暂留独立开关 2026-11】闪帧被开关免掉（anim/anim_flash 关）
    // 的选重帧同置位——尾部 show 会把旧候选复燃上屏（残留到停顿轮询
    // 才收），一并跳过：置位语义=「选重帧已处理（渲染或收窗）」。
    let mut flash_frame_rendered = false;
    // 派生要做的组段操作（不持锁调用 run_session——其回调会再拿锁）
    let (op, has_ctx, suppress_win) = {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        // 【皮肤首键】inline 判定依赖皮肤——首键无皮肤时先拉取（原在
        // op 决策之后，会让 inline_preedit=false 的皮肤首键先建组段）。
        let version = state.get("skin_ver").and_then(|v| v.as_u64());
        let schema = state.get("current_schema").and_then(|v| v.as_str());
        let refresh = crate::skin_snapshot::key_skin_refresh_needed(
            g.skin_ver_loaded, version, &g.skin_schema_loaded, schema,
            state.get("schema_changed").and_then(|v| v.as_bool()).unwrap_or(false), false,
        );
        if let Some(version) = version {
            if version != g.skin_ver_last || schema.is_some_and(|s| s != g.last_schema_seen) {
                g.skin_failed_at = None; // 新版本/方案不继承旧失败的冷却。
            }
            g.skin_ver_last = version;
            if let Some(schema) = schema {
                g.last_schema_seen = schema.to_string();
            }
        }
        if refresh {
            g.load_skin_forced();
        } else if g.skin.is_null() {
            g.load_skin();
        }
        let raw = state.get("raw").and_then(|v| v.as_str()).unwrap_or("");
        // 【失焦残留拦截】focus op 异步清 session 的窗口期内，补显
        // timer/轮询拿失焦前的同码 raw 在新焦点重建组段（B2 冒出
        // 残留字母）——300ms 内同码直接忽略；不同码=新输入放行。
        if !raw.is_empty()
            && !g.stale_raw.is_empty()
            && raw == g.stale_raw
            && g.stale_raw_until
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(300))
        {
            return Ok(());
        }
        let mut preedit = state.get("preedit").and_then(|v| v.as_str()).unwrap_or("");
        // 【2026-09-05 接线】皮肤 layout.inline_preedit（设置页「编码内联
        // 到应用」）：false 时编码不进应用文本流（组段不建、preedit 视为
        // 空），编码只在候选窗编码行显示；true（默认/无皮肤）保持原行为。
        let inline_on = g
            .skin
            .pointer("/skin/layout/inline_preedit")
            .or_else(|| g.skin.get("layout").and_then(|l| l.get("inline_preedit")))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if !inline_on {
            preedit = "";
        }
        // 【三十六修·死锁修复 2026-09-20】rank_flash 单点消费：raw 非空
        // 的提前上屏续打帧（CommitAndRepreedit）闪帧被续打候选取代——
        // 就地消费，防旗标滞留到整句 commit 的空帧、用当时的 last_show
        // 把高亮打在与选重无关的候选列表上。放在此单流量点（而非函数
        // 尾部）的原因：本函数 12 个早退出口且部分出口 g 已 drop——尾部
        // 收尾要么 re-lock 同一把 std Mutex（g 存活的出口=同线程重入
        // 自锁，首键卡死宿主实锤），要么 borrowck 不过。raw 空帧的闪帧
        // 消费在下方块内原样保留。
        if !raw.is_empty() {
            let _ = g.rank_flash.take();
        }
        if raw.is_empty() {
            g.skin_stale = true;
            // 断段：下一组段的候选首显重新走 WPS 收敛检测
            g.cand_shown_this_segment = false;
            g.wps_caret_prev = None;
            g.wps_settle_start = None;
            // 【三十六修】断段清抑制链旗标：纯键路径断段（Shift/回车/
            // 退格立即收窗的空帧）此前不清——entered_late 带入下一段
            // 首显被错误免滑；suppress_since 旧时间戳让 starved 熔断
            // 提前放行下段抑制（旧布局锚显示）。
            g.suppress_since = None;
            g.entered_late = false;
            // 【三十九次修正·补】断段主动收窗：上屏后窗残留可见会在
            // 下一格首键采样期遮挡/冒充新 show（旧位残留），立即收。
            // 【单按反查键修复·三十修】aux 提示帧（反查刚进入：raw 空
            // 但 aux="·〔反查〕"）跳过——hide 是 PostMessage 异步，排
            // 在同帧 show 之后被处理会把刚显示的反查提示窗吃掉（用户
            // 实锤「单按一次 ` 没有反查，必须有编码才出来」；探针实锤
            // show 已调、窗不可见）。
            let aux_now = !state
                .get("aux")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .is_empty();
            if !aux_now {
                // 【选重闪帧 2026-10-09】raw 空 + 候选非空 = 引擎选重上屏
                // 带回的闪帧（旧候选+高亮=选中项——引擎 on_rank_key/
                // select_candidate 选重路径专属，普通上屏候选已清）：
                // 先渲染确认帧（高亮胶囊滑到选中项，~240ms 动效），
                // 收场交给 hide_later(150) 短停留定时器；否则照旧收窗。
                // 【动效总开关 2026-10-30】anim=false 时闪帧/暂留一并
                // 免掉（闪帧本质=高亮滑动确认动效）——立即收窗，与
                // 「关闭动效=一切瞬跳」口径一致。anim 由 server 注入
                // 皮肤顶层（candwin2 show 同源读法）。
                // 【选重暂留独立开关 2026-11】闪帧/暂留单独可关：
                // anim_flash=false（anim 仍开）只免选重暂留，其余动效
                // 照常——与 anim 同源注入、同门（anim && anim_flash）。
                let anim_on = g
                    .skin
                    .pointer("/skin/anim")
                    .or_else(|| g.skin.get("anim"))
                    .and_then(|x| x.as_bool())
                    .unwrap_or(true);
                let anim_flash_on = g
                    .skin
                    .pointer("/skin/anim_flash")
                    .or_else(|| g.skin.get("anim_flash"))
                    .and_then(|x| x.as_bool())
                    .unwrap_or(true);
                let flash_ok =
                    anim_on && anim_flash_on && crate::candwin2::system_anim_allowed();
                let flash: Vec<(String, String)> = state
                    .get("candidates")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .map(|c| {
                                (
                                    c.get("text")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("")
                                        .to_string(),
                                    c.get("comment")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("")
                                        .to_string(),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if !flash.is_empty() && flash_ok {
                    let sel_flash =
                        state.get("selected").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                    let skin_f = g.skin.clone();
                    let caret_f = g.caret;
                    if let Some(c) = g.cand2.as_mut() {
                        c.show(&flash, "", &skin_f, caret_f.as_ref(), sel_flash);
                        // 【2026-11-03 M6·token 统一】选重确认总时长从
                        // 230ms（80ms 滑动 + 150ms 暂留）收为 180ms
                        // （fast 80ms 滑动 + slow-fast 100ms 暂留）——高亮
                        // 仍看清移过去，收场更利落；新 show 到来会自动取消
                        // （candwin2 show 头 KillTimer）。
                        c.hide_later(
                            crate::candwin2::MOTION_SLOW_MS
                                .saturating_sub(crate::candwin2::MOTION_FAST_MS),
                        );
                        flash_frame_rendered = true;
                    }
                    // tick 复渲染读 shared.last_show——同步为闪帧（否则
                    // 动效 tick 拿旧组段帧把高亮拽回原位）。
                    // 【流畅度二批 2026-11-07】last_show Arc 化：写点包 Arc
                    g.last_show = Some(std::sync::Arc::new((flash, String::new(), sel_flash)));
                    g.rank_flash = None;
                } else if let Some(idx) = g.rank_flash.take() {
                    // 【选重闪帧·锁路径兜底 2026-10-09】引擎 state 为空
                    //（uru+3=锁+提前上屏）但键是数字且已上屏——用上一显示
                    // 帧的候选列表自建闪帧：高亮滑到第 N 项再暂留收场。
                    // 【动效总开关 2026-10-30】anim=false 免闪帧（同上）；
                    // 【选重暂留独立开关 2026-11】anim_flash 同门。
                    let prior = if flash_ok {
                        g.last_show.clone().filter(|v| !v.0.is_empty())
                    } else {
                        None
                    };
                    // 【流畅度二批 2026-11-07】last_show Arc 化：lc 即 Arc
                    // 本体（filter 经 Deref 访问 .0），候选列表借 lc.0
                    if let Some(lc) = prior {
                        let sel_flash = idx.min(lc.0.len() - 1);
                        let skin_f = g.skin.clone();
                        let caret_f = g.caret;
                        // 【流畅度二批 2026-11-07】组段镜像：show 前刷给窗口
                        //（alive 先取——cand2 可变借用期间不能再借 g）
                        let alive = g.comp_alive();
                        if let Some(c) = g.cand2.as_mut() {
                            c.comp_alive.set(alive);
                            c.show(&lc.0, "", &skin_f, caret_f.as_ref(), sel_flash);
                            c.hide();
                            flash_frame_rendered = true;
                        }
                        g.last_show = Some(std::sync::Arc::new((
                            lc.0.clone(),
                            String::new(),
                            sel_flash,
                        )));
                    } else if let Some(c) = g.cand2.as_mut() {
                        // 选重帧但闪帧被开关免掉：立即收窗 + 尾部渲染
                        // lanes 跳过（防旧候选复燃，见下分支注）。
                        c.hide();
                        flash_frame_rendered = true;
                    }
                } else if !flash.is_empty() {
                    // 【选重暂留独立开关 2026-11】state 带回选重闪帧但
                    // 被开关免掉（总开关 anim 或独立开关 anim_flash）：
                    // 立即收窗，并置位 flash_frame_rendered 跳过尾部渲染
                    // lanes——否则尾部 c.show 会把旧候选重新推上屏（收场
                    // 钟未装、残留到停顿轮询才收=「关了还暂留」的病根；
                    // 二十六修同款防线，此前仅闪帧已渲染时置位）。
                    if let Some(c) = g.cand2.as_mut() {
                        c.hide();
                        flash_frame_rendered = true;
                    }
                } else if let Some(c) = g.cand2.as_mut() {
                    c.hide();
                }
            }
        }
        // raw 变化 → 记时刻（候选延时显示用）
        if raw != g.raw_last {
            g.raw_last = raw.to_string();
            g.raw_changed_at = Some(std::time::Instant::now());
        }
        // 【首帧稳定期（仅异步布局宿主，35ms 精确补显版）】立即显示
        // 会首帧旧行框跳变（撤抑制实测回归）；被动等轮询补显则慢
        // 122ms（138ms 首键延迟的实锤主耗）。折中：抑制 35ms（≈1
        // 帧布局稳定下限）+ 一次性定时器到点主动补显——总延迟
        // ~55ms 且不跳。
        // 【特化删除 2026-11】host_async_layout（跟打器探测器）已删
        // ——首帧 35ms 抑制整体失效（false 短路），标准链保留结构
        // 备将来复用。
        let first_frame_unstable = false
            && !raw.is_empty()
            && raw.len() <= 1
            && g.raw_changed_at
                .is_some_and(|t| t.elapsed().as_millis() < 35);
        // 【实机预览豁免】预览态（state 带 preview_anchor）不走首帧/
        // 延时抑制——锚点即位置无跳变风险，立即显示。
        let is_preview = state.get("preview_anchor").is_some();
        let suppress = !is_preview
            && (first_frame_unstable
                || (g.delay_show_ms > 0
                    && !raw.is_empty()
                    && g.raw_changed_at
                        .is_some_and(|t| (t.elapsed().as_millis() as u32) < g.delay_show_ms)));
        if g.focus_context().is_none() {
            return Ok(());
        }
        // 【T4 修复 2026-10-06·加词框零组段】加词小窗线程的词框是老式
        // EDIT（CUAS 代管）——组段簿记在这种宿主上失准：C&R 重开的组段
        // 范围盖住已上屏文本，后续组段更新/宿主终止把「今天」一遍遍再
        // 提交（真机 trace 实锤：SP#in x → 词框 今天今→今天今天；无键
        // 期再 +今天+字母 x）。该框组合文本本就不可见（legacy EDIT 不显
        // 示组合内文本）——索性零组段：提交直插（Op::Insert），无组段
        // 可漂移/可终止，整类算术 bug 连根拔。候选窗照常走 state 渲染。
        let aw_box = crate::addword::in_window_thread();
        // 【T4 v5 定案 2026-10-07】C&R「提交后重开组段」=通用重复源；
        // 无活段的直插在两种框（EDIT 与 RichEdit，真机分别实锤）都
        // 延迟+逐键重放。统一律：
        // ·推屏帧（有活段）→Op::Commit 只提交不重开；剩余编码尾巴挂
        //   aw_tail，跨泵周期后补建段（RichEdit 内联显码）。
        // ·无段提交帧→挂 aw_pending、段以提交文本出生、定时器跨泵周
        //   期冲刷转正；随后如还有尾巴再隔一周期补建（链式两拍）。
        // ·下键自然 StP/SP（RichEdit 内联显码）。
        let op = if aw_box && !commit.is_empty() {
            if g.composition.is_some() {
                if !preedit.is_empty() {
                    g.aw_tail = Some(preedit.to_string());
                    let aw_h = crate::addword::aw_hwnd();
                    if aw_h != 0 {
                        let _ = unsafe {
                            windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                                windows::Win32::Foundation::HWND(aw_h as *mut _),
                                crate::addword::AW_FLUSH_MSG,
                                None,
                                None,
                            )
                        };
                    }
                }
                Some(Op::Commit(commit.clone()))
            } else {
                g.aw_pending = Some(commit.clone());
                let aw_h = crate::addword::aw_hwnd();
                if aw_h != 0 {
                    let _ = unsafe {
                        windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                            windows::Win32::Foundation::HWND(aw_h as *mut _),
                            crate::addword::AW_FLUSH_MSG,
                            None,
                            None,
                        )
                    };
                }
                Some(Op::StartPreedit(commit.clone()))
            }
        } else if raw.is_empty() && preedit.is_empty() {
            if !commit.is_empty() || g.composition.is_some() {
                Some(Op::Commit(commit.clone()))
            } else if !state
                .get("aux")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .is_empty()
            {
                // 【三十一修·反查提示窗锚】aux 提示帧（反查刚进入）：
                // 查一次 selection 锚——提示窗跟实时光标而非 sticky 旧位
                Some(Op::QueryAnchor)
            } else {
                None
            }
        } else if !commit.is_empty() {
            // 提前上屏：提交前缀 + 继续组句（此前该分支丢失中途上屏文本）
            // 【上屏跟随】懒布局宿主上屏帧 caret 常是旧行框——布置 60ms
            // 重查（见 caret_recheck_due 注释）。锚组段起点宿主不需要：
            // CommitAndRepreet 新组段 StartPreedit 会话自会查首帧锚点。
            // 【三十四修·死代码清理】host_follow_caret() 恒 true（用户
            // 拍板全宿主跟随光标后函数退化），内联删除。
            // 【特化删除 2026-11】跟打器豁免（exe_is_hupo）已删——
            // 全宿主统一武装 60ms 重查。
            g.caret_recheck_due = true;
            arm_caret_recheck_timer();
            Some(Op::CommitAndRepreedit(commit.clone(), preedit.to_string()))
        } else if g.composition.is_none() {
            // 【T4 竞态补防 2026-10-14】aw：自然键建段=回灌链已无意义
            //（尾巴字母已内联进 raw/preedit）——旧尾巴若仍挂起，60ms 后
            // 的补拍会 StartPreedit 出第二个段落在活段后面=多一份字母。
            // 快打 jafmjafm 真机实锤：今天jafmj（多 j）；现场用户快打
            // 放大到 ja×3 回放。挂起即弃，自然键接管。
            if aw_box {
                g.aw_tail = None;
                g.aw_pending = None;
            }
            Some(Op::StartPreedit(preedit.to_string()))
        } else {
            // 【T4 竞态补防 2026-10-14】aw：pending 转正前段已被自然键
            // 继续输入（出生文本+新键）——Op::Commit 是整段 SetText 替换
            //，拿旧 pending 提交会把长出来的字母裁掉。旧文本作废，段内
            // 容交给自然 SP，用户下一提交键整段上屏。
            if aw_box {
                g.aw_pending = None;
            }
            Some(Op::SetPreedit(preedit.to_string()))
        };
        (op, true, suppress)
    };
    let _ = has_ctx;
    // 组段（锁已释放；DoEditSession 内部自行加锁）
    if let Some(op) = op {
        trace("run_session begin");
        // 授权被拒不中断：引擎态照常缓存 + 候选窗照常更新（应用持锁的瞬态窗口期，
        // 下一键会重试补齐组段），否则整条 UI 链被跳过加剧失步
        let r = run_session(&shared, op, None);
        trace("run_session end");
        if r.is_err() {
            trace("run_session err（组段编辑未落地，继续 UI 更新）");
        }
        // 【T4 收尾 2026-10-07】加词框：整词上屏帧（raw/preedit 双空）
        // 引擎还回尾候选（真机 b2「如果」后 cands=3），主窗路径靠组段
        // 收尾钩子藏窗、TL 路径没钩子——补：提交即藏。
        let raw_v = state.get("raw").and_then(|v| v.as_str()).unwrap_or("");
        let pre_v = state.get("preedit").and_then(|v| v.as_str()).unwrap_or("");
        if crate::addword::in_window_thread() && raw_v.is_empty() && pre_v.is_empty() {
            tl_cand_hide();
        }
        // 【词框实时编码 2026-10-07】EDIT 回退模式：编码尾巴显示在词行
        // 标签（框内不显组段文本=CUAS F1 定律）。RichEdit 模式框内内联
        // 显示，标签不重复。
        if crate::addword::in_window_thread() && !crate::addword::aw_rich() {
            crate::addword::aw_live_code(raw_v);
        }
    }

    // 缓存引擎态（TestKeyDown 预判 + 失焦冲销）+ 语言栏中英态同步
    {
        let mut g2 = shared.lock().unwrap_or_else(|e| e.into_inner());
        let zh = state
            .get("chinese")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if g2.chinese != zh {
            g2.chinese = zh;
            // 语言栏「中/A」：Shift 切换也走这里回填图标/文字
            crate::langbar::set_mode(zh);
            note_mode_applied();
        }
        g2.composing = !state
            .get("raw")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .is_empty();
        // 【反查退格 2026-09-11】aux 态（反查/命令已进入、无组段）标记：
        // TestDown 据此声明吞退格（退出模式而非漏给宿主删前字）。
        // 引擎 state 每帧刷新；退出模式/上屏后 aux 空 → false。
        g2.aux_active = !state
            .get("aux")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .is_empty();
        g2.preedit_last = state
            .get("preedit")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
    }

    // 候选窗（v2 优先，初始化失败回退 v1）
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    let show_code = state
        .get("show_code")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let raw_state = state
        .get("raw")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let aux = state
        .get("aux")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // 【2026-09-05 内联去重】inline_preedit 开启且编码已内联在应用组段里
    // 时，候选框不再重复显示编码行。
    // 【2026-09-06 反查内联跟随】反查模式 aux 非空不再豁免：内联开着时
    // 拼音同样内嵌在应用组段（g2.preedit=raw），候选框只留〔反查〕提示
    // 不重复拼音；内联关着时候选框承担编码显示，仍拼「〔反查〕 ni」。
    let inline_on = g
        .skin
        .pointer("/skin/layout/inline_preedit")
        .or_else(|| g.skin.get("layout").and_then(|l| l.get("inline_preedit")))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let inline_dup = inline_on && !raw_state.is_empty();
    let show_code = show_code && !inline_dup;
    // 编码行内容：显示编码→raw；关闭时仅在反查等辅助提示下保留一行。
    // 【2026-09-05 反查提示】aux 非空（反查）且 raw 非空时拼成
    // 「〔反查〕 ni」——全程提示当前在反查态（此前进入后提示即消失，
    // 编码行只剩拼音，用户看不出自己在反查）。样式=当前皮肤编码行。
    // 【2026-09-06 内联跟随】内联开（拼音已在应用组段）→ 候选框只留
    // aux 提示不拼 raw；内联关 → 维持拼合显示。
    let raw = if !aux.is_empty() && !raw_state.is_empty() {
        if inline_on {
            aux.clone()
        } else {
            format!("{aux} {raw_state}")
        }
    } else if show_code {
        raw_state.clone()
    } else {
        aux.clone()
    };
    let cands: Vec<(String, String)> = state
        .get("candidates")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .map(|c| {
                    (
                        c.get("text")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                        c.get("comment")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let sel = state.get("selected").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    // 【同码差异高亮门控 2026-10-28】整句方案候选来自模型解码，
    // 「完全同码」前提不成立 → 关闭差异高亮（判据与首显滑动门控
    // 同源：current_schema 含「整句」；sentence_active 无模型包恒
    // false 不可用）。【开关 2026-10-29】叠加配置开关 candidates.
    // diff_hl（默认关，设置页「输入与候选」→同码异字高亮）。
    crate::candwin2::set_diff_hl(
        state.get("diff_hl").and_then(|v| v.as_bool()).unwrap_or(false)
            && !state
                .get("current_schema")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .contains("整句"),
    );
    // 反查/命令模式刚进入（编码空、候选空）时，aux 作首行提示立即显示
    let raw = if raw.is_empty() && cands.is_empty() && !aux.is_empty() {
        aux.clone()
    } else {
        raw
    };
    // 【内联关闭回归修 2026-10-11 用户反馈】T8 头部把 raw_disp 钉死成
    // aux-only（编码只活在宿主预编辑里）——但 inline_preedit=false
    //（设置页「编码内联到应用」关）时 tsf 侧 preedit 恒空、宿主里没有
    // 编码，候选框编码行是唯一展示位。上方 raw（L5257 段）本就带完整
    // 内联/show_code 语义（内联关 → raw_state 拼合），此处按内联状态
    // 放行给 show 链：内联开=照旧 T8 的 aux-only，内联关=富 raw。
    // candwin2::show 咽喉层同款判定双保险（皮肤同源读法）。
    let raw_disp = if !inline_on { raw.clone() } else { raw_disp };
    trace(&format!(
        "cands={} raw='{}' cand2={} dead={}",
        cands.len(),
        raw,
        g.cand2.is_some(),
        g.cand2_dead
    ));
    // 【词框候选内嵌 2026-09-12 九修】八修在此 return 分流——跳过了
    // 后半段组段 preedit 更新（词框无组段文本、选字无处上屏），用户
    // 实测「候选都没了」。九修：不 return，只把**渲染调用点**换成
    // 标题栏（show_cands），组段更新（SetPreedit）照常走。

    // 【性能】皮肤拉取只在「无皮肤（首键）」时走按键路径——首次必须
    // 拉否则无皮肤可渲染。此后 2.5s 过期拉取全部挪到 poll_tick 的
    // 断段分支（raw 空）：改皮肤在下一组段生效，键路径零管道往返
    //（「响应速度变慢」的修复——过期拉取曾在每键路径上同步等管道）。
    // 新 server 的每键 skin_ver 已在编辑会话前核对；版本/方案未变时
    // 首显免一次 BG 往返。老 server 没该字段仍保留500ms首显复查。
    if g.skin.is_null() {
        g.load_skin();
    } else if state.get("skin_ver").and_then(|v| v.as_u64()).is_none()
        && !g.cand_shown_this_segment
        && !cands.is_empty()
        && g.skin_loaded_at.elapsed() > std::time::Duration::from_millis(500)
    {
        g.load_skin_forced();
    }
    if cands.is_empty() && raw.is_empty() {
        // 【空帧收 TL·十九修】词框选字/删空后的空帧走这里（深度回归
        // 实测选 2 后候选滞留——此处 hide 无 TL 分流）。cand_ui_active
        // 的小窗线程不会真（词框渲染不走 UIElement），不早退。
        if crate::addword::in_window_thread() {
            tl_cand_hide();
            drop(g);
            return Ok(());
        }
        // 【Shift 上屏立即收窗 2026-09-16】fire 分支带 commit 时置位：
        // hide_now（真隐藏清 hold 清动效）而非 hide（1s hold+退场缩
        // 放）——「Shift 切英文上屏时候选要立马消失，不要动效」。
        let now_hide = g.shift_now_hide;
        g.shift_now_hide = false;
        if let Some(c) = g.cand2.as_mut() {
            if now_hide {
                c.hide_now();
            } else {
                c.hide();
            }
        }
        if g.cand_ui_active {
            drop(g);
            ui_element_hide(&shared);
            return Ok(());
        }
    } else if suppress_win {
        trace("分支: suppress（35ms 补显）");
        // 候选延时窗口内：快速输入防闪烁，先不显示。
        // 置补显标记 + 【精确一次性定时器】35ms 后主动补显（不等
        // 110ms 轮询周期——「首键候选慢半拍」的 122ms 主耗曾在此；
        // 立即显示又会首帧旧行框跳变，35ms≈1 帧布局稳定下限）。
        g.suppress_pending = true;
        arm_first_frame_timer();
        if let Some(c) = g.cand2.as_mut() {
            c.hide_suppress();
        }
        // 【小窗线程不进 OWNED 2026-09-12 十六修】自动复现决定性证据：
        // 词框 d 时 cand2=false → 本分支在小窗线程 new_owned 主文档窗
        // 并渲染「、」=残留窗——渲染点分流（TL）盖不到这分支内部。
        // 小窗线程的词框渲染由下方渲染点 tl_cand_show 负责。
    } else if (host_is_packaged() || focus_is_uwp_shell())
        && !g.cand2_dead
        && !crate::addword::in_window_thread()
        && !flash_frame_rendered
    {
        trace("OWNED分支: 进入");
        // 【打包宿主 2026-09-11 三次尝试·ULW owned 窗】DComp 直通窗在
        // 沙盒里 D3D 初始化卡死（二次实测），本轮改用 owned 分层窗 +
        // 软件呈现（WARP D3D + D2D 离屏 + GDI UpdateLayeredWindow——
        // weasel 同思路），new_owned 内设备初始化已线程化（2.5s 超时
        // 守护，卡死只卡孤儿线程）。失败/超时/被 cloak → 下方 caret-
        // follow server 代画兜底（位置也跟光标）。
        if g.cand2.is_none() && g.cand2_busy {
            for _ in 0..25 {
                drop(g);
                std::thread::sleep(std::time::Duration::from_millis(2));
                g = shared.lock().unwrap_or_else(|e| e.into_inner());
                if g.cand2.is_some() || !g.cand2_busy {
                    break;
                }
            }
        }
        if g.cand2.is_none() {
            // 【死锁修复 2026-09-11】focus_view_hwnd() 内部要拿同一把
            // Shared 锁——持锁调用=同线程 Mutex 重入=TSF 线程卡死
            //（前两轮「OWNED 进入后无下文」的真凶，与 D3D/沙盒无关）。
            // 先放锁取 owner，再重新拿锁并复查（期间他人可能已建窗）。
            drop(g);
            let owner = focus_view_hwnd();
            g = shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.cand2.is_none() {
                match CandidateWindowV2::new_owned(
                    owner.map(|h| windows::Win32::Foundation::HWND(h as *mut _)),
                ) {
                    Some(v2) => g.cand2 = Some(v2),
                    None => g.cand2_dead = true,
                }
                trace(&format!(
                    "cand2(owned-ulw) init ok={} owner={:#x} dead={}",
                    g.cand2.is_some(),
                    owner.unwrap_or(0),
                    g.cand2_dead
                ));
                diag_note(&format!(
                    "cand2(owned-ulw) init ok={} owner={:#x} dead={}",
                    g.cand2.is_some(),
                    owner.unwrap_or(0),
                    g.cand2_dead
                ));
            }
        }
        if g.cand2_dead {
            // owned 窗建不出（WARP 失败/超时等）→ server 代画兜底
            //（位置同链跟光标）。
            let caret_pos = g
                .caret
                .map(|r| (r.left, r.bottom + 4))
                .or_else(|| gui_caret_fallback().map(|r| (r.left, r.bottom + 4)));
            // 【二十九修·删角落框 2026-09-18】SearchHost 锚点链偶发全灭
            //（段切换瞬间），v1.6.1 的 (12,12) 兜底=屏幕左上角幻影候选框
            //（用户实锤「偶尔出来一个候选框」）。锚缺失时跳过本帧不推
            //——下一帧锚即回（跟随语义已验证），不画比画错好。
            if host_is_searchhost() && caret_pos.is_none() {
                drop(g);
                trace("SearchHost 锚缺失 → 跳过本帧（不推左上角兜底）");
                return Ok(());
            }
            let (x, y) = if host_is_searchhost() {
                caret_pos.unwrap_or((12, 12))
            } else {
                caret_pos.unwrap_or((100, 100))
            };
            let raw_c = raw.clone();
            drop(g);
            diag_note("打包宿主 owned(ULW) 建窗失败 → server 代画");
            ui_element_show(&shared, &cands, &raw_c, sel, x, y);
            shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .suppress_pending = false;
            return Ok(());
        }
        // ↓ 与常规宿主同一条显示路径（共用锚点链/抑制逻辑/show）
        let skin = g.skin.clone();
        let mut first_show_unit = None;
        let preview_anchor = state.get("preview_anchor").cloned();
        // 【七十二修·虎魄光标跟随】七十一修补2 曾对虎魄跳过 gui 兜底
        //（Qt 光标线旧值污染）——七十二修后虎魄锚恒=GUITHREADINFO 插
        // 入符每帧实查（query_caret 直查），本链恢复统一兜底（与
        // query_caret 同源，无交替）。
        let caret = preview_anchor
            .as_ref()
            .and_then(|a| {
                let x = a.get("x").and_then(|v| v.as_i64())? as i32;
                let y = a.get("y").and_then(|v| v.as_i64())? as i32;
                Some(RECT {
                    left: x,
                    top: y,
                    right: x,
                    bottom: y,
                })
            })
            .or(g.caret)
            .or_else(gui_caret_fallback)
            // 【owned 锚点 2026-09-11】打包宿主 GetTextExt 常态失败、
            // XAML 自绘光标无系统插入符 → 退 owner 窗矩形：候选窗贴
            // 宿主输入窗下缘（开始菜单=搜索框正下方）。
            .or_else(|| {
                g.cand2.as_ref().and_then(|c| {
                    let o = c.owner_hwnd();
                    if o == 0 {
                        return None;
                    }
                    let mut r = RECT::default();
                    let _ = unsafe {
                        GetWindowRect(windows::Win32::Foundation::HWND(o as *mut _), &mut r)
                    };
                    if r.right > r.left && r.bottom > r.top {
                        Some(r)
                    } else {
                        None
                    }
                })
            });
        let is_preview = preview_anchor.is_some();
        let sh = host_is_searchhost();
        let cloaked_dead = g
            .cand2
            .as_ref()
            .map(|c| c.cloaked_streak >= if sh { 1 } else { 3 })
            .unwrap_or(false);
        if cloaked_dead {
            if let Some(mut c) = g.cand2.take() {
                c.hide_now();
            }
            g.cand2_dead = true;
            let (x, y) = if sh {
                // 【二十九修·删角落框 2026-09-18】原「定稿固定左上角
                // (12,12)」——用户实锤「打字时屏幕左上角偶尔冒候选框」：
                // 本分支是 SearchHost 每段首个可见帧，(12,12) 后下一帧
                // 才跳回搜索框=肉眼可见的角落闪框。本分支的 caret 链
                //（组段锚→系统插入符→owner 窗矩形）在此早已算好——
                // 用真实锚；全灭才跳帧不画（下一帧锚回来即恢复）。
                match caret.map(|r| (r.left, r.bottom + 4)) {
                    Some(p) => p,
                    None => {
                        drop(g);
                        trace("SearchHost cloak 兜底帧锚缺失 → 跳过");
                        return Ok(());
                    }
                }
            } else {
                caret.map(|r| (r.left, r.bottom + 4)).unwrap_or((100, 100))
            };
            let raw_c = raw.clone();
            drop(g);
            diag_note("cw2 owned 仍被 cloaked → server 代画兜底");
            ui_element_show(&shared, &cands, &raw_c, sel, x, y);
            shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .suppress_pending = false;
            return Ok(());
        }
        // SearchHost 豁免 caret 抑制（同常规分支语义）；显示。抑制判据
        // 用「算完兜底链的 caret」——owned 锚点在身就不抑制（防
        // caret=None 死循环，反查首帧同款教训）。
        // 【三十四修·死块删除】pinned_now 取 CAND_PINNED 后 `let _ =`
        // 丢弃（零消费）已删。
        let suppress_caret = caret.is_none() && !is_preview && !sh;
        if suppress_caret {
            if crate::addword::in_window_thread() {
                tl_cand_hide();
            } else if let Some(c) = g.cand2.as_mut() {
                c.hide_suppress();
            }
            g.suppress_pending = true;
            arm_first_frame_timer();
            return Ok(());
        }
        let content_empty = cands.is_empty() && raw.is_empty();
        if !content_empty {
            // 【小窗专属候选窗·十修】小窗线程用自己的 cw2 实例（独立
            // D2D 设备）——跨线程绘制损坏根治，且是正常独立候选窗
            // （标题栏方案用户否决）。
            // 【弹窗同帧防残留·十五修】函数头终极门检查时小窗还没开
            //（Op::Commit 在渲染前执行）——开窗后此处照画旧候选=残留
            // 窗挂屏（自动复现实锤）。渲染点再验一次。
            if crate::addword::in_window_thread() {
                tl_cand_show(&cands, &raw_disp, &skin, caret.as_ref(), sel);
            } else if crate::addword::is_open() {
                // 小窗刚开：主线程跳过渲染（旧候选不上屏）
            } else {
                // 【二十九修 2026-09-18】owned 车道补首显注入：打包宿主
                // （商店版记事本/开始菜单/UWP 应用）的候选窗走本车道渲
                // 染，而首显滑动注入只装在常规车道——这些宿主的首显滑
                // 动永不臂（用户实锤「记事本/UWP/开始菜单没有入场划动
                // 效果」，notepad 探针 trace 里连一行『首显注入』都没
                // 有，show 直落）。unit 链砍掉锚高档：本车道兜底锚=宿
                // 主窗矩形（不是光标），高度没有每键宽语义，×0.41 会得
                // 到荒谬大值；est 全灭时直接字号 em（全角近似，随字号
                // 缩放/滚轮放大跟随）。注入帧的 raw 新鲜度随宿主帧序漂
                // 移（同常规车道四修教训），只注 unit，起点由 show() 从
                // 目标位反推。
                // 【三十三修回退 2026-09-19】owned 车道与常规车道同口径
                // 回退：行程基准回到半角键宽（est ×1、行高 0.41、em×0.5）；
                // 入场快滑节奏保留。
                let fseg_own = !g.cand_shown_this_segment && !is_preview;
                if fseg_own {
                    let unit = if g.caret_est_unit_w > 0.5 {
                        g.caret_est_unit_w
                    } else if g.caret_est_line_h > 0 {
                        g.caret_est_line_h as f32 * 0.41
                    } else {
                        crate::candwin2::layout_f(&skin, "font_point", 16.0)
                            * 96.0
                            / 72.0
                            * 0.5
                    };
                    if trace_on() {
                        trace(&format!(
                            "首显注入(owned): unit={unit:.1} raw='{}' cands={}",
                            raw,
                            cands.len()
                        ));
                    }
                    if unit > 0.5 {
                        first_show_unit = Some(unit as f64);
                    }
                }
                // 【流畅度二批 2026-11-07】组段镜像：show 前刷给窗口
                //（alive 须先取——cand2 可变借用期间不能再借 g）
                let alive = g.comp_alive();
                if let Some(c) = g.cand2.as_mut() {
                    c.comp_alive.set(alive);
                    c.show_with_first_unit(&cands, &raw_disp, &skin, caret.as_ref(), sel, first_show_unit,
                    );
                }
            }
            // 【流畅度二批 2026-11-07】last_show Arc 化：写点包 Arc
            g.last_show = Some(std::sync::Arc::new((cands.clone(), raw.clone(), sel)));
        } else if crate::addword::in_window_thread() {
            // 【选词收窗·十八修】词框选字/删空后候选应收起（与主文档
            // 行为对齐——深度回归实测选 2 后候选窗滞留）
            tl_cand_hide();
        }
        g.cand_shown_this_segment = true;
        g.suppress_pending = false;
    } else if g.cand_ui_active {
        // server 代画续帧：位置与首帧同链（SearchHost 也跟系统插入符）。
        let caret_pos = g
            .caret
            .map(|r| (r.left, r.bottom + 4))
            .or_else(|| gui_caret_fallback().map(|r| (r.left, r.bottom + 4)));
        // 【二十九修·删角落框】同上：SearchHost 锚偶发全灭的瞬间帧
        //（段切换等）不推 (12,12)——server 窗保持上一位置，下一帧锚
        // 回来即恢复跟随。角落幻影框的最后一个源头。
        if host_is_searchhost() && caret_pos.is_none() {
            drop(g);
            trace("SearchHost 续帧锚缺失 → 跳过本帧");
            return Ok(());
        }
        let (x, y) = if host_is_searchhost() {
            caret_pos.unwrap_or((12, 12))
        } else {
            caret_pos.unwrap_or((100, 100))
        };
        let raw_c = raw.clone();
        drop(g);
        ui_element_show(&shared, &cands, &raw_c, sel, x, y);
        shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .suppress_pending = false;
    } else if !g.cand2_dead && !flash_frame_rendered {
        // 【二十六修·闪帧免二次渲染】闪帧帧已在本头渲染（收场钟在身），
        // 本常规 lane 的 c.show 会杀钟 → 跳过（窗口由 0.15s 收场钟收）。
        // 【动效窗口让渡】动效/展开 tick 持有 cand2 锁外渲染中——窗口
        // 存在只是暂时不在槽里：短等放回后复用，严禁此刻新建第二窗
        //（双窗同屏=延伸区重叠+阴影残留）
        if g.cand2.is_none() && g.cand2_busy {
            for _ in 0..25 {
                drop(g);
                std::thread::sleep(std::time::Duration::from_millis(2));
                g = shared.lock().unwrap_or_else(|e| e.into_inner());
                if g.cand2.is_some() || !g.cand2_busy {
                    break;
                }
            }
        }
        if g.cand2.is_none() && !crate::addword::in_window_thread() {
            match CandidateWindowV2::new() {
                Some(v2) => g.cand2 = Some(v2),
                None => g.cand2_dead = true,
            }
            diag_note(&format!(
                "cand2 init ok={} dead={}",
                g.cand2.is_some(),
                g.cand2_dead
            ));
        }
        let skin = g.skin.clone();
        // 【实机预览锚点 2026-09-08】设置页预览（server state 带
        // preview_anchor=设置窗中心）时候选窗弹在那里，不用陈旧
        // 光标——预览不依赖真实 caret（可能 None 或屏幕任意处）。
        let preview_anchor = state.get("preview_anchor").cloned();
        // 【首键锚源 2026-09-12 二十九次修正】WPS 实锤（表格/文档同病）：
        // 组段刚建立时 GetTextExt 返回**旧行框**（布局异步未更新）——
        // 收敛放宽后首键立即显示 → 首键定位在旧位置。每段首显
        //（cand_shown_this_segment=false）时优先系统插入符
        //（GUITHREADINFO hCaret，即时准确——Qt 系宿主真插入符），
        // 无系统插入符的宿主（Chromium 等）回退组段锚不受影响；
        // 首显后 sticky 建立即回组段锚链（后续帧滑动自愈到位）。
        let first_show_of_seg = !g.cand_shown_this_segment;
        // 【三十八次修正】表格编辑框锚（EXCEL6）：每帧查——查询值
        //（GetTextExt）落在编辑框外=上一格旧值（WPS 换格后布局滞后
        // 一格，用户实锤「格1准格2/3不准」）→ 用编辑框位；框内=真值
        // 正常跟随。首键瞬间编辑框可能未建（ed6=None 走原等待链），
        // 35ms 补显时框已建即显示。
        let ed6 = excel6_anchor();
        // 【三十七修·活插入符单查复用 2026-10-21】首显锚链与表格信任
        // 判定（cell_trusted/excel_suspect）共用一次 GUITHREADINFO 查询。
        // 保高修复（gui_caret_fallback）后：真插入符（行高>2）通过、
        // 退化点值出局——下方 filter 曾恒假（旧 gui_caret_fallback 把
        // 一切矩形归一成 0 高点，活插入符整链失效=Excel/WPS 表格首键
        // 错位的根因之一），现语义回归二十九修原意：点矩形让位查询锚、
        // 真插入符优先。
        let trainer_host = host_is_trainer();
        // 【七十六修 2026-11-14·训练器锚护栏】查询前把线程锁进物理坐标上下文，
        // 免得 unaware 帧把 2×2 宿主读成虚拟化坐标（详细机理见 PhysDpiGuard）。
        let _phys_guard = if trainer_host {
            if trace_on() {
                trace(&format!("qc: TRAINER 锚护栏 ctx={} → pmv2", dpi_ctx_tag()));
            }
            Some(PhysDpiGuard::new())
        } else {
            None
        };
        // 【七十四修 2026-11-14·训练器 2px 插入符放行】训练器的隐藏
        // 2×2 宿主没有 RichEdit 行盒，GUITHREADINFO 给出的插入符通常
        // 只有 2px 高；旧 filter 把它当退化点矩形丢掉，训练器实际
        // 一直回落到 GetTextExt 的 3px 锚（归一成 8px 行高）。125%
        // 下该锚与真实行盒不同坐标空间，候选因此被稳定锁放大成跳。
        // 训练器宿主改用 2px 活插入符（物理屏幕坐标），其它宿主保持
        // “点矩形让位查询锚”的原语义。
        let live_caret = gui_caret_fallback().filter(|r| r.bottom - r.top > 2 || trainer_host);
        // 【七十五修 2026-11-14·训练器锚=隐藏宿主窗】
        // 125% 实测候选在 y≈250 与 y≈318 两处交替（差一行），比例约
        // 1/1.25：一帧是逻辑锚、一帧是物理锚。训练器的隐藏 IME 宿主
        // 本身就是 2×2 窗口，且每帧被主程序放到 caret_target 上——
        // 直接取「焦点子窗的屏幕矩形」即可得到唯一、物理、无插值的
        // 锚，彻底绕开 GUITHREADINFO/GetTextExt 两源。100% 下等价。
        let trainer_focus = if trainer_host {
            unsafe {
                let mut gi = GUITHREADINFO {
                    cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                    ..Default::default()
                };
                if GetGUIThreadInfo(0, &mut gi).is_ok() && !gi.hwndFocus.0.is_null() {
                    let mut fr = RECT::default();
                    if GetWindowRect(gi.hwndFocus, &mut fr).is_ok()
                        && fr.right > fr.left
                        && fr.bottom > fr.top
                    {
                        Some(fr)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        } else {
            None
        };
        if trainer_host && trace_on() {
            trace(&format!(
                "qc: TRAINER 锚源 ctx={} focus={} live={} g={}",
                dpi_ctx_tag(),
                rect_tag(trainer_focus),
                rect_tag(live_caret),
                rect_tag(g.caret)
            ));
        }
        // 【七十六修·训练器锚缓存生效点】焦点宿主窗取到就刷新缓存；取不到时
        // 用上一帧真值（≤1.5s）而不是其它来源——125% 下 getwindowrect 的
        // 逻辑/物理两套坐标一旦混用就是整行 68px 跳。
        let trainer_cached = if trainer_host {
            let mut slot = LAST_TRAINER_ANCHOR.lock().ok();
            if let Some(fr) = trainer_focus {
                if let Some(s) = slot.as_deref_mut() {
                    *s = Some((fr, std::time::Instant::now()));
                }
                None
            } else {
                slot.as_deref_mut()
                    .and_then(|s| *s)
                    .filter(|(_, at)| at.elapsed() < std::time::Duration::from_millis(1500))
                    .map(|(r, _)| r)
            }
        } else {
            None
        };
        // 【七十三修 2026-11-14·训练器锚单源】
        // 跟打器在 125%+ 缩放下候选窗乱跳：此前的“单源”修法让 trainer
        // 段内走 g.caret（隐藏 2×2 宿主的 GetTextExt），而 125% 下该查询
        // 矩形与 GUITHREADINFO 插入符不在同一坐标空间，逐帧差异被候选窗
        // 的 y 稳定锁放大成隔帧跳。训练器宿主改为**全程优先系统插入符**
        //（GUITHREADINFO + ClientToScreen，物理屏幕坐标），并且不吃
        // preview_anchor（那是主窗口预览态的推测点）。其它宿主保持原链。
        let caret = (if trainer_host {
            // 125%：训练器优先系统插入符（GUITHREADINFO，物理坐标）。
            // 活插入符偶发缺失，此时回退查询锚；但隐藏 2×2 宿主的
            // GetTextExt 在非 100% 下是逻辑坐标（125% 实测 250 vs 物理
            // 318），直接混用会被候选窗放大成逐键上下跳。回退时按宿主
            // DPI 归一到物理坐标，保证与 live_caret 同一坐标空间。
            let g_phys = g.caret.map(|r| {
                let fg = unsafe { GetForegroundWindow() };
                let sc = unsafe {
                    windows::Win32::UI::HiDpi::GetDpiForWindow(fg).max(96) as f32 / 96.0
                };
                if sc > 1.01 {
                    RECT {
                        left: (r.left as f32 * sc).round() as i32,
                        top: (r.top as f32 * sc).round() as i32,
                        right: (r.right as f32 * sc).round() as i32,
                        bottom: (r.bottom as f32 * sc).round() as i32,
                    }
                } else {
                    r
                }
            });
            trainer_focus.or(trainer_cached).or(live_caret).or(g_phys)
        } else {
            preview_anchor
                .as_ref()
                .and_then(|a| {
                    let x = a.get("x").and_then(|v| v.as_i64())? as i32;
                    let y = a.get("y").and_then(|v| v.as_i64())? as i32;
                    Some(RECT {
                        left: x,
                        top: y,
                        right: x,
                        bottom: y,
                    })
                })
                .or_else(|| {
                    // 【五十修→七十二修·光标单源】五十修曾禁虎魄走系统插
                    // 入符（当时锚=selection 行底，插入符行内，切换=「往上
                    // 面移」）。七十二修定稿：虎魄锚恒=GUITHREADINFO 插入符
                    //（光标跟随），first_show 与段内同源无切换。
                    // 【二十九修 2026-09-18】gui 插入符退化挡路修复：焦点
                    // 切换后首键 GUITHREADINFO 常给点矩形（右=左+2、上下
                    // 相等，无行高语义，AB 探针+trace 实锤 (111,436,113,
                    // 436)）——它 Some() 挡住 g.caret（GetTextExt 整行框）
                    // →首显锚错位→~140ms 后真锚到达再滑正=「切窗首键动
                    // 效卡」多版本根因。点矩形视为无值让位查询锚；有效
                    // 插入符（WPS/Qt 真光标线）行为不变仍优先。
                    if first_show_of_seg {
                        live_caret.or(g.caret)
                    } else {
                        g.caret
                    }
                })
        })
        // 无查询值（首键瞬间）→ 编辑框位兜底（框=真实被点格）
        .or(ed6);
        // 框外旧值过滤：编辑态的查询值必然落在编辑框附近——框外远值
        //（>30px）是上一格滞留 → 钉到编辑框左（首键输入位）。
        let caret = match (&caret, &ed6) {
            (Some(c), Some(e))
                if c.left < e.left - 30
                    || c.left > e.right + 30
                    || c.top < e.top - 30
                    || c.bottom > e.bottom + 40 =>
            {
                Some(RECT {
                    left: e.left + 4,
                    top: e.top,
                    right: e.left + 4,
                    bottom: e.bottom,
                })
            }
            _ => caret,
        };
        // 【反查首帧锚点 2026-09-11】无组段帧 caret 恒 None——退
        // 系统插入符（GUITHREADINFO hCaret）：反查提示窗直接落在
        // 真实输入位置，打出首字母后组段锚点接管（位置滑动过渡）。
        // 【特化删除 2026-11】虎魄 qie 直通分支已删——统一兜底。
        let caret = caret.or_else(gui_caret_fallback);
        // 【四十三修·整框垃圾锚拦截 2026-09-22】Excel 实测（探针+trace
        // 实锤）：首显又快又准（+4ms、锚=所点格窄框），~195ms 后一帧
        // 喂进 (750,531,2334,553)——1584px 宽的公式栏编辑条整框（Excel
        // 把组段上下文短暂指到公式栏），候选窗追其右缘 x=2334 逃逸
        // （「每个单元首键候选位置都不对」的真相：不是首键慢/偏，是
        // 随后被垃圾宽锚拉走）。表格宿主（excel/wps 系）锚宽 >400px
        // 一律视为垃圾（真实插入符/组段框/EXCEL6 框均 ≤~250px）→ 本
        // 帧弃值钉原位，等下一帧真值。非表格宿主不动（长句 inline
        // 组段框可合法超宽）。
        let caret = if (host_is_wps() || host_is_excel())
            && caret.is_some_and(|c| c.right - c.left > 400)
        {
            if trace_on() {
                trace("锚宽>400 表格宿主整框垃圾锚 → 拦截");
            }
            None
        } else {
            caret
        };
        let is_preview = preview_anchor.is_some();
        // 【三十四修·段间键宽自校准】单 CJK 字上屏后，下一组段首锚点与
        // 上段窗口 sticky 落点（内容锚点系，同系可作差）的差=真实全角
        // 字宽，半之即半角键宽——直接校准 est unit，修 WPS/QQ 兜底
        // 0.41×行高的系统性低估（实测 WPS 4.3 vs 真实 7、QQ 6 vs 11，
        // 首显滑行程同步变短=「虎娘更快」的观感来源）。首次采纳、其后
        // 0.5/0.5 平滑；同行(|dy|≤12)且前进量合理(4..=200px)才采纳；
        // 一次性消费（点击/换行/跨窗的无效配对直接弃用）。
        if g.seg_key_index == 1 && g.commit_cjk1 && g.caret.is_some() {
            g.commit_cjk1 = false;
            let c = g.caret.unwrap();
            if let Some((sx, sy)) = g.cand2.as_ref().and_then(|cc| cc.sticky_xy()) {
                let dx = c.left - sx;
                let dy = (c.top - sy).abs();
                if dy <= 12 && (4..=200).contains(&dx) {
                    let sample = dx as f32 / 2.0;
                    let old = g.caret_est_unit_w;
                    g.caret_est_unit_w = if old <= 0.5 {
                        sample
                    } else {
                        (old * 0.5 + sample * 0.5).clamp(2.0, 120.0)
                    };
                    // 【QQ 首键滞后·进程级记忆】见 EST_UNIT_MEM 注释。
                    est_unit_mem_update(g.caret_est_unit_w);
                    if trace_on() {
                        trace(&format!(
                            "段间键宽校准: dx={dx} sample={sample:.2} unit {old:.2}→{:.2}",
                            g.caret_est_unit_w
                        ));
                    }
                } else if trace_on() {
                    trace(&format!("段间键宽配对弃用: dx={dx} dy={dy}"));
                }
            }
        }
        // DComp 直通窗在 SearchHost（开始菜单搜索）里被 DWM 整体
        // cloaked（显示中但不可见，实测 cloak=2 逐帧持续）；v1 混合窗
        // 同被隐身，自绘路线在该宿主是死路 → 切 server 代画（左上角）。
        // 【其他宿主（含 UWP 如 Store）】建窗首帧 cloak=2 是瞬态
        // （vis=0 未 Show，实测 Store 首帧即切 → 候选跑左上角被用户
        // 否决）：streak>=3 才认「真·持续隐身」，且降级为 server 代画
        // 【跟光标】（观感=正常候选窗），位置不跑左上角。
        let sh = host_is_searchhost();
        let cloaked_dead = g
            .cand2
            .as_ref()
            .map(|c| c.cloaked_streak >= if sh { 1 } else { 3 })
            .unwrap_or(false);
        if cloaked_dead {
            if let Some(mut c) = g.cand2.take() {
                c.hide_now();
            }
            // 不预置 cand_ui_active——由 ui_element_show 先问宿主
            // （BeginUIElement）再定通道，否则首轮直接落入 server 分支
            g.cand2_dead = true;
            let (x, y) = if sh {
                // 【二十九修·删角落框】同 owned 分支：用真实锚链，缺失跳帧
                //（原「定稿固定左上角」=用户实锤的偶发角落框源头）。
                match caret.map(|r| (r.left, r.bottom + 4)) {
                    Some(p) => p,
                    None => {
                        drop(g);
                        trace("SearchHost cloak 死亡帧锚缺失 → 跳过");
                        return Ok(());
                    }
                }
            } else {
                caret.map(|r| (r.left, r.bottom + 4)).unwrap_or((100, 100))
            };
            let raw_c = raw.clone();
            drop(g);
            diag_note(if sh {
                "cw2 连续 cloaked → 切换双通道候选（跟光标）"
            } else {
                "cw2 持续 cloaked（非开始菜单）→ server 跟光标代画"
            });
            ui_element_show(&shared, &cands, &raw_c, sel, x, y);
            shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .suppress_pending = false;
            return Ok(());
        }
        // 【首帧锚点缺失抑制 2026-09-06】WPS 类宿主组段首帧 GetTextExt
        // 未就绪（caret=None，布局异步）——此前 anchor 缺失时 show 退
        // 「焦点窗口内左下」错位显示（用户实测：首键候选跳位，第二帧
        // 才跳回光标处）。改为本帧不显示 + 35ms 精确补显 timer 重查
        // 锚点后就位——首键慢一拍（35ms≈1 帧）但位置直接正确不跳。
        // SearchHost 豁免：其 GetTextExt 常态失败，焦点窗定位候选是
        // 刚需；用户固定（pinned）时无视锚点，不抑制。
        let pinned_now = crate::candwin2::CAND_PINNED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        // 【WPS caret 收敛 2026-09-07】固定 35ms 补显不够 WPS 表格布局
        // 稳定：首键帧抑制了，但第二键（raw=2）不再命中 wps_first_key，
        // 直接以陈旧 caret 显示 → 依旧跳。改为按「组段首显」管理：WPS
        // 族组段候选窗首次显示前做插入点收敛检测——每 35ms 重查一轮，
        // 连续两轮 GetTextExt rect 相同（布局已稳）才首显；300ms 上限
        // 兜底强制显示（防极端慢布局永不显示）。首显后正常跟随。
        // 【三十七修·Excel 纳入 2026-10-21】settle 门扩到 excel.exe：
        // 换格首键无活插入符时不再旧锚直显（详见 host_is_excel 注）。
        let wps_settle =
            (host_is_wps() || host_is_excel()) && !g.cand_shown_this_segment;
        // 【二十六/二十七次修正·抑制全面放宽】WPS 单打快打实锤：每键
        // 断段→cand_shown_this_segment 复位→WPS 收敛检测（连续两轮锚
        // 相同才显示，≥70ms）→空格 90ms 先到→从未显示（用户「打得快
        // 候选不出来」）。放宽覆盖两个分支：锚为空、WPS 收敛——只要
        // 窗有历史位置（sticky）就先按旧位即时显示，35/60ms 锚自愈
        // 修正。无历史位置（真首显）仍走原抑制/收敛（防首键跳位）。
        // 【三十一次修正·sticky 近锚 2026-09-12】用户实锤「首键定位
        // 不对，表格和文档都是」+ 指路「之前加了延时的修法」：点击/
        // 换行后立刻打字，WPS 懒布局未稳，首查锚=旧位置——sticky 即
        // 时显示把候选钉在旧位（错位来源）。豁免收窄：仅当本轮锚与
        // sticky 一致（±24px，单打快打光标未动）才即时显示；锚跳开
        // （用户点了新位置）恢复 35ms 收敛等待——布局稳后显示新锚。
        let any_has_prev = g.cand2.as_ref().is_some_and(|c| c.has_sticky());
        let sticky_near = g.cand2.as_ref().is_some_and(|c| {
            c.sticky_near(
                caret.map(|rc| rc.left).unwrap_or(i32::MIN),
                caret.map(|rc| rc.bottom + 4).unwrap_or(i32::MIN),
            )
        });
        // 【三十三次修正·首键陈旧锚 2026-09-12】纯键盘录入实锤（verify45/46）：
        // 打字前光标真实位 (1516,381)（像素扫描竖线），首键窗却显示在
        // (1114,242)——WPS 文档刚打开后 ~200ms 内 GetTextExt 持续返回
        // 旧布局值（上次会话光标位）；上屏一次后才刷新。
        // 【分段判定】进程首段（候选窗从未显示过=无 sticky）：固定等
        // 200ms（WPS 文档刚打开的旧布局持续期，verify45/46 实测 150-
        // 200ms）后用当时查询值显示——期间 35ms×N 重查不断刷新锚，
        // 200ms 后的值必为布局刷新后的真值；打字推进（每键 +11px）
        // 不会误触发（「远离>50px」判据已废弃——光标不动的打字场景
        // 永不满足，单打 4 键全不可见实锤）。首段头几键（<200ms）宁
        // 可不显示——显示真值比显示旧值重要（用户「定位不对」主诉）。
        // 后续段（有 sticky）：35ms 重查一轮即显示（快打链）。
        // 28 次死锁（est/raw 抖动永不相等）在后续段由 prev.is_some()
        // 判据消除；首段由固定 200ms 计时消除。
        let first_seg_ever = !any_has_prev;
        // 【四十次修正·表格每格首段同文档首段 2026-09-12 用户拍板】
        // 表格会话（本会话见过 EXCEL6 编辑框）的每个新段首显都走
        // 文档首段同款「固定 200ms 等待」：换格后 GetTextExt 旧值期
        // 不显示（宁缺勿错），200ms 后布局就绪用真值显示（框外过滤
        // 兜底）。用户实测「格1准格2/3不准」的根因即换格旧值立即放
        // 行（sticky_near 豁免 + 补显早于布局刷新）。表格段同时不吃
        // sticky_near 豁免（豁免=立即放行，旧值必错）。
        let cell_seg = g.ed6_prev.is_some();
        // 【三十七修·表格活锚即显 2026-10-21】固定 200ms「宁慢勿错」
        //（四十修）在快打场景=表格会话每段必等 200ms：同格连打空格
        // 90ms 先到=候选从未显示（用户实锤「打得快候选不出来」「首
        // 编码候选出来很慢很慢」）。真值源其实早就在：格编辑器一旦
        // 建立，GUITHREADINFO 插入符即在新格内（WPS/Qt 真光标线，二
        // 十九修实证；Excel 格编辑器同理）——不必等 GetTextExt 布局
        // 收敛（150-200ms）。信任判定（live_trusted）：活插入符存在
        // 且（无 EXCEL6 框 或 插入符落在框±容差内）。表格段（cell_
        // trusted）与文档首/伪首段共用：
        //   · 同格连打（编辑器常驻）→ 帧 1 即显（0ms，原先 200ms）；
        //   · 换格首键（编辑器 ~35ms 建立）→ 补显帧即显（~35ms）；
        //   · 无活插入符的帧维持原 200ms 等待（宁慢勿错语义保留给
        //     病理帧），120/500ms 熔断不变。
        let live_trusted = live_caret.is_some_and(|rc| match &ed6 {
            Some(e) => {
                rc.left >= e.left - 40
                    && rc.left <= e.right + 40
                    && rc.top >= e.top - 40
                    && rc.bottom <= e.bottom + 60
            }
            None => true,
        });
        // 【四十三修·框内锚即信 2026-09-22】WPS 表格实锤（et2-fast 探针+
        // trace）：单元格编辑器（Qt 自绘光标）**没有系统插入符**——
        // live_trusted 恒假，cell 分支唯一出口=200ms 死线（实测 270/
        // 301/270ms，+62ms 起 4 帧锚点已正确稳定仍被压）。换信任源：
        // GetTextExt 查询锚落在**当前 EXCEL6 框内**＝报的就是本格
        //（换格旧值滞留必在框外——三十八修框外过滤同款几何判据反
        // 用；ed6 滞后拍时锚在框外→不信，保守不出错）。锚框内即放
        // 行：换格首键 ~62-110ms 出窗（等一拍布局，位置直接正确），
        // 同格连打编辑器常驻锚即时在框内 → 帧 1 即显。
        let anchor_in_cell = g.caret.is_some_and(|c| match &ed6 {
            Some(e) => {
                c.left >= e.left - 40
                    && c.left <= e.right + 40
                    && c.top >= e.top - 40
                    && c.bottom <= e.bottom + 60
            }
            None => false,
        });
        let cell_trusted = cell_seg && (live_trusted || anchor_in_cell);
        // 【首段等待分流 2026-10-09 八】200ms 线当年为 et 表格慢布局
        // 定（表格换格布局 150ms+ 才就绪）。文字文档布局 35-70ms 就绪
        // ——非表格首段 200ms 全等满=焦点切换首键实测 262-361ms 的主
        // 因。分流：表格段保留 200（宁慢勿错），文字首段 100ms（已盖
        // 住 2 轮 35ms 补显重查 + Qt 36ms 布局）；错位防线不变——
        // caret.is_some() 门未就绪依然不显示。
        let (wps_stable, wps_deadline) = if first_seg_ever || cell_seg {
            // 【三十修·伪首段分流】切焦回来 sticky 被三十三修清掉→first_seg_ever
            // 真假难辨——进程已显示过（cand_shown_in_proc）=切焦伪首段，锚在
            // 即显（wait 0，记事本同语义）；真首段（进程第一次）保留 100ms
            // 旧布局防御；表格段维持 200ms（用户拍板宁慢勿错）。
            let wait_ms = if cell_seg {
                200
            } else if g.cand_shown_in_proc {
                0
            } else {
                100
            };
            (
                // 【三十七修·活锚短路等待】活插入符可信（见 live_trusted
                // 注）——不必陪 GetTextExt 布局走完 100/200ms 等待线。
                (g.wps_settle_start
                    .is_some_and(|t| t.elapsed() > std::time::Duration::from_millis(wait_ms))
                    && g.caret.is_some())
                    || live_trusted,
                // 【三十修·熔断解绑】原 500ms 熔断也要求 caret.is_some()——
                // GetTextExt 持续失败=永不显示。熔断只看时间，锚尽力。
                g.wps_settle_start
                    .is_some_and(|t| t.elapsed() > std::time::Duration::from_millis(500)),
            )
        } else {
            (
                g.wps_caret_prev.is_some(),
                g.wps_settle_start
                    .is_some_and(|t| t.elapsed() > std::time::Duration::from_millis(120))
                    && g.caret.is_some(),
            )
        };
        // 【反查首帧修复 2026-09-11】无组段帧（反查/命令模式刚进入：仅
        // aux 提示行、编码空、应用文本流无内容）豁免 caret 抑制链——
        // query_caret 需要组段，这类帧 caret 恒 None，抑制+35ms 补显
        // 重查永远查不出（死循环），实测 WPS/Typora 里按 ` 后反查窗
        // 口不出现，打出第一个字母才有。等待无意义：直接显示，锚点
        // 用旧 caret（上一段落点）→ 无则系统插入符（GUITHREADINFO）
        // → 再无则 candwin2 焦点窗兜底。
        let compless = g.composition.is_none();
        // 【三十九次修正·勘误回退】换格压制链（ed6_new_cell/cell_wait）
        // 由四十次修正的「表格每段同文档首段 200ms 等待」接管。此处
        // 仅保留 ed6_prev 更新（cell_seg 判定「会话见过编辑框」依赖）。
        if ed6.is_some() {
            g.ed6_prev = ed6;
        }
        // 【三十修·锚到即显】no_anchor 判链尾锚（含有效系统插入符）而非
        // 仅 GetTextExt：WPS/Qt 宿主帧 1 查询锚常败但插入符线就在真位
        // ——原判据无视它 → 35ms 抑制重查 → 首键 70ms+ 才见窗（用户
        // 实锤「首键出候选慢」的残留）。链尾有锚=立即显示。
        let no_anchor = caret.is_none() && !any_has_prev && ed6.is_none();
        // 【四十次修正·定稿】删 ed6 豁免：EXCEL6 与 GetTextExt 同样
        // 滞后一拍（上格编辑框残留、窗口移动晚于 TSF 组段——probe+
        // trace 同轮实锤：格1 帧 ed6=上轮格3 残留框、查询值=旧格）。
        // 表格每段首显固定 200ms 等待（同文档首段），框外过滤在到点
        // 后兜底拦旧布局值。
        // 【三十一修·活锚即显 2026-09-18】切焦首段首键的三重结构性延迟：
        // ①焦点重置清 sticky → sticky_near 豁免永不可达；②wps_stable 的
        // settle 计时器只在抑制帧武装 → 首帧 settle_start 恒 None → 即使
        // wait_ms=0 也必吃一轮 35ms 补显钟；③抑制过的首显又被 entered_late
        // 剥掉入场滑 = 「首键又慢又没动效」。而首键锚源本就是活值（seg=1
        // selection 优先，宿主实时给插入点；切焦场景光标未动，即便懒布局
        // 返回旧值也≈真值），等 35ms 后显示用的还是同一个 g.caret——纯延
        // 迟零收益。处理：伪首段（进程已显示过=切焦回来）+ 非表格段 +
        // TSF 活锚在 → 首帧即显，入场滑照播（与连打段 sticky_near 豁免同
        // 语义）。真首段（进程第一段，WPS 文档刚打开旧布局期 100ms 防御）
        // 与表格段（200ms 宁慢勿错，用户拍板）维持原等待。
        // 【三十七修·Excel 首键锚疑 2026-10-21】Excel 换格首键帧编辑
        // 器未建（键事件先于窗口创建）→ 无活插入符，g.caret 常是整
        // 框/上一格旧值（too_wide 注实测 1584px 整框）。「活锚即显」
        //（fresh_anchor）与 sticky_near 豁免对 Excel 表格首显=旧值直
        // 显（用户实锤「不在附近但很流畅」的根因）。无活插入符的
        // Excel 首显帧一律走等待链：35ms 补显轮到编辑器+插入符即显
        //（~35ms，位置直接正确），120/500ms 熔断兜底不变；有活插入
        // 符时锚链首选它，各豁免照常放行（流畅不变）。
        let excel_suspect = host_is_excel() && first_show_of_seg && live_caret.is_none();
        let fresh_anchor = !cell_seg
            && g.cand_shown_in_proc
            && g.caret.is_some()
            && !excel_suspect;
        let wps_wait = wps_settle
            && !(wps_stable || wps_deadline)
            && !cell_trusted
            && !((any_has_prev && !cell_seg) && sticky_near && !excel_suspect)
            && !fresh_anchor;
        // 【三十修·无锚熔断】no_anchor 抑制同样只看时间（500ms 后放行，
        // 锚链尽力显示）——原链无时间上限，GetTextExt 永败宿主=永不显示。
        let starved = g
            .suppress_since
            .is_some_and(|t| t.elapsed() > std::time::Duration::from_millis(500));
        let suppress = !compless
            && (no_anchor || wps_wait)
            && !starved
            && !pinned_now
            && !host_is_searchhost()
            && !is_preview; // 实机预览：锚点即位置，不走 caret 抑制链
        if suppress {
            if g.suppress_since.is_none() {
                g.suppress_since = Some(std::time::Instant::now());
            }
            g.entered_late = true; // 【三十修】迟到首显：显示帧免入场滑
            if let Some(c) = g.cand2.as_mut() {
                c.hide_suppress();
            }
            g.wps_caret_prev = g.caret;
            if g.wps_settle_start.is_none() {
                g.wps_settle_start = Some(std::time::Instant::now());
            }
            g.suppress_pending = true;
            arm_first_frame_timer();
            return Ok(());
        }
        // 【退场淡出修复 2026-09-11】空帧到此不再下落 show：此前直落
        // 2186 用空数据再 show 一次并把 last_show 覆盖成空——渐隐
        // tick 复渲染空内容=无东西可淡，「退出无动画」的根因。
        let content_empty = cands.is_empty() && raw.is_empty();
        // 【虎娘对齐·首显滑动 2026-09-18】非整句组段首显：注入编码左端
        // x（=首键前光标位：锚 left − raw 键数×每键宽），show() 据此臂
        // 一次「编码左端→光标右」的位置滑动（虎娘单字模式实测观感，探
        // 针数据见 E:\DSH-KF\虎娘\单字模式候选窗轨迹实测.md——窗口首现
        // 于编码左端，~100ms 滑到编码右端；逐键跟随原本就有，此处只补
        // 首显那一滑）。每键宽=est 校准值（无基线=不注入，该段稳退瞬
        // 显）；整句由 skin.sentence_active 门控（server 注入，跟方案
        // 走）；小窗线程（加词/加权弹窗候选）与设置页预览不滑。
        let mut first_show_unit = None;
        // 【三十修·迟到免滑】抑制等待过的首显不注入每键宽=不臂入场滑
        //（等待即入场，迟到再滑=拖尾卡感）。
        if first_show_of_seg && !g.entered_late && !is_preview && !crate::addword::in_window_thread() {
            // 【首显滑动 2026-09-18 三修】每键宽兜底链：est 校准值 →
            // est 行高×0.41 → 锚矩形高×0.41（新进程首段 est 全零时，
            // 细光标宿主的 caret 高=真实行高，直接可用——否则进程
            // 起来后第一段永远不滑，用户实测「怎么没效果」同源）。
            // 【二十九修 2026-09-18】最终档=皮肤字号 em：UWP/开始菜单
            // 宿主 est 链全灭且 caret 矩形退化为 0 高，前三档全灭→
            // 这些宿主永远不滑（用户 10h 实测报告）。距离是近似值，
            // 但动效恒在且随字号缩放/滚轮放大自动跟随。
            // 【三十三修回退 2026-09-19 用户实测】全角行程在多数宿主
            // 过头（Typora 起点偏远），回退半角键宽基准；candwin2 侧
            // 的入场快滑节奏（4.0 系数/100ms 上限）保留——行程回小后
            // 落定更快。
            let anchor_h = caret
                .as_ref()
                .map(|r| (r.bottom - r.top) as f32)
                .unwrap_or(0.0);
            let unit = if g.caret_est_unit_w > 0.5 {
                g.caret_est_unit_w
            } else if g.caret_est_line_h > 0 {
                g.caret_est_line_h as f32 * 0.41
            } else if anchor_h > 4.0 {
                anchor_h * 0.41
            } else {
                crate::candwin2::layout_f(&skin, "font_point", 16.0) * 96.0 / 72.0 * 0.5
            };
            // 【首显滑动 2026-09-18 四修】不再注入 from_x——注入帧的
            // raw/caret 新鲜度随宿主帧序漂移（实测探针宿主首显帧
            // raw=''+键前 caret → from_x 落死区永不臂；别的宿主帧序
            // 更不同）。改为只注入每键宽，起点由 show() 内从目标位
            // 反推：fx = tx − 编码长×unit——时序无关，恒有意义。
            if trace_on() {
                trace(&format!(
                    "首显注入: fseg={} prev={} unit={unit:.1} raw='{}' cands={}",
                    first_show_of_seg,
                    is_preview,
                    raw,
                    cands.len()
                ));
            }
            if unit > 0.5 {
                first_show_unit = Some(unit as f64);
            }
        }
        if !content_empty {
            // 【流畅度二批 2026-11-07】组段镜像：show 前刷给窗口
            //（TL 窗实例在线程局部——由 fade/expand TL tick 的取窗块刷新）
            let alive = g.comp_alive();
            if crate::addword::in_window_thread() {
                tl_cand_show(&cands, &raw_disp, &skin, caret.as_ref(), sel);
            } else if crate::addword::is_open() {
                // 【十五修】小窗开着：主线程跳过（残留窗防线二）
            } else {
                match g.cand2.as_mut() {
                    Some(c) => {
                        c.comp_alive.set(alive);
                        c.show_with_first_unit(&cands, &raw_disp, &skin, caret.as_ref(), sel, first_show_unit,
                        )
                    }
                    None => {}
                }
            }
        }
        // 【滚轮缩放候选框】缓存渲染参数：WM_MOUSEWHEEL 改字号后
        // 免键事件立即重绘（空帧保留旧值供退场渐隐复渲染）
        if !content_empty {
            // 【流畅度二批 2026-11-07】last_show Arc 化：写点包 Arc
            g.last_show = Some(std::sync::Arc::new((cands.clone(), raw.clone(), sel)));
        }
        // 显示完成：清除首帧抑制补显标记
        g.cand_shown_this_segment = true;
        // 【三十修】进程级显示过旗（伪首段分流）+ 抑制熔断/迟到标记复位
        g.cand_shown_in_proc = true;
        g.suppress_since = None;
        g.entered_late = false;
        g.wps_caret_prev = None;
        g.wps_settle_start = None;
        g.suppress_pending = false;
    } else {
        // 沉浸式锁定态（自绘窗 cloaked）但 UIElement 通道未激活
        // （Deactivate→再 Activate 的状态漂移）：SearchHost 直接
        // server 代画自愈；其他宿主复位 dead 下一帧重建自绘
        // 【三十六修·死锁修复 2026-09-20】此处曾加 rank_flash 尾部
        // 收尾（shared.lock()）——g 存活时同线程 re-lock 自锁，首键
        // 卡死宿主。消费已上移到 op 派生块单流量点（见 rank_flash
        // 单点消费注释），本函数尾部不再做任何锁操作。
        if host_is_searchhost() {
            // 【二十九修·删角落框】原硬编码 (12,12)=用户实锤的偶发左上
            // 角候选框（Deactivate/Activate 漂移时机触发、滞留到下次收
            // 窗）。改锚点链，缺失跳帧不画。
            let pos = g
                .caret
                .map(|r| (r.left, r.bottom + 4))
                .or_else(|| gui_caret_fallback().map(|r| (r.left, r.bottom + 4)));
            match pos {
                Some((x, y)) => {
                    let raw_c = raw.clone();
                    drop(g);
                    diag_note("cand2_dead 漂移自愈 → server 代画（跟锚）");
                    ui_element_show(&shared, &cands, &raw_c, sel, x, y);
                }
                None => {
                    drop(g);
                    trace("漂移自愈帧锚缺失 → 跳过");
                }
            }
        } else {
            g.cand2_dead = false;
        }
        return Ok(());
    }
    // 【三十六修·死锁修复 2026-09-20】此处曾是 rank_flash 尾部收尾
    //（shared.lock()）——部分到达路径 g 仍存活=同线程 re-lock 自锁
    //（首键卡死宿主实锤），部分路径 g 已 drop=borrowck 不过。消费已
    // 上移到 op 派生块单流量点，本函数尾部不再做任何锁操作。
    Ok(())
}

/// 申请编辑会话。ctx=Some 显式目标（失焦冲销=旧文档）；None=当前焦点。
/// 授权旗标：首选 TF_ES_SYNC|TF_ES_READWRITE(0x6)——按键汇内 msctf 同步受理并
/// 授带写锁的 cookie（IME 规范路径）。此前首选 0xA(ASYNCDONTCARE)：重启后实测
/// 被按异步排队，Chromium 异步会话只授只读锁 → StartComposition 0x80040201
/// （TS_E_SYNCHRONOUS）打字不上屏、无组段无锚点。0x6 在非按键场景被拒
/// （0x80040209）时再退 0xA 纯异步（读态操作/冲销尽力而为）。
/// 【T4 v5】加词窗回灌（定时器触发，跨泵周期后）：
/// 第一拍：无段提交的 pending 在活段上转正；若还有尾巴 → 发第二拍。
/// 第二拍（aw_flush_tail）：补建尾巴段（推屏帧的剩余编码，内联显示）。
pub fn aw_flush_pending() {
    let Some(shared) = tl_shared() else { return };
    let (text, has_tail) = {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        (g.aw_pending.take(), g.aw_tail.is_some())
    };
    if let Some(t) = text {
        let _ = run_session(&shared, Op::Commit(t), None);
        // 尾候选藏窗（同上屏帧收尾，见 update_ui T4 收尾注释）
        tl_cand_hide();
    }
    if has_tail {
        // 链式第二拍：提交转正后再隔一周期建尾巴段（避免同会话内
        // 提交+建段踩 C&R 同款雷）。
        let aw_h = crate::addword::aw_hwnd();
        if aw_h != 0 {
            let _ = unsafe {
                windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                    windows::Win32::Foundation::HWND(aw_h as *mut _),
                    crate::addword::AW_TAIL_MSG,
                    None,
                    None,
                )
            };
        }
    }
}

/// 【T4 v5】第二拍：补建尾巴段（推屏帧的剩余编码——RichEdit 内联）。
pub fn aw_flush_tail() {
    let Some(shared) = tl_shared() else { return };
    let tail = {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        // 【T4 竞态补防 2026-10-14】段已活=自然键抢跑了回灌（快打键间隔
        // <60ms 时必发生），尾巴字母早已内联——再补建就是第二个段=多
        // 一份字母（今天jafmj 实锤）。弃拍。
        if g.composition.is_some() {
            g.aw_tail = None;
            return;
        }
        g.aw_tail.take()
    };
    if let Some(x) = tail {
        let _ = run_session(&shared, Op::StartPreedit(x), None);
    }
}

/// 【T4 v3】窗毁清 pending/tail（防跨窗残留）。
pub fn aw_clear_pending() {
    if let Some(shared) = tl_shared() {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.aw_pending = None;
        g.aw_tail = None;
    }
}

fn run_session(shared: &SharedRef, op: Op, ctx: Option<ITfContext>) -> Result<()> {
    let (target, client_id, epoch) = {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        let target = match ctx {
            Some(c) => c,
            None => g
                .key_context()
                .ok_or_else(|| Error::from(HRESULT(-2147467259)))?,
        };
        // 【线程局部 2026-09-12】tid 优先本线程（小窗线程会话用本线程 id）。
        (
            target,
            {
                let t = thread_tid();
                if t != 0 { t } else { g.client_id }
            },
            g.focus_epoch,
        )
    };
    // 结果槽：同步档回调内联执行，受理返回时槽已填——把真实执行
    // 结果上抛（旧实现受理=成功的假阳性，见 struct 注记）；异步档
    // 无法同步等待（回调要本线程泵消息），如实按「已排队」返回。
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let session: ITfEditSession = EditSession {
        shared: shared.clone(),
        op,
        ctx_override: Some(target.clone()),
        epoch,
        result_slot: Some(slot.clone()),
        born: std::time::Instant::now(),
    }
    .into();
    unsafe {
        let mut granted = None;
        for flags in [0x6u32, 0xA] {
            match target.RequestEditSession(
                client_id,
                &session,
                TF_CONTEXT_EDIT_CONTEXT_FLAGS(flags),
            ) {
                Ok(h) => {
                    trace(&format!(
                        "session grant = 0x{:08X} (flags={flags})",
                        h.0 as u32
                    ));
                    granted = Some((h, flags));
                    break;
                }
                Err(e) => {
                    trace(&format!(
                        "session denied flags={flags} err=0x{:08X}",
                        e.code().0 as u32
                    ));
                }
            }
        }
        let Some((_, flags)) = granted else {
            return Err(Error::from(HRESULT(-2147467259)));
        };
        if flags == 0x6 {
            // 同步档：读回调真实结果
            if let Ok(s) = slot.lock() {
                if let Some(ok) = *s {
                    if !ok {
                        return Err(Error::from(HRESULT(-2147467259)));
                    }
                }
            }
        } else {
            trace("run_session: 异步档已排队（结果不可同步等待）");
        }
    }
    Ok(())
}

/// 焦点回调专用：只请求同步档 edit session，被拒即失败（不排队异步）。
/// 异步 session 的回调需要宿主 UI 线程泵消息，Chromium 系应用在焦点
/// 切换期持内部锁 → 排队即死锁（VSCode 点击候选框冻结事故）。
fn run_session_sync_only(shared: &SharedRef, op: Op, ctx: ITfContext) -> Result<()> {    let (client_id, epoch) = {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        // 【线程局部 2026-09-12】tid 优先本线程（小窗线程的编辑会话
        // 必须用本线程 client id——进程级的属于主线程）。
        (
            {
                let t = thread_tid();
                if t != 0 { t } else { g.client_id }
            },
            g.focus_epoch,
        )
    };
    let session: ITfEditSession = EditSession {
        shared: shared.clone(),
        op,
        ctx_override: Some(ctx.clone()),
        epoch,
        result_slot: None,
        born: std::time::Instant::now(),
    }
    .into();
    unsafe {
        match ctx.RequestEditSession(client_id, &session, TF_CONTEXT_EDIT_CONTEXT_FLAGS(0x6)) {
            Ok(h) => {
                // 【TS_S_ASYNC=排队 2026-10-12】Chromium 系（VSCode 菜单
                // 模态期）对同步请求也会回 TS_S_ASYNC(0x40300)——受理
                // 即排队、回调延后到宿主自便=过期会话时间炸弹（闪退实
                // 锤）。恢复类会话一律当拒处理（重试逻辑接手），执行期
                // 陈旧闸兜底已排队的。
                if h.0 as u32 == 0x00040300 {
                    trace("sync_only: 受理被偷换成 TS_S_ASYNC（已排队）→ 按拒处理");
                    return Err(Error::from(HRESULT(0x00040300u32 as i32)));
                }
                trace("focus-commit: 同步档受理");
                Ok(())
            }
            Err(e) => {
                trace(&format!(
                    "focus-commit: 同步被拒 0x{:08X}，放弃提交",
                    e.code().0 as u32
                ));
                Err(e)
            }
        }
    }
}

/// 【Esc 撤回光标范围 2026-11】当前焦点是否「有光标（可编辑）」：
/// 空态 Esc 撤回预判的第二道门（首道=引擎 esc_undo_ready：开关开
/// 且上屏历史非空）。用户规格：焦点无光标（非编辑焦点，如按钮/
/// 列表/桌面）→ 空态 Esc 不吞 = 正常 Esc 功能；有光标且有可撤
/// 内容 → 撤回；有光标无可撤内容 → 透传（引擎侧 did=false 已有）。
///
/// 实现：GetSelection 探测（编辑会话内，selection_range 失败=
/// TF_E_NOSELECTION 类 = 无光标）。结果缓存 esc_caret_ok，焦点切
/// 换（OnSetFocus 代际 +1 处）失效重探。键路径同步档（0x6）探测
/// 已验证安全（QueryAnchor/delete_back 同款）；探测只在 esc_undo
/// 就绪且缓存缺失时空态 Esc 键上发生一次，非每键。
fn esc_caret_available(shared: &SharedRef) -> bool {
    // 快路径：缓存命中直接用（有/无都缓存——非编辑焦点连按 Esc 不
    // 重复探测）。
    {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ok) = g.esc_caret_ok {
            return ok;
        }
    }
    // 无焦点上下文 = 无光标（非编辑焦点通常连 ITfContext 都没有）
    let Some(ctx) = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .focus_context()
    else {
        return false;
    };
    // 同步档探测：受理即回调内联执行（DoEditSession 写 esc_caret_ok）
    let _ = run_session(shared, Op::QueryCaret, Some(ctx));
    shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .esc_caret_ok
        .unwrap_or(false)
}

/// 【游戏/非编辑焦点直通 2026-10-05】当前焦点是否可编辑（有光标）。
/// 与 Esc 撤回（esc_caret_available）共用同一探测与缓存
///（esc_caret_ok：GetSelection，焦点代际失效；Op::QueryCaret 键路径
/// 同步档已验证安全），仅兜底方向相反：
/// - 会话被拒/异常（探测后 esc_caret_ok 仍 None）→ 按可编辑处理
///   （=现行为：键照旧预吞，绝不漏裸字母进真实编辑框），不缓存，
///   下一键可再试（同步档被拒是快速错误返回，无排队冻结面）；
/// - 无焦点上下文 → 非编辑（组段本就建不起来，吞键只会蒸发）。
/// 背景：LOL（全屏 DirectX+ACE）类宿主「信任 TestDown 吞键结果、
/// 不回发 KeyDown」——空闲态预吞字母=键蒸发，技能键全灭。非编辑
/// 焦点（游戏/按钮/列表/桌面/RDP 画布）一律直通。安全性不变量：
/// 凡今天能组段上屏的宿主，首键建组段走的同一 selection_range 必过
/// → 探测必过；探测过不去的地方=今天也打不出字的地方（同款蒸发），
/// 修的是本来就不工作的面，不碰正常打字路径。
fn caret_editable(shared: &SharedRef) -> bool {
    // 快路径：Esc 探测已跑过（同焦点代际）直接复用。
    {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ok) = g.esc_caret_ok {
            return ok;
        }
    }
    // 无焦点上下文 = 无光标（非编辑焦点通常连 ITfContext 都没有）。
    let Some(ctx) = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .focus_context()
    else {
        return false;
    };
    // 同步档探测：受理即回调内联执行（DoEditSession 写 esc_caret_ok）。
    let _ = run_session(shared, Op::QueryCaret, Some(ctx));
    match shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .esc_caret_ok
    {
        Some(ok) => ok,
        // 探测会话被拒：保守按可编辑（=现行为），不缓存下一键再试。
        None => true,
    }
}

/// 【2026-11 软判定补挂·证据】与 caret_editable 同一探测，但**失败方向相反**：
/// 只认"确实拿到可编辑光标"（fail-closed）。软判定的进程（像游戏/游戏输入栈）
/// 要被虎符接手，必须有正面证据——探测被拒/无光标一律当没证据、继续惰性。
fn caret_evidence(shared: &SharedRef) -> bool {
    let ctx = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .focus_context();
    let Some(ctx) = ctx else {
        return false;
    };
    let _ = run_session(shared, Op::QueryCaret, Some(ctx));
    matches!(
        shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .esc_caret_ok,
        Some(true)
    )
}

/// 【2026-11-02 P1】延迟挂载补挂（OnSetFocus / poll_tick 共用）。
/// Activate 时无文档焦点 → 只设 DEFER_ADVISE；宿主有焦点却不发焦点事件
///（或事件被吞）时 OnSetFocus 永不到来 ⇒ 该进程永久不挂 sink。poll 每
/// 500ms 用本函数复查 TSM 焦点并补挂；判据与 OnSetFocus 完全一致：
/// 硬画像复检 + 软判定 caret_evidence(fail-closed)。from_poll=true 时
/// 失败静默（成功才 trace），避免 110ms 轮询刷日志。
fn try_advise_deferred(shared: &SharedRef, from_poll: bool) -> bool {
    if SINK_ADVISED.with(|c| c.get()) || !DEFER_ADVISE.with(|c| c.get()) {
        return false;
    }
    let soft = DEFER_SOFT.with(|c| c.get());
    // 【第三道保险】硬画像复检：全屏窗口再次出现/反作弊/名单命中 → 不补挂。
    if game_hard_veto() {
        if !from_poll {
            crate::tsf::trace("focus: 延迟补挂被硬画像/全屏保险拦下（保持惰性）");
        }
        return false;
    }
    let Some(tm) = thread_tm() else {
        return false;
    };
    // poll 路径必须看到 TSM 文档焦点才补挂；OnSetFocus 已由调用方确认焦点出现。
    if from_poll && unsafe { tm.GetFocus() }.is_err() {
        return false;
    }
    // 软判定的进程（游戏输入栈）只有拿到"真可编辑"正面证据才允许接手。
    if soft && !caret_evidence(shared) {
        if !from_poll {
            crate::tsf::trace("focus: 软判定无编辑证据 → 保持惰性（等下次焦点）");
        }
        return false;
    }
    let tid = thread_tid();
    let Some(sink) = TIP_SINK.with(|s| s.borrow().clone()) else {
        return false;
    };
    let Ok(km) = tm.cast::<ITfKeystrokeMgr>() else {
        return false;
    };
    match unsafe { km.AdviseKeyEventSink(tid, &sink, BOOL(1)) } {
        Ok(_) => {
            SINK_ADVISED.with(|c| c.set(true));
            DEFER_ADVISE.with(|c| c.set(false));
            DEFER_SOFT.with(|c| c.set(false));
            crate::tsf::trace(if soft {
                "focus: 软判定补挂成功（已验可编辑）→ sink advised ok"
            } else {
                "focus: 延迟挂载 → sink advised ok（poll/焦点兜底）"
            });
            true
        }
        Err(e) => {
            let now = raw_fs_cache_now_ms();
            if !from_poll || now.saturating_sub(DEFER_FAIL_AT.with(|c| c.get())) >= 5000 {
                DEFER_FAIL_AT.with(|c| c.set(now));
                crate::tsf::trace(&format!(
                    "focus: 延迟挂载失败 0x{:08X}（继续等下次焦点/poll 重试）",
                    e.code().0
                ));
            }
            false
        }
    }
}

/// Original candidate rendering uses D2D or the server-owned window.
/// The independent candidate_ui publisher exposes host-readable candidates.
/// BeginUIElement's FALSE means the host may draw; it never stops notifications
/// or hides the original window in this deliberately dual-window first version.
/// 宿主是否打包应用（UWP/XAML Island）：exe 位于 WindowsApps 或
/// SystemApps（SearchHost/Store/设置 等）。此类宿主里 DComp 直通窗
/// 被 DWM cloak → 走 candwin3 普通分层窗（考古复活的 v1 路线）。
fn host_is_packaged() -> bool {
    static P: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *P.get_or_init(|| {
        let exe = std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let l = exe.to_lowercase();
        l.contains("\\windowsapps\\") || l.contains("\\systemapps\\")
    })
}

/// 【五十修·UWP 门缺口】设置（SystemSettings.exe 跑在
/// C:\Windows\ImmersiveControlPanel\——既非 WindowsApps 也非
/// SystemApps）打字时前台=ApplicationFrameHost 的框架窗，pid≠本
/// 进程——host_may_show 只认 host_is_packaged → 三十九修门恒拒
///（实测 trace「show被host门拦→SW_HIDE」×4，设置搜索打字全程
/// 无候选，但空格仍能上屏）。本谓词=「UWP 框架族宿主」：打包
/// 或系统沉浸目录。只用于门/poll 收窗豁免这对孪生判定；caret
/// 步进与 OWNED 泳道判定维持 host_is_packaged 原语义（设置现状
/// query_caret 锚点正确，不动）。
fn host_is_uwp_family() -> bool {
    static U: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *U.get_or_init(|| {
        if host_is_packaged() {
            return true;
        }
        let exe = std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        exe.contains("\\immersivecontrolpanel\\")
    })
}

/// 【开始菜单=explorer 承载 2026-09-11】Win11 部分版本开始菜单搜索的
/// 输入焦点窗在 Explorer.EXE 的 ApplicationFrameWindow（UWP 壳）里，
/// 不在 SearchHost/SystemApps——按 exe 路径判不出「打包」。此时视同
/// 打包宿主：owned 窗（动效瞬跳，DComp 中间帧直角根除）+ 逐键选区
/// 跟随（组段光标冻结同修）。判定=本进程 explorer 且当前线程焦点窗
/// 的顶层类是 UWP 壳窗（文件管理器重命名=CabinetWClass 不受影响）。
/// GetFocus/GetClassName 均为无锁 user32 调用——持 G_SHARED 锁处调用
/// 无重入风险（focus_view_hwnd 有锁，勿用它）。
fn focus_is_uwp_shell() -> bool {
    static EXE_IS_EXPLORER: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*EXE_IS_EXPLORER.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .map(|s| s.eq_ignore_ascii_case("explorer.exe"))
            .unwrap_or(false)
    }) {
        return false;
    }
    unsafe {
        use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
        use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GetClassNameW, GA_ROOT};
        let f = GetFocus();
        if f.is_invalid() {
            return false;
        }
        let root = GetAncestor(f, GA_ROOT);
        if root.is_invalid() {
            return false;
        }
        let mut buf = [0u16; 64];
        let n = GetClassNameW(root, &mut buf);
        if n <= 0 {
            return false;
        }
        let cls = String::from_utf16_lossy(&buf[..n as usize]);
        cls == "ApplicationFrameWindow" || cls == "Windows.UI.Core.CoreWindow"
    }
}

/// 宿主是否开始菜单搜索（SearchHost.exe）。DLL 跑在宿主进程里，
/// current_exe 即宿主路径。开始菜单的 DWM_CLOAKED_SHELL 是逐帧
/// 持续的真隐身（首帧即切、位置=左上角）；其他宿主（含 UWP/Store）
/// 首帧 cloak=2 是建窗瞬态，streak>=3 才算真隐身且位置跟光标。
pub fn host_is_searchhost() -> bool {
    static SH: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SH.get_or_init(|| {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_default();
        exe.eq_ignore_ascii_case("SearchHost.exe")
    })
}

/// 宿主是否 WPS 全家（wps 文字 / et 表格 / wpp 演示 / wpspdf）。
/// 【表格首键跳位 2026-09-06】et.exe 表格里 GetTextExt 首键返回
/// 陈旧 caret（上一单元格位置，Some 非 None）——原「首帧锚点缺失
/// 抑制」只盖 caret=None，表格首键候选先显示旧位、第二帧跳回光标
/// （用户实测首键跳、第二键才跟随）。WPS 族组段首键帧（raw 单键）
/// 一律延迟一帧 + 35ms 补显，等表格布局把 caret 刷稳。
pub fn host_is_wps() -> bool {
    static W: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *W.get_or_init(|| {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_default();
        let l = exe.to_lowercase();
        l == "et.exe" || l == "wps.exe" || l == "wpp.exe" || l == "wpspdf.exe"
    })
}

/// 【三十七修·Excel 纳入表格锚治理 2026-10-21】Excel（excel.exe）与
/// WPS 表格同病：换格首键 GetTextExt 返回整个编辑框矩形（trace 实测
/// 宽 1584px、left=框左缘≠点击处）或上一格旧值——旧版 settle 门只盖
/// host_is_wps，Excel 无任何等待=旧锚直显（用户实锤「不同单元打字首
/// 编码候选不在附近，但是很流畅」）。纳入 settle 链：无活插入符的
/// 首显帧走 35ms 补显等待（编辑器建立后 GUITHREADINFO 插入符即真值），
/// 有活插入符即显（excel_suspect/cell_trusted，见 update_ui）。
pub fn host_is_excel() -> bool {
    static X: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *X.get_or_init(|| {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_default();
        exe.to_lowercase().contains("excel")
    })
}

/// 【微信锚语义 2026-09-30】Weixin.exe（微信 4.x，Qt51514QWindowIcon）聊天
/// 输入框的 GetTextExt（组段与 selection 两条链同构）返回的矩形整体偏低一
/// 个行盒：top=可见行底（实测 (1270,1460,1272,1461)，可见插入符行盒
/// 1443~1462），bottom=top+16 为无意义延伸——按常规「bottom=行底」落点
/// y=bottom+4 恒偏低 ~16px=「候选与光标差一行」（用户实锤，截图刻度尺
/// 实测）。QQ（正常宿主）同查询返回 (1866,706,1866,736) 标准行盒做对照。
/// 修法在显示层落点统一重解释（candwin2 show），本判定只认精确进程名——
/// WeChatAppEx.exe（CEF 搜索面板，虎符未注入）不得匹配。
pub fn host_is_weixin() -> bool {
    static W: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *W.get_or_init(|| {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_default();
        let l = exe.to_lowercase();
        l == "weixin.exe" || l == "wechat.exe"
    })
}

/// 宿主是否虎符跟打器（hufu-trainer.exe）。
/// 【125% 锚漂移 2026-11-14】跟打器用隐藏 2×2 RichEdit 承载组字，候选锚
/// 由该子窗的 GetTextExt 给出；但段首帧曾优先取 GUITHREADINFO 系统插入符，
/// 两种矩形的行高语义不同（系统插入符=真行盒，GetTextExt=隐藏宿主 2px 框），
/// 100% 缩放时两者落点几乎重合，125% 起每段首键候选先落一处、下一帧再跳到
/// 另一处=用户实锤的「跟打器内候选乱跳」。此宿主首帧即与段内同源走 g.caret，
/// 不再混用；其它宿主保持原锚链（WPS/Excel 的表格首键修复依赖 live_caret）。
pub fn host_is_trainer() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_default();
        exe.eq_ignore_ascii_case("hufu-trainer.exe")
    })
}

// 【静打特调全清 2026-10-11】host_is_quiettype()（含 v13-v22 各代特判的
// 最后残留）随用户拍板整链删除—— QuietType.exe 不再有任何按进程名的
// 特化路径，与所有宿主同走通用锚链。历史教训见任务单 R27-R38。

// ═══════════ E7·游戏子类化流派（虎娘同款） ═══════════
static GAME_ORIG_PROC: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
static GAME_HWND_USIZE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

type GameWndProc = unsafe extern "system" fn(
    windows::Win32::Foundation::HWND,
    u32,
    windows::Win32::Foundation::WPARAM,
    windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT;

unsafe fn game_call_orig(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wp: windows::Win32::Foundation::WPARAM,
    lp: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    let p = GAME_ORIG_PROC.load(std::sync::atomic::Ordering::SeqCst);
    if p == 0 {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    std::mem::transmute::<isize, GameWndProc>(p)(hwnd, msg, wp, lp)
}

/// 【E7·引擎直连】WndProc 内的键→引擎轮转（不经 TSF sink）。返回
/// Some(true)=吞（游戏不见）、Some(false)=转交原 proc、None=键无名义
/// （转交）。
fn game_engine_key(vk: usize) -> Option<bool> {
    let shared = G_SHARED.get().map(|g| g.0.clone())?;
    let (name, shift, ctrl, alt) = vk_to_name(vk, false, Some(&shared))?;
    let line_end = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .line_end;
    let (consumed, commit, _back, state, _snd, _vol, _pack) =
        crate::ipc::key_request(&name, shift, ctrl, alt, line_end, None)?;
    if consumed {
        crate::tsf::trace(&format!("E7: {name} consumed commit={commit:?}"));
        // 【吞错清扫 2026-10-26 审计】E7 路径 update_ui 失败原先无声——
        // 补一笔 trace（失败=聊天态 UI 不刷新，现场排查需要痕迹）。
        if let Err(e) = update_ui(shared, commit, state) {
            crate::tsf::trace(&format!("E7: update_ui 失败 {e:?}"));
        }
        Some(true)
    } else {
        Some(false)
    }
}

/// 【E7·游戏窗子类化 proc】聊天态机：Enter 开 / Esc·Enter 关；聊天
/// 开=吃键喂引擎（聊天框无明文），关=原样转交（技能键原生畅通）。
unsafe extern "system" fn game_subclass_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wp: windows::Win32::Foundation::WPARAM,
    lp: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    const WM_KEYDOWN: u32 = 0x0100;
    const WM_KEYUP: u32 = 0x0101;
    const WM_CHAR: u32 = 0x0102;
    const WM_SYSKEYDOWN: u32 = 0x0104;
    const WM_SYSKEYUP: u32 = 0x0105;
    const WM_SYSCHAR: u32 = 0x0106;
    if !GAME_HOST_MODE.with(|c| c.get()) {
        return game_call_orig(hwnd, msg, wp, lp);
    }
    match msg {
        WM_CHAR | WM_SYSCHAR => {
            // 游戏泵 TranslateMessage 先于 Dispatch 生成 WM_CHAR——KEY
            // DOWN 吞了它也已在队列。真键派生字符携带该 KEYDOWN 的
            // lParam（扫描码位非 0）；注入字符 lParam=1。只吞匹配的真
            // 派生字符（聊天框零明文），注入的中文放行。
            if GAME_CHAT_OPEN.with(|c| c.get())
                && GAME_LAST_CONSUMED.with(|c| c.get())
                && lp.0 as usize == GAME_LAST_CONSUMED_LP.with(|c| c.get())
            {
                return windows::Win32::Foundation::LRESULT(0);
            }
            game_call_orig(hwnd, msg, wp, lp)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let open = GAME_CHAT_OPEN.with(|c| c.get());
            if !open {
                if wp.0 == 0x0D {
                    GAME_CHAT_OPEN.with(|c| c.set(true));
                    GAME_LAST_CONSUMED.with(|c| c.set(false));
                    crate::tsf::trace("E7: Enter → 聊天开");
                }
                return game_call_orig(hwnd, msg, wp, lp);
            }
            match wp.0 {
                0x1B | 0x0D => {
                    GAME_CHAT_OPEN.with(|c| c.set(false));
                    GAME_LAST_CONSUMED.with(|c| c.set(false));
                    crate::tsf::trace("E7: Esc/Enter → 聊天关");
                    return game_call_orig(hwnd, msg, wp, lp);
                }
                0x10 => {
                    // Shift 落：不喂引擎（dispatch 正牌逻辑=仅抬键发一次；
                    // down+up 双发=引擎切两下=白切，01:15 实锤），放行。
                    // 【抬序布防 2026-10-07】此刻 Ctrl/Alt/Win 按住=系统切
                    // 输入法手势（Ctrl+Shift/Alt+Shift），本 Shift 的 up
                    // 不再发引擎切中英（同 dispatch 侧 shift_chord_armed）。
                    GAME_SHIFT_CHORD.with(|c| {
                        c.set(unsafe {
                            GetKeyState(0x11) < 0
                                || GetKeyState(0x12) < 0
                                || GetKeyState(0x5B) < 0
                                || GetKeyState(0x5C) < 0
                        })
                    });
                    GAME_LAST_CONSUMED.with(|c| c.set(false));
                    return game_call_orig(hwnd, msg, wp, lp);
                }
                _ => {}
            }
            match game_engine_key(wp.0) {
                Some(true) => {
                    GAME_LAST_CONSUMED.with(|c| c.set(true));
                    GAME_LAST_CONSUMED_LP.with(|c| c.set(lp.0 as usize));
                    windows::Win32::Foundation::LRESULT(0) // 吞：游戏不见此键
                }
                _ => {
                    GAME_LAST_CONSUMED.with(|c| c.set(false));
                    game_call_orig(hwnd, msg, wp, lp)
                }
            }
        }
        WM_KEYUP | WM_SYSKEYUP => {
            let open = GAME_CHAT_OPEN.with(|c| c.get());
            if open && wp.0 == 0x10 {
                // 【抬序布防消费】布防中的 Shift up 不发引擎（Ctrl+Shift 切
                // 输入法手势误触发单击切换——同 dispatch 侧修复）
                let chord = GAME_SHIFT_CHORD.with(|c| c.replace(false));
                if !chord {
                    let _ = game_engine_key(wp.0); // Shift 抬=单击切换判定
                }
            }
            game_call_orig(hwnd, msg, wp, lp)
        }
        _ => game_call_orig(hwnd, msg, wp, lp),
    }
}

// ═══════════ E3c/E4·游戏内联渲染（子类化流派定稿） ═══════════

/// 【游戏内联渲染】游戏聊天态专用：候选推 server（跨进程窗——游戏
/// 进程内建窗=失焦弹桌面/独占全屏不可见，01:20-01:31 实测），上屏=
/// WM_CHAR 逐字投递游戏窗（虎娘注入派同款——不在 TSF 上下文做组段）。
fn game_inline_ui(shared: &SharedRef, commit: &str, state: &serde_json::Value) {
    let raw = state.get("raw").and_then(|v| v.as_str()).unwrap_or("");
    let cands: Vec<(String, String)> = state
        .get("candidates")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .map(|c| {
                    (
                        c.get("text")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                        c.get("comment")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let sel = state.get("selected").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    // 【同码差异高亮门控】同上：整句方案关闭（游戏内联路径同源判据）；
    // 【开关 2026-10-29】叠加配置开关 candidates.diff_hl（默认关）。
    crate::candwin2::set_diff_hl(
        state.get("diff_hl").and_then(|v| v.as_bool()).unwrap_or(false)
            && !state
                .get("current_schema")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .contains("整句"),
    );
    // 【E7·注入】子类化流派键被 WndProc 吃掉——聊天框无拼音明文，直
    // 接注入即可（E5 的退格擦除随旁观模式一并废弃）。
    if !commit.is_empty() {
        game_inject_text(commit);
    }
    if cands.is_empty() && raw.is_empty() {
        // 空帧收窗
        let _ = crate::ipc::call(&serde_json::json!({ "op": "cand_hide" }));
        return;
    }
    // 【E7v6·server 跨进程窗】游戏进程内建窗全面废弃：独占全屏下
    // 顶层窗=弹桌面（E3b/E7v4）、子窗画不上 NOREDIRECTIONBITMAP 表面
    // 且扰输入（E7v5）。跨进程 TOPMOST 分层窗在无边框/窗口化下可显
    //（E5 实锤）；独占全屏=叠加层物理不可见（已知限制，虎娘同境）。
    let (x, y) = game_cand_pos();
    ui_element_show(shared, &cands, raw, sel, x, y);
}

/// 候选固定位：游戏窗屏幕左下（聊天输入区上方）。【E7v6】server 跨
/// 进程窗用屏幕绝对坐标。
fn game_cand_pos() -> (i32, i32) {
    let h = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetFocus() };
    if h.0.is_null() {
        return (60, 300);
    }
    let mut r = windows::Win32::Foundation::RECT::default();
    if !unsafe { GetWindowRect(h, &mut r) }.is_ok() || r.bottom <= r.top {
        return (60, 300);
    }
    (r.left + 60, (r.bottom - 380).max(r.top + 120))
}

/// 【文本注入】逐 UTF-16 码元 WM_CHAR 投递当前焦点窗（聊天开着=游戏
/// 主窗）。PostMessage 异步——WndProc 内投递，游戏下一轮消息泵按打
/// 字序处理，无重入。lParam=1 为注入标记：真键派生 WM_CHAR 的 lParam
/// 含扫描码位（非 0），子类化 proc 据此区分「注入放行/派生吞」（E7v3）。
fn game_inject_text(text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CHAR};
    let h = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetFocus() };
    if h.0.is_null() {
        return;
    }
    let mut buf = [0u16; 2];
    for ch in text.chars() {
        for u in ch.encode_utf16(&mut buf) {
            let _ = unsafe { PostMessageW(h, WM_CHAR, WPARAM(*u as usize), LPARAM(1)) };
        }
    }
    crate::tsf::trace(&format!("E4 注入: {text}"));
}

/// 【虎娘同款】把当前焦点窗与 IME 上下文拆链（幂等；换窗重拆）。
/// 虎娘反汇编实锤：ImmAssociateContextEx(hwnd, NULL, 0) 两处调用同参
/// 数——CUAS 吞键管线从此挂不上窗口（挂载/组段/卸载均无法武装）。
fn game_dissociate_focus() {
    use windows::Win32::UI::Input::Ime::{ImmAssociateContextEx, HIMC};
    let h = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetFocus() };
    if h.0.is_null() {
        return;
    }
    let cur = h.0 as usize;
    if GAME_LAST_HWND.with(|c| c.replace(cur)) == cur {
        return; // 同窗已拆
    }
    let r = unsafe { ImmAssociateContextEx(h, HIMC(std::ptr::null_mut()), 0) };
    crate::tsf::trace(&format!("E6 拆链: hwnd={cur:#x} ok={}", r.as_bool()));
}

/// 【游戏流派对称还原 2026-11】GAME_HOST_MODE 生命周期补全。此前的
/// 实现只在 Deactivate 还原子类化 WndProc，三个缺口：①GAME_HOST_MODE
/// 是 thread_local 且全仓只置 true 从不复位——Activate 期一次形状误判
/// （微信视频通话/全屏看图/截图遮罩=满屏 WS_POPUP 恰逢激活）后，
/// 即使再 Activate 判回正常宿主，update_ui 仍永远走游戏分支、绝不进
/// 组段/写会话路径；②每次焦点变化继续对焦点窗拆 IME 链
///（ImmAssociateContextEx(hwnd,NULL)），不可自愈；③标志跨 Deactivate
/// 残留。综合表现=「该应用从此打不了字，只有重装键盘/重启进程能救」
///（微信偶发打不了字，用户实锤）。本函数对称还原三件套：WndProc、
/// 已拆链窗的默认 IME 上下文（IACE_DEFAULT 官方语义=恢复窗口默认
/// 关联）、三标志清零。幂等：全部 swap/replace-0，正常宿主调用为
/// 空操作。
fn game_host_restore() {
    // ① 子类化 WndProc 还原（与旧 Deactivate 的 E7 块同款，swap 幂等）
    {
        use windows::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_WNDPROC};
        let orig = GAME_ORIG_PROC.swap(0, std::sync::atomic::Ordering::SeqCst);
        let h = GAME_HWND_USIZE.swap(0, std::sync::atomic::Ordering::SeqCst);
        if orig != 0 && h != 0 {
            let hwnd = windows::Win32::Foundation::HWND(h as *mut _);
            let _ = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, orig as _) };
            crate::tsf::trace("E7: 流派还原 → 游戏窗 proc 已还原");
        }
    }
    // ② 拆链窗恢复默认 IME 上下文（窗口已销毁则调用无害失败）
    let last = GAME_LAST_HWND.with(|c| c.replace(0));
    if last != 0 {
        use windows::Win32::UI::Input::Ime::{ImmAssociateContextEx, HIMC, IACE_DEFAULT};
        let hwnd = windows::Win32::Foundation::HWND(last as *mut _);
        let r = unsafe { ImmAssociateContextEx(hwnd, HIMC(std::ptr::null_mut()), IACE_DEFAULT) };
        crate::tsf::trace(&format!(
            "E6: 流派还原 → 恢复默认 IMC hwnd={last:#x} ok={}",
            r.as_bool()
        ));
    }
    // ③ 三标志清零
    GAME_HOST_MODE.with(|c| c.set(false));
    GAME_CHAT_OPEN.with(|c| c.set(false));
}

fn ui_element_show(
    shared: &SharedRef,
    cands: &[(String, String)],
    raw: &str,
    sel: usize,
    x: i32,
    y: i32,
) {
    // 【用户定稿】沉浸式宿主候选由 server 代画【用户自己的皮肤】
    // （与普通应用同皮肤同竖排观感）：开始菜单=屏幕左上角（调用方
    // 传 12,12），真·持续 cloak 的其他宿主=跟光标（调用方传光标坐
    // 标）。系统自带候选条仅微软自家 IME 可用；自绘窗被
    // DWM_CLOAKED_SHELL 隐身；server topmost 窗已验证像素级可见。
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    g.cand_ui_active = true;
    g.cand_ui_host_draws = false;
    // 【皮肤去重推送 2026-09-11】仅换肤/首推/上次失败时携带 skin
    //（server 端缓存上帧皮肤），其余帧省掉整份 JSON 的 clone+序列化
    // +管道字节——沉浸宿主逐键帧是无谓的 KB 级重复开销。
    // 【大皮肤改造 2026-10-03】挂件动图入皮肤后整份 skin 可达数 MB，
    // 携带完整 skin 的请求会撞 server 1MB 请求闸（连接被断，server
    // 代画失效=沉浸宿主「回默认皮肤」事故）——改为恒 null + skin_ver
    // 版本号（8 字节），server 按版本自取皮肤文件，请求永远百字节级。
    let need_skin = g.srv_skin_ver_pushed != g.skin_ver_last;
    let skin = serde_json::Value::Null;
    let skin_ver = g.skin_ver_last;
    drop(g);
    // 宿主顶层窗（前台窗——代画显示时宿主必为前台）：交给 server 自守
    //（宿主窗不可见时 server 自收代画窗——开始菜单残留的根治）
    let host_hwnd = unsafe { GetForegroundWindow() };
    let host_hwnd = if host_hwnd.0.is_null() {
        0
    } else {
        host_hwnd.0 as isize
    };
    let ok = pipe_cand_push(cands, raw, sel, x, y, &skin, skin_ver, host_hwnd);
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    if ok {
        if need_skin {
            g.srv_skin_ver_pushed = g.skin_ver_last;
        }
    } else {
        // 推送失败（server 重启/管道断）：皮肤缓存失效，下帧重推
        g.srv_skin_ver_pushed = u64::MAX;
    }
}

/// server 代画：pipe 推送候选帧（皮肤按版本号由 server 自取——挂件动图
/// 入皮肤后整份 skin 可达数 MB，携带会撞 server 1MB 请求闸断代画链
/// （沉浸宿主「回默认皮肤」事故，2026-10-03）；返回是否推送成功——
/// 失败时调用方标记下帧重推皮肤）
fn pipe_cand_push(
    cands: &[(String, String)],
    raw: &str,
    sel: usize,
    x: i32,
    y: i32,
    skin: &serde_json::Value,
    skin_ver: u64,
    host_hwnd: isize,
) -> bool {
    let items: Vec<serde_json::Value> = cands
        .iter()
        .map(|(t, c)| serde_json::json!({"text": t, "comment": c}))
        .collect();
    let r = crate::ipc::call(&serde_json::json!({
        "op": "cand",
        "items": items,
        "raw": raw,
        "selected": sel,
        "x": x,
        "y": y,
        "skin": skin,
        "skin_ver": skin_ver,
        "host_hwnd": host_hwnd,
    }));
    // 【诊断降噪 2026-09-11】旧实现每帧 diag_note（沉浸宿主逐键帧
    // 写盘）——只在出错时落一条。
    if r.is_none() {
        diag_note(&format!(
            "srv push FAIL n={} err={:?}",
            cands.len(),
            crate::ipc::LAST_PIPE_ERR.load(std::sync::atomic::Ordering::SeqCst)
        ));
    }
    r.is_some()
}

/// 结束沉浸式候选（编码结束/失焦）：两通道各自收尾
fn ui_element_hide(shared: &SharedRef) {
    use windows::Win32::UI::TextServices::ITfUIElementMgr;
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    g.suppress_since = None;
    if !g.cand_ui_active {
        return;
    }
    if g.cand_ui_host_draws {
        let mgr = g
            .thread_mgr
            .as_ref()
            .and_then(|tm| tm.cast::<ITfUIElementMgr>().ok());
        let id = g.cand_ui_id;
        g.cand_ui = None;
        g.cand_ui_active = false;
        g.cand_ui_host_draws = false;
        drop(g);
        if let Some(mgr) = mgr {
            let _ = unsafe { mgr.EndUIElement(id) };
            diag_note("uiel: end");
        }
        return;
    }
    g.cand_ui_active = false;
    g.cand_ui_host_draws = false;
    drop(g);
    let _ = crate::ipc::call(&serde_json::json!({"op": "cand_hide"}));
}

// ═══════════════════════════════════════════════════════════════════
// 停顿期候选轮询：异步重排换序后，用户不按键也能看到新首选。
//
// 背景：重排在 server 侧 debounce+推理（~0.5-1s）后写入缓存，但 DLL
// 侧候选窗只在 OnKeyDown 时拉取——停顿中模型算完了，眼前的窗还是
// 旧序，按 2 想选旧序第 2 项会上屏新序第 2 项（选错词投诉位）。
//
// 机制：message-only 窗口 + SetTimer(140ms)。WM_TIMER 与按键回调
// 同线程派发（宿主 UI 线程），窗口操作无跨线程亲和问题；tick 拉一次
// state（本地管道 ~1ms），候选签名（text 序+selected）变化才走
// update_ui 全量刷新。timer 于首次 update_ui 时武装，进程生命周期
// 内常开（空编码 tick 直接短路，开销可忽略）。
// ═══════════════════════════════════════════════════════════════════

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering as AtomicOrdering};

use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, EnumChildWindows, EnumWindows, GetClassNameW,
    GetForegroundWindow, GetGUIThreadInfo, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId,
    IsWindowVisible, KillTimer, RegisterClassW, SetTimer, GUITHREADINFO, GWL_STYLE, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW, WS_POPUP,
};

// ═══════════ 游戏键盘保护·定稿 2026-10-06（子类化流派） ═══════════
// 消融结论（2026-10-05）：文本无关宿主（游戏）挂前景键 sink 会让 msctf
// 装 CUAS 键盘接管管线，LOL 对局整键盘被吞（sink 零回调、切走不恢复）。
// 定稿：全屏弹出宿主/名单命中 → 不挂 sink，子类化游戏窗口（E7，见
// OnSetFocus/game_subclass_proc）；普通宿主照旧前景挂载。

thread_local! {
    /// 【2026-11-02 加词/加权窗回归】本线程是虎符自建的加词/加权小窗线程
    ///（addword.rs 里自激活 TIP 的那条线程）。它不是任何应用宿主：
    ///   · 自激活抢在 CreateWindow 之前，此刻线程无窗口 → GetFocus 必 Err；
    ///   · 该 EDIT 的焦点不经 msctf（见 addword.rs「四修」注释：焦点驱动的
    ///     懒激活对该 EDIT 不发生），OnSetFocus 永远等不到补挂。
    /// 于是「无文档焦点 → 延迟挂载」的宿主准入制一旦套到它身上，词框
    /// 一个键都进不来（用户实锤：加词框打不了字/极卡）。UI 线程一律直挂。
    static IME_UI_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 【2026-11 游戏安全阀】本线程是否已挂 TSF 键 sink（延迟/条件挂载用）。
    /// 一旦挂载就不摘（CUAS 武装后 Unadvise 摘不掉，见 game-host.md）。
    static SINK_ADVISED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 【2026-11 准入制】Activate 时没有文档焦点 → 暂不挂 sink，等
    /// OnSetFocus 出现真正的文档焦点再补挂（见 Activate 注释）。
    static DEFER_ADVISE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 【2026-11 软判定】本次延迟来自"游戏输入栈 + 无文本焦点"的软否决：
    /// 补挂前必须拿到可编辑证据（GetSelection 成功），且进程内无全屏窗口。
    static DEFER_SOFT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 【2026-11-02 P1】本线程 TIP 的 ITfKeyEventSink 克隆。Activate 时存入，
    /// poll_tick 在延迟挂载态拿它补挂——poll 线程只有 SharedRef，拿不到 &self。
    /// 只在本线程（TSF UI 线程）读写，COM 指针不跨线程。
    static TIP_SINK: std::cell::RefCell<Option<ITfKeyEventSink>> =
        const { std::cell::RefCell::new(None) };
    /// 延迟挂载 poll 复查节流（500ms）与失败 trace 节流（5s）。
    static DEFER_TRY_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static DEFER_FAIL_AT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// 游戏宿主模式（Activate 期名单/形态命中）：进场拆 IME 链 + 子类
    /// 化游戏窗（E7），永不挂 TSF 键 sink。
    /// 【2026-11 安全阀】改为 opt-in（见 game_takeover_enabled）——默认命中
    /// 游戏形态时走"完全惰性"，不拆链也不子类化：拆链会让别的输入法也接不上。
    static GAME_HOST_MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 游戏内聊天态（按键流推断：Enter 开/Esc 关——dim 判据在记分板
    /// 等 overlay 上误判实锤，废弃）
    static GAME_CHAT_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 已拆 IME 链的窗口（换窗重拆判据）
    static GAME_LAST_HWND: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// 前一个 WM_KEYDOWN 被引擎消费——对应的 WM_CHAR 须吞（游戏泵
    /// TranslateMessage 先于 Dispatch 生成 WM_CHAR，吞 KEYDOWN 拦不住
    /// 它，00:57 实锤「d中」「bu;好的」明文泄漏）
    static GAME_LAST_CONSUMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 被消费键的 lParam（真键派生 WM_CHAR 携带同 lParam 含扫描码位；
    /// 注入字符 lParam=1 扫描码=0 永不匹配——E7v2 把注入的中文自己
    /// 也吞了的修正）
    static GAME_LAST_CONSUMED_LP: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// 【Ctrl/Alt+Shift 抬序布防 2026-10-07】Shift 落下时 Ctrl/Alt/Win
    /// 仍按（系统切输入法手势）→ 该 Shift 的 up 不发引擎切中英
    ///（dispatch 侧 Shared.shift_chord_armed 的游戏路径同款）。
    static GAME_SHIFT_CHORD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

static RAW_FS_HIT: AtomicIsize = AtomicIsize::new(0);

/// 【2026-11-02 节流】raw_fullscreen_host 结果的 500ms 进程级缓存。
/// 该函数走 EnumWindows 遍历全系统窗口，而它挂在 OnSetFocus 的延迟补挂
/// 路径（DEFER_ADVISE 态）上，每次焦点事件都会调一次——焦点抖动（Alt+Tab、
/// 切输入法、点候选框）时是可见卡顿源。缓存键不需要区分进程：本函数只看
/// 「当前进程」的窗口，进程内缓存即可。
/// 时间戳存 `now_ms + 1`（0 = 尚未缓存），bool 存结果；写序 = 先值后时间戳
/// （Release），读序 = 先时间戳（Acquire）后值，因此读到新鲜时间戳必然读到
/// 配套结果。全部是原子量，多线程下无数据竞争（并发未命中只会多扫一次）。
static RAW_FS_CACHE_STAMP: AtomicU64 = AtomicU64::new(0); // now_ms + 1；0 = 未缓存
static RAW_FS_CACHE_VAL: AtomicBool = AtomicBool::new(false);
const RAW_FS_CACHE_TTL_MS: u64 = 500;

/// 单调毫秒时钟：origin 取首次调用时刻，只做差值比较。
fn raw_fs_cache_now_ms() -> u64 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    EPOCH
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
}

/// 单窗判定：可见 + WS_POPUP（无系统边框——真游戏全屏形态；F11 浏览
/// 器仍 WS_OVERLAPPED 不中招）+ 覆盖所在显示器 ≥99.5%（最大化普通应
/// 用被任务栏挡住出局）。
unsafe fn window_is_raw_fullscreen(hwnd: windows::Win32::Foundation::HWND) -> bool {
    if !IsWindowVisible(hwnd).as_bool() {
        return false;
    }
    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
    if style & WS_POPUP.0 as u32 == 0 {
        return false;
    }
    let mut wr = RECT::default();
    if !GetWindowRect(hwnd, &mut wr).is_ok() {
        return false;
    }
    let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !GetMonitorInfoW(mon, &mut mi).as_bool() {
        return false;
    }
    let maw = (mi.rcMonitor.right - mi.rcMonitor.left) as f64;
    let mah = (mi.rcMonitor.bottom - mi.rcMonitor.top) as f64;
    let fw = (wr.right - wr.left) as f64;
    let fh = (wr.bottom - wr.top) as f64;
    maw > 0.0 && mah > 0.0 && fw >= maw * 0.995 && fh >= mah * 0.995
}

unsafe extern "system" fn raw_fs_enum_proc(
    hwnd: windows::Win32::Foundation::HWND,
    _lp: LPARAM,
) -> BOOL {
    let mut pid: u32 = 0;
    let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == std::process::id() && window_is_raw_fullscreen(hwnd) {
        RAW_FS_HIT.store(1, AtomicOrdering::Relaxed);
    }
    BOOL(1)
}

/// 【A4】本进程存在任一全屏弹出窗（游戏形态）→ true。进程级扫描
/// （EnumWindows）：游戏主窗可能建在非激活线程，激活时本线程
/// GetGUIThreadInfo 查不到（21:41 实测漏检根因）。
/// 【2026-11-02 节流】结果缓存 500ms：本函数在 OnSetFocus 延迟补挂路径上
/// 随焦点事件反复调用，全系统 EnumWindows 在焦点抖动时会卡顿；500ms 内
/// 直接复用上次结果。补挂前的判定窗口远小于 500ms，游戏形态也不会在
/// 半秒内翻转，误判风险可忽略。
fn raw_fullscreen_host() -> bool {
    let now = raw_fs_cache_now_ms();
    let stamp = RAW_FS_CACHE_STAMP.load(AtomicOrdering::Acquire);
    if stamp != 0 && now.wrapping_sub(stamp - 1) < RAW_FS_CACHE_TTL_MS {
        return RAW_FS_CACHE_VAL.load(AtomicOrdering::Relaxed);
    }
    let hit = unsafe {
        RAW_FS_HIT.store(0, AtomicOrdering::Relaxed);
        let _ = EnumWindows(Some(raw_fs_enum_proc), LPARAM(0));
        RAW_FS_HIT.load(AtomicOrdering::Relaxed) != 0
    };
    RAW_FS_CACHE_VAL.store(hit, AtomicOrdering::Relaxed);
    RAW_FS_CACHE_STAMP.store(now.saturating_add(1), AtomicOrdering::Release);
    hit
}

/// 【T6/T7 修复 2026-10-06】外壳宿主永不算游戏宿主：Win11 的 explorer/
/// 任务栏/搜索/开始菜单常驻满屏透明输入层（CoreWindow/XAML 输入岛），
/// raw_fullscreen_host 的形状探测在 explorer.exe 实锤误判三次（trace
/// 三条「游戏宿主→子类化流派」，键 sink 未挂→键零派发：开始菜单/
/// 重命名/资源管理器搜索全灭）。这些进程有真实编辑焦点语义，必须
/// 走正常 TSF 键 sink。名单小写比对 current_exe 文件名。
fn shell_host_never_game() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(name) = exe.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "explorer.exe"
            | "searchhost.exe"
            | "startmenuexperiencehost.exe"
            | "shellexperiencehost.exe"
            | "applicationframehost.exe"
            | "systemsettings.exe"
            | "textinputhost.exe"
            | "ctfmon.exe"
            | "sihost.exe"
            | "dwm.exe"
    )
}

/// 【通讯宿主永不算游戏 2026-11】微信/qq 有真实 TSF 编辑焦点（聊天
/// 输入框），但常驻「满屏 WS_POPUP」形态窗：视频通话、图片/视频查
/// 看器、Alt+A 截图遮罩——raw_fullscreen_host 的形状探测在 Activate
/// 恰逢其场时把整个进程判成游戏宿主=微信「偶发打不了字」的实锤病根
///（误判一次，GAME_HOST_MODE 永不复位，见 game_host_restore 注释；
/// explorer 同族事故 ccf28ca 的下一个受害者）。名单小写比对。
fn comm_host_never_game() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(name) = exe.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "weixin.exe" | "wechat.exe" | "wechatappex.exe" | "qq.exe"
    )
}

/// 【A4·游戏宿主名单】Activate 期窗口形态未就绪（LOL 加载期）且
/// UnadviseKeyEventSink 拆不掉已装的 CUAS 接管（21:52 实测补卸载无
/// 效）——唯一安全序 = 首次挂载前就避开。名单 = 内置默认 +
/// C:\ProgramData\HuFu\game-hosts.txt（每行一个小写进程名，# 注释）。
fn game_host_blocklisted() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(name) = exe.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if lower == "league of legends.exe" {
        return true;
    }
    if let Ok(txt) = std::fs::read_to_string(r"C:\ProgramData\HuFu\game-hosts.txt") {
        for line in txt.lines() {
            let l = line.trim();
            if !l.is_empty() && !l.starts_with('#') && l.to_ascii_lowercase() == lower {
                return true;
            }
        }
    }
    false
}

// ═══════════ 【2026-11 游戏安全阀】"打不了字也要能切输入法" ═══════════
// 用户口径：游戏里虎符打不了字可以接受，但**必须能切到别的输入法**。
// 两条会毁掉这条底线的机制都来自"接管"：
//   ① 挂 TSF 键 sink → CUAS 武装吞键管线（该进程整键盘死，切输入法也不恢复）；
//   ② ImmAssociateContextEx(hwnd,NULL,0) 拆链 → 该窗口任何输入法都接不上。
// 因此默认策略改为：命中游戏特征就**完全惰性**（不挂/不拆/不子类化），
// 把"游戏内打字"降级为显式 opt-in（旗标文件 C:\ProgramData\HuFu\game-takeover）。

/// 【2026-11-02】标记"本线程是虎符自建的加词/加权小窗线程"——由
/// addword::open_common 在自激活 TIP 之前调用，Activate 据此跳过全部
/// 宿主/游戏/准入判据，无条件挂键 sink（词框键路的唯一入口）。
pub fn mark_ime_ui_thread() {
    IME_UI_THREAD.with(|c| c.set(true));
}

/// 游戏内接管开关（默认关）：存在旗标文件才走旧的子类化流派。
/// 例外：已知适配过的 `league of legends.exe` 保持旧流派，避免回退现有能力。
fn game_takeover_enabled() -> bool {
    if std::path::Path::new(r"C:\ProgramData\HuFu\game-takeover").exists() {
        return true;
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| {
            p.file_name()
                .map(|s| s.to_string_lossy().to_ascii_lowercase())
        })
        .map(|n| n == "league of legends.exe")
        .unwrap_or(false)
}

/// 进程内是否已加载指定 DLL（GetModuleHandleW 只查已加载模块，零成本）。
fn module_loaded(name: &str) -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(lpmodulename: *const u16) -> isize;
    }
    let mut w: Vec<u16> = name.encode_utf16().collect();
    w.push(0);
    unsafe { GetModuleHandleW(w.as_ptr()) != 0 }
}

/// 反作弊模块：命中即永不接管（反作弊对全局钩子/子类化最敏感，且拦了就难恢复）。
fn has_anticheat_module() -> bool {
    const NAMES: &[&str] = &[
        "ace-anticheat.dll",
        "ace-game.dll",
        "ace-base.dll",
        "aceservice.dll",
        "tenprotect64.dll",
        "tenprotect.dll",
        "tp3helper.dll",
        "tgphelper.dll",
        "easyanticheat.dll",
        "eac_client.dll",
        "beclient.dll",
        "battleye.dll",
        "xigncode3.dll",
        "xigncode.dll",
        "nprotect.dll",
        "gameguard.dll",
        "mhyprot2.dll",
        "sguard64.dll",
        "sguarded.dll",
        "anticheat.dll",
    ];
    NAMES.iter().any(|n| module_loaded(n))
}

/// 游戏输入/老图形栈模块：DirectInput/XInput/老 D3D——正常办公、浏览器、
/// 通讯进程不会装这些（d3d11/dxgi 故意不列，避免误伤 Electron/Office）。
fn has_game_input_module() -> bool {
    const NAMES: &[&str] = &[
        "dinput8.dll",
        "dinput.dll",
        "xinput1_4.dll",
        "xinput1_3.dll",
        "xinput9_1_0.dll",
        "d3d8.dll",
        "d3d9.dll",
        "ddraw.dll",
        "d3d12.dll",
        "vulkan-1.dll",
    ];
    NAMES.iter().any(|n| module_loaded(n))
}

/// 【2026-11】用户白名单：C:\ProgramData\HuFu\not-game.txt（每行一个进程名，# 注释）。
/// 命中即"绝不按游戏处理"——误判了某个日常软件（播放器/模拟器/工具）时，
/// 把它的 exe 名写进这个文件即可恢复虎符接管，不必打开全局游戏接管。
fn not_game_listed() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(name) = exe.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if let Ok(txt) = std::fs::read_to_string(r"C:\ProgramData\HuFu\not-game.txt") {
        for line in txt.lines() {
            let l = line.trim();
            if !l.is_empty() && !l.starts_with('#') && l.to_ascii_lowercase() == lower {
                return true;
            }
        }
    }
    false
}

/// 硬否决：全屏弹出窗 / 进程名名单 / 反作弊模块 / 调试强制 —— 永不接管。
/// 挂键 sink 就会被 CUAS 武装吞键管线且摘不掉，宁可该进程里虎符不出字。
fn game_hard_veto() -> bool {
    if std::env::var("HUFU_FORCE_GAME").ok().as_deref() == Some("1") {
        return true;
    }
    has_anticheat_module() || raw_fullscreen_host() || game_host_blocklisted()
}

/// 软否决：加载了游戏输入栈模块（DirectInput/XInput/老 D3D）且当前没有文本焦点。
/// 不永久否决——先不接管，等真出现可编辑焦点（且进程内无全屏窗口）再补挂，
/// 避免"误判的正常软件被锁在英文"。HUFU_FORCE_SOFT=1 为验收钩子。
fn game_soft_veto(tm: &windows::Win32::UI::TextServices::ITfThreadMgr) -> bool {
    if std::env::var("HUFU_FORCE_SOFT").ok().as_deref() == Some("1") {
        return true;
    }
    !game_hard_veto() && has_game_input_module() && unsafe { tm.GetFocus() }.is_err()
}


/// 提示、应用文本流里什么都没有）的插入点兜底：前台线程 GUITHREADINFO
/// 的系统插入符（hCaret/rcCaret 客户区坐标→屏幕）。这是不依赖组段的
/// 唯一光标来源——query_caret 需要组段（GetTextExt），首帧查不出。
pub(crate) fn gui_caret_fallback() -> Option<RECT> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return None;
        }
        // 【工作区合法性】找到的 caret 必须落在屏幕工作区内（烂锚防护）
        let in_workarea = |rc: &RECT| -> bool {
            let mut wa = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            #[link(name = "user32")]
            unsafe extern "system" {
                fn SystemParametersInfoW(a: u32, b: u32, p: *mut core::ffi::c_void, f: u32) -> i32;
            }
            SystemParametersInfoW(0x30, 0, &mut wa as *mut RECT as *mut core::ffi::c_void, 0);
            rc.left >= wa.left && rc.right <= wa.right && rc.top >= wa.top && rc.bottom <= wa.bottom
        };
        // 【二十九修·caret 宿主合法性】GUITHREADINFO 的 caret 位置是
        // 线程级残留——宿主窗已隐藏/最小化，值还在；explorer 全线程扫
        // 描会命中任务栏搜索框/地址栏线程的残留 caret → 候选偶发掉任
        // 务栏（用户实锤「偶发」）。两级共用此过滤：
        //   1) hwndCaret 可见（IsWindowVisible）
        //   2) hwndCaret 顶层窗不是任务栏族（Shell_TrayWnd 等）
        //   3) 屏幕坐标在工作区内
        let caret_valid = |gi: &GUITHREADINFO| -> Option<RECT> {
            use windows::Win32::UI::WindowsAndMessaging::{
                GetAncestor, GetClassNameW, IsWindowVisible, GA_ROOT,
            };
            if gi.hwndCaret.0.is_null() || !IsWindowVisible(gi.hwndCaret).as_bool() {
                return None;
            }
            let root = GetAncestor(gi.hwndCaret, GA_ROOT);
            if !root.is_invalid() {
                let mut buf = [0u16; 64];
                let n = GetClassNameW(root, &mut buf);
                if n > 0 {
                    let cls = String::from_utf16_lossy(&buf[..n as usize]);
                    if cls.contains("Shell_TrayWnd")
                        || cls.contains("Shell_SecondaryTrayWnd")
                        || cls.contains("TrayShowDesktop")
                    {
                        return None;
                    }
                }
            }
            // 【三十七修·插入符保高 2026-10-21】原实现把矩形压成点
            //（top==bottom==caret 底线）——update_ui 首显锚的「点矩形
            // 过滤」（filter(bottom-top>2)，二十九修为拦 GUITHREADINFO
            // 退化点值而设）把返回值**全数**滤掉：活插入符（WPS/Qt 真
            // 光标线）自二十九修起在首显锚链结构性失效，一切回退
            // GetTextExt/est——Excel 换格首键「候选不在附近但很流畅」
            //（整框/旧格值直显）的直接根因，WPS 表格也少了最快的真值
            // 源。改如实保留插入符高度：真插入符（行高≥8px）通过过滤
            // 被优先采纳；退化点值（高 0，二十九修实锤的 (111,436,
            // 113,436) 类）依旧被滤，二十九修「切窗首键动效卡」防线
            // 不变。left/right/bottom 与原值逐字段一致（right=pt+w、
            // bottom=caret 底线），仅 top 从底线改为真顶——消费方全部
            // 用 left/bottom+4（不变），anchor_h/框外过滤 反而拿到真实
            // 行高。
            let w = (gi.rcCaret.right - gi.rcCaret.left).max(2);
            let mut pt_top = POINT {
                x: gi.rcCaret.left,
                y: gi.rcCaret.top,
            };
            let mut pt_bot = POINT {
                x: gi.rcCaret.left,
                y: gi.rcCaret.bottom,
            };
            if !windows::Win32::Graphics::Gdi::ClientToScreen(gi.hwndCaret, &mut pt_top).as_bool()
                || !windows::Win32::Graphics::Gdi::ClientToScreen(gi.hwndCaret, &mut pt_bot)
                    .as_bool()
            {
                return None;
            }
            let rc = RECT {
                left: pt_top.x,
                top: pt_top.y,
                right: pt_bot.x + w,
                bottom: pt_bot.y,
            };
            if in_workarea(&rc) { Some(rc) } else { None }
        };
        // 第一级：前台窗口线程的 caret（经典路径，带合法性过滤）
        let tid = GetWindowThreadProcessId(fg, None);
        let mut gi = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut gi).is_ok() {
            if let Some(rc) = caret_valid(&gi) {
                return Some(rc);
            }
        }
        // 【二十八修·开始菜单跟随】第二级：前台进程全线程 caret 扫描。
        // SearchHost（开始菜单）前台窗口是 CoreWindow，但搜索框 caret
        // 在同进程另一线程的输入宿主窗（XAML/WindowsInputHost）——只查
        // 前台窗口线程永远拿不到 → 锚点链全空 → 兜底 (12,12)（用户实锤
        // 「A 窗口打过字后开始菜单候选位置不对」）。枚举前台进程的所有
        // 线程逐个 GetGUIThreadInfo，找到 caret 非空且屏幕坐标在工作区
        // 内的第一个（开始菜单场景通常只有搜索框有 caret）。
        // 【三十四修·快照节流】CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD,0)
        // 是全系统线程表复制（数千线程，实测数十 ms）；无经典 caret 的
        // 宿主（SearchHost/UWP/跟打器）每键最多触发 3 次。200ms 内复用
        // 上次结果——打字期间 caret 连续帧间基本不动，缓存无损。
        let mut fg_pid: u32 = 0;
        GetWindowThreadProcessId(fg, Some(&mut fg_pid));
        if fg_pid != 0 {
            static LAST: std::sync::Mutex<(Option<std::time::Instant>, u32, Option<RECT>)> =
                std::sync::Mutex::new((None, 0, None));
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            let cached_hit =
                last.0.is_some() && last.1 == fg_pid && last.0.unwrap().elapsed().as_millis() < 200;
            if cached_hit {
                return last.2;
            }
            last.0 = Some(std::time::Instant::now());
            last.1 = fg_pid;
            last.2 = None;
            #[repr(C)]
            struct ThreadEntry32 {
                dw_size: u32,
                cnt_usage: u32,
                th32_thread_id: u32,
                th32_owner_process_id: u32,
                tp_base_pri: i32,
                tp_delta_pri: i32,
                dw_flags: u32,
            }
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> isize;
                fn Thread32First(snap: isize, entry: *mut ThreadEntry32) -> i32;
                fn Thread32Next(snap: isize, entry: *mut ThreadEntry32) -> i32;
                fn CloseHandle(h: isize) -> i32;
            }
            const TH32CS_SNAPTHREAD: u32 = 0x4;
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap != -1 {
                let mut te = ThreadEntry32 {
                    dw_size: std::mem::size_of::<ThreadEntry32>() as u32,
                    cnt_usage: 0,
                    th32_thread_id: 0,
                    th32_owner_process_id: 0,
                    tp_base_pri: 0,
                    tp_delta_pri: 0,
                    dw_flags: 0,
                };
                if Thread32First(snap, &mut te) != 0 {
                    loop {
                        // 【四十三修·自家进程线程 2026-09-22】WPS prometheus
                        // 分体架构实锤（探针+进程树）：键处理/单元格编辑在
                        // et.exe（本 DLL 宿主），可见框架窗属于 wps.exe——
                        // 插入符在**自家进程**的编辑线程上。一级查前台窗
                        // 线程（wps 框架）无 caret，二级只扫前台进程
                        // （wps.exe）线程同样扫不到 → WPS 表格里活插入符
                        // 恒 None、cell_trusted 永不点火（「WPS 表格候选
                        // 出得慢」的直接根因）。自家进程线程一并纳入扫描
                        //（GetGUIThreadInfo 只读安全；caret_valid 过滤照常）。
                        let own_pid = std::process::id();
                        if (te.th32_owner_process_id == fg_pid
                            || te.th32_owner_process_id == own_pid)
                            && te.th32_thread_id != tid
                        {
                            let mut gi2 = GUITHREADINFO {
                                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                                ..Default::default()
                            };
                            if GetGUIThreadInfo(te.th32_thread_id, &mut gi2).is_ok() {
                                // 【二十九修】同款合法性过滤：隐藏窗/任务栏
                                // 的残留 caret 一律不认（偶发掉任务栏根因）
                                if let Some(rc) = caret_valid(&gi2) {
                                    CloseHandle(snap);
                                    last.2 = Some(rc);
                                    return Some(rc);
                                }
                            }
                        }
                        if Thread32Next(snap, &mut te) == 0 {
                            break;
                        }
                    }
                }
                CloseHandle(snap);
            }
        }
        None
    }
}

const POLL_TIMER_ID: usize = 0x4846_5546; // 'HuFU'
const POLL_MS: u32 = 110;
/// 首帧稳定期一次性补显定时器（35ms 精确到点，不等轮询周期）
const FIRST_TIMER_ID: usize = 0x4846_5547; // 'HuFV'
const FIRST_FRAME_MS: u32 = 35;
/// 上屏跟随重查（一次性）：60ms ≈ 2-3 帧后宿主懒布局已稳定
const CARET_TIMER_ID: usize = 0x4846_5548; // 'HuFW'

/// 【三十八次修正·EXCEL6 编辑框锚 2026-09-12】WPS 表格单元格编辑态
/// 会出现独立的编辑框窗口（类名 EXCEL6，Excel 兼容类名，WPS 表格
/// 沿用；实测打字后 8→9 个子窗，rect=被点单元格）。这是不依赖
/// GetTextExt 布局的真实格位——换格打字时 GetTextExt 持续返回上一
/// 格旧值（用户实锤「格 1 准、格 2/3 不准」），EXCEL6 却立即出现在
/// 新格 → 首段锚优先取它。上屏后编辑框关闭（窗口消失），后续段
/// 自然回退 GetTextExt 链。
static EXCEL6_HIT: AtomicIsize = AtomicIsize::new(0);

unsafe extern "system" fn excel6_enum_proc(h: HWND, _l: LPARAM) -> BOOL {
    let mut cn = [0u16; 16];
    let n = unsafe { GetClassNameW(h, &mut cn) };
    if n == 6 {
        let s: String = String::from_utf16_lossy(&cn[..6]);
        if s == "EXCEL6" {
            EXCEL6_HIT.store(h.0 as isize, AtomicOrdering::Relaxed);
            return BOOL(0); // 找到即停
        }
    }
    BOOL(1)
}

/// 前台 WPS 表格的单元格编辑框锚（递归枚举子窗，编辑态才有）。
/// 【三十四修·宿主门】原版对所有宿主每帧跑 EnumChildWindows 递归全子
/// 窗枚举（每子窗一次 GetClassNameW）——记事本/跟打器/QQ 等用不到
/// EXCEL6 的宿主白付这项成本（逐提交审计表b 最大固定新增）。改：仅
/// 前台进程名含 excel/wps/et 时才枚举（OnceLock 缓存判定）。
/// 【九十二修·焦点窗矩形 2026-09-25】前台线程焦点窗的屏幕矩形。
/// WPS 表格上唯一无条件成立的真值判据源：活插入符在 Qt 自绘光标宿主
/// 结构性缺失（九十修插桩实锤 seg1sel 39 帧 live=[] 全空），而
/// GetTextExt/selection 都会返回跨标签/页面坐标垃圾——只有「真值必
/// 落在焦点窗矩形内」恒成立（垃圾坐标系必在外）。
fn focus_window_rect() -> Option<RECT> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return None;
        }
        let tid = GetWindowThreadProcessId(fg, None);
        let mut gi = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut gi).is_ok() && !gi.hwndFocus.0.is_null() {
            let mut r = RECT::default();
            if GetWindowRect(gi.hwndFocus, &mut r).is_ok() && r.right > r.left {
                return Some(r);
            }
        }
        None
    }
}

/// 【七十六修 2026-11-14·物理坐标护栏】GetWindowRect / ClientToScreen 的返回
/// 值随「调用线程的 DPI 感知上下文」而变：unaware 线程拿到 96DPI 虚拟化坐标
/// （125% 下 = 物理/1.25），per-monitor 线程拿到物理像素。训练器的锚查询有
/// 两个触发源（按键帧走编辑器 UI 线程、60ms/定时重查帧走定时器线程），上下文
/// 不一致时同一个 2×2 宿主的 rect 会在物理 (250,342) 与虚拟化 (200,274) 之间
/// 逐帧翻，候选窗的 y 稳定锁再把它放大成整行 68px 上下跳（trace 实锤
/// `cw2: GEO y=348` 与 `y=280` 交替）。护栏 = 查询期间强制 PER_MONITOR_AWARE_V2，
/// 退出即恢复原上下文。
struct PhysDpiGuard(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT);

impl PhysDpiGuard {
    fn new() -> Self {
        unsafe {
            Self(windows::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(
                windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            ))
        }
    }
}

impl Drop for PhysDpiGuard {
    fn drop(&mut self) {
        unsafe {
            windows::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(self.0);
        }
    }
}

/// 当前线程 DPI 感知上下文标签（unaware/system/pmv1/pmv2），仅供 trace 取证。
fn dpi_ctx_tag() -> &'static str {
    use windows::Win32::UI::HiDpi::*;
    let c = unsafe { GetThreadDpiAwarenessContext() };
    if c == DPI_AWARENESS_CONTEXT_UNAWARE {
        "unaware"
    } else if c == DPI_AWARENESS_CONTEXT_SYSTEM_AWARE {
        "system"
    } else if c == DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE {
        "pmv1"
    } else if c == DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 {
        "pmv2"
    } else if c == DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED {
        "unaware-gdi"
    } else {
        "other"
    }
}

/// RECT 选项的 trace 文本（`(l,t,r,b)` 或 `-`）。
fn rect_tag(r: Option<RECT>) -> String {
    match r {
        Some(x) => format!("({},{},{},{})", x.left, x.top, x.right, x.bottom),
        None => "-".to_string(),
    }
}

/// 【七十六修·训练器锚缓存】只缓存「焦点宿主窗矩形」这一种（物理坐标）锚：
/// 宿主取不到的个别帧沿用上一帧真值，绝不回落到其它坐标空间的来源，避免
/// 125% 下逻辑/物理混用造成的整行跳动。1.5s 过期（换焦点/换行太久不回放）。
static LAST_TRAINER_ANCHOR: std::sync::Mutex<Option<(RECT, std::time::Instant)>> =
    std::sync::Mutex::new(None);

fn excel6_anchor() -> Option<RECT> {
    unsafe {
        // 宿主门：前台进程名判定，进程级 OnceLock 缓存。
        static HOST_OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let ok = *HOST_OK.get_or_init(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
                .map(|n| {
                    let nl = n.to_lowercase();
                    // excel.exe / wps.exe / et.exe（WPS 表格）——et 用
                    // 前缀+点号防误命中（notepad 含 "et"）。
                    nl.contains("excel") || nl.contains("wps") || nl.starts_with("et.")
                })
                .unwrap_or(false)
        });
        if !ok {
            return None;
        }
        // 【八十八修补·焦点窗直查 2026-09-25】WPS 12.1 实锤（八十八修
        // 验证轮 trace + 窗口树探针）：单元格编辑框 EXCEL6 编辑态存在
        //（GUITHREADINFO 焦点窗 96 帧实锤）却**不在主窗子窗树**——
        // 下方 EnumChildWindows 恒空 → excel6_anchor 恒 None → 八十八修
        // seg1 播种几何门永不武装（垃圾锚照旧零日志采纳）。新增直查：
        // 前台线程焦点窗类名 == EXCEL6 且可见 → 直接取其窗口矩形
        //（与 candwin2「锚对照」观测同源）。类名严格等值，EXCEL7（表
        // 格视图）不误入。
        {
            let fg0 = GetForegroundWindow();
            if !fg0.0.is_null() {
                let tid = GetWindowThreadProcessId(fg0, None);
                let mut gi = GUITHREADINFO {
                    cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                    ..Default::default()
                };
                if GetGUIThreadInfo(tid, &mut gi).is_ok() && !gi.hwndFocus.0.is_null() {
                    let mut cn = [0u16; 16];
                    let n = GetClassNameW(gi.hwndFocus, &mut cn);
                    if n == 6 && String::from_utf16_lossy(&cn[..6]) == "EXCEL6" {
                        // 【四十二修·可见性门】同款语义：框不可见=焦点不在
                        // 表格编辑态，返回 None 不参与过滤与兜底。
                        if IsWindowVisible(gi.hwndFocus).as_bool() {
                            let mut r = RECT::default();
                            if GetWindowRect(gi.hwndFocus, &mut r).is_ok() && r.right > r.left {
                                return Some(r);
                            }
                        }
                        return None;
                    }
                }
            }
        }
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return None;
        }
        EXCEL6_HIT.store(0, AtomicOrdering::Relaxed);
        let _ = EnumChildWindows(fg, Some(excel6_enum_proc), LPARAM(0));
        let hit = EXCEL6_HIT.load(AtomicOrdering::Relaxed);
        if hit == 0 {
            return None;
        }
        let hcell = HWND(hit as *mut _);
        // 【四十二修·可见性门】WPS 多标签（表格+文档同进程同主窗）：
        // 表格标签的 EXCEL6 框是主窗子窗，当前显示文档标签时框被隐
        // 藏——但 EnumChildWindows 不筛可见性，旧版恒命中，L3238 框
        // 外过滤把文档锚（离框几百 px）当"换格滞后"钉到表格框=候选
        // 跳到表格单元（用户实锤：表格打字→回文档打字→两位置按一
        // 键一跳）。框不可见=焦点不在表格标签：返回 None，不参与过
        // 滤与兜底。表格编辑态框可见，行为不变。
        if !IsWindowVisible(hcell).as_bool() {
            return None;
        }
        let mut r = RECT::default();
        if GetWindowRect(hcell, &mut r).is_ok() {
            return Some(r);
        }
        None
    }
}
const CARET_RECHECK_MS: u32 = 60;

/// 武装首帧补显定时器（update_ui 的 suppress 分支调用；与 poll 窗口
/// 同线程——TSF 回调线程，SetTimer 亲和无虞。重复调用同 id=重置）。
fn arm_first_frame_timer() {
    let h = poll_hwnd_now();
    if h != 0 {
        unsafe {
            let _ = SetTimer(HWND(h as *mut _), FIRST_TIMER_ID, FIRST_FRAME_MS, None);
        }
    }
}

/// 武装上屏跟随重查定时器（update_ui 的 CommitAndRepreedit 分支调用；
/// 与 poll 窗同线程。重复调用同 id=重置，幂等）。
fn arm_caret_recheck_timer() {
    let h = poll_hwnd_now();
    if h != 0 {
        unsafe {
            let _ = SetTimer(HWND(h as *mut _), CARET_TIMER_ID, CARET_RECHECK_MS, None);
        }
    }
}

// 【四十六修·多标签宿主轮询线程化 2026-10-29】Win11 记事本等每个
// 标签/窗口独立线程各自激活 TIP——原全局单例 poll 窗只服务首线程：
// 标签 2+ 的首帧抑制补显/皮肤重绘/残留兜底/上屏重查全部失灵，且
// 切输入法检测读了别线程的 thread_mgr 误冲销（用户实锤候选卡）。
// 改为每 TSF 线程一个 message-only 轮询窗 + 各自 Shared（同线程
// COM 语义不变；线程退出窗随线程销毁）。
thread_local! {
    static POLL_HWND_TL: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    // Shared 含 COM 接口指针（NonNull）非 Send/Sync——thread_local
    // 无跨线程访问，无需 unsafe wrapper。
    static POLL_SHARED_TL: std::cell::RefCell<Option<SharedRef>> =
        const { std::cell::RefCell::new(None) };
    static POLL_IN_TICK_TL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
fn poll_hwnd_now() -> isize {
    POLL_HWND_TL.with(|h| h.get())
}
static POLL_TICKS: AtomicIsize = AtomicIsize::new(0);

pub(crate) fn state_sig(state: &serde_json::Value) -> String {
    let texts: Vec<String> = state
        .get("candidates")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .map(|c| {
                    c.get("text")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string()
                })
                .collect()
        })
        .unwrap_or_default();
    let sel = state.get("selected").and_then(|v| v.as_u64()).unwrap_or(0);
    // 【2026-09-11 签名扩展】中英态/辅助提示纳入签名：外部改模式
    //（设置页、管道 toggle）无按键时，原签名（候选+选中）不变 →
    // poll 去重跳过 update_ui → 语言栏指示牌永不刷新（实测定格）。
    let zh = state
        .pointer("/chinese")
        .or_else(|| state.pointer("/state/chinese"))
        .and_then(|v| v.as_bool());
    let aux = state.get("aux").and_then(|v| v.as_str()).unwrap_or("");
    // 【T8 陈旧帧根治 2026-10-07】raw（编码段）纳入签名：上屏后的尾
    // 巴预测与再打同码的组词态**候选文本可完全相同**（尾巴=该码全
    // 表）→ 签名不变 → poll 永不重画 → 陈旧 raw='' 尾巴帧挂在一个
    // raw='uru' 的组词会话上；调频帧画真相=「编码冒出来+框挪一下」
    //（trace 实锤：点击前帧宽 342 无码，调频帧 393 带码）。raw 入签
    // 名后组词首拍即重画，显示恒等于会话真相，调频帧无从翻脸。
    let raw = state.get("raw").and_then(|v| v.as_str()).unwrap_or("");
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}",
        texts.join("\u{1}"),
        sel,
        zh.map(|b| b as u8).unwrap_or(2),
        aux,
        raw, state["page"], state["page_count"], state["candidate_ui"]["version"]
    )
}

extern "system" fn poll_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // WM_TIMER=0x0113（此前笔误 273=WM_COMMAND，tick 永不触发）
    if msg == 0x0113 {
        let id = wparam.0 as usize;
        if id == POLL_TIMER_ID {
            poll_tick();
            return LRESULT(0);
        }
        if id == FIRST_TIMER_ID {
            // 首帧补显到点：一次性触发即撤（防空转）
            unsafe {
                let _ = KillTimer(hwnd, FIRST_TIMER_ID);
            }
            poll_tick();
            return LRESULT(0);
        }
        if id == CARET_TIMER_ID {
            // 上屏跟随重查到点：一次性。拉当前引擎态强制走一遍 update_ui
            //（同文本 SetPreedit 重跑组段会话 → query_caret 双查此时拿到
            // 稳定后的新行框 → 候选窗以最新插入点重新定位——懒布局宿主
            // 上屏帧的旧行框滞留由此消除）。
            unsafe {
                let _ = KillTimer(hwnd, CARET_TIMER_ID);
            }
            let shared = POLL_SHARED_TL.with(|s| s.borrow().clone());
            if let Some(shared) = shared {
                {
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.caret_recheck_due = false;
                    // 【三十六修】五十六修「重查重立段」（hupo_reseg 置位
                    // →段内带守卫重查 selection）从未实现——旗标只写零
                    // 读已删。本 timer 现存作用=caret_force 强制重查。
                    // 到点强制重查：置 caret_force（SetPreedit 段内查询
                    // 无条件跑——上屏跟随与 Chromium 跨帧竞态自愈共用）。
                }
                if let Some(state) = crate::ipc::state_request() {
                    {
                        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                        sync_keymaps(&mut g, &state);
                    }
                    let raw_empty = state
                        .get("raw")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .is_empty();
                    // 【QQ 首键滞后·重查门修 2026-10-08】QQ 组段期引擎态
                    // raw 可为空（显示层合成遮蔽，trace 实锤 872ms 重查被
                    // 静默跳过、自愈全凭 140ms poll 碰巧）——候选非空（组
                    // 段活跃）时也放行重查；上屏跟随（raw 空+候选空=闲时）
                    // 语义不变。
                    let cands_empty = state
                        .get("candidates")
                        .and_then(|v| v.as_array())
                        .map(|a| a.is_empty())
                        .unwrap_or(true);
                    if !raw_empty || !cands_empty {
                        // 【小窗期间主线程跳过 2026-09-12 十一修】补显
                        // timer 走主线程——小窗打开时词框线程在渲染，
                        // 主线程此刻 update_ui 会用旧 session 状态画
                        // 主文档候选（用户实测残留窗「这是正常的候选」）。
                        if crate::addword::is_open() && !crate::addword::in_window_thread() {
                            return LRESULT(0);
                        }
                        // 候选签名不参与判断（内容没变也要移动位置）
                        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                        g.cand_sig_last = String::new();
                        drop(g);
                        let _ = update_ui(shared, String::new(), state);
                    }
                }
            }
            return LRESULT(0);
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub(crate) fn poll_arm(shared: &SharedRef) {
    // 【四十六修】每线程一窗（多标签宿主各自服务）；已武装即幂等返回
    if poll_hwnd_now() != 0 {
        return;
    }
    POLL_SHARED_TL.with(|s| *s.borrow_mut() = Some(shared.clone()));
    let cls: Vec<u16> = "HuFuPollWnd".encode_utf16().chain([0]).collect();
    let name: Vec<u16> = "hufu-poll".encode_utf16().chain([0]).collect();
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(poll_wndproc),
            lpszClassName: PCWSTR(cls.as_ptr()),
            hInstance: HINSTANCE(std::ptr::null_mut()),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            // 已注册（重复激活）忽略
        }
        let h = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(cls.as_ptr()),
            PCWSTR(name.as_ptr()),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            HWND_MESSAGE, // message-only：不可见、不收桌面消息
            None,
            HINSTANCE(std::ptr::null_mut()),
            None,
        );
        if let Ok(h) = h {
            if !h.0.is_null() {
                let _ = SetTimer(h, POLL_TIMER_ID, POLL_MS, None);
                POLL_HWND_TL.with(|c| c.set(h.0 as isize));
                diag_note("poll: 轮询窗已武装（140ms，本线程）");
            }
        }
    }
}

/// 前台窗口进程是否与本 DLL 宿主同应用族（同一安装目录）。
/// WPS 多进程架构：编辑在 wpspdf.exe、前台窗属于 wps.exe——两者
/// exe 同目录。同族不当「他进程」（poll 残留兜底不收窗）。
fn fg_exe_lower(pid: u32) -> Option<String> {
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return None;
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
                .is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]).to_lowercase())
    }
}

/// 【双候选窗修复 2026-09-11】前台进程是否 UWP 框架族（打包应用/
/// ApplicationFrameHost/搜索宿主）。原「打包宿主一律豁免他进程收窗」
/// 太宽：notepad 打完字切到普通应用（Typora 等），notepad 的 owned
/// 窗既收不到失焦回调（UWP 焦点通知不可靠）也不被 poll 收——残留
/// 第二个候选窗且内容还跟着引擎刷新（用户实测「两个候选框都生效，
/// 分别在两个主体里」）。收紧：豁免仅当前台进程仍是 UWP 框架族
/// （Store 打字时前台=ApplicationFrameHost，pid 永远≠内容进程，
/// 不豁免会把正在打字的候选误收——原 Store 只闪一下的教训）；
/// 前台是普通桌面应用=真离开了，照收残留。
fn fg_is_uwp_frame(pid: u32) -> bool {
    match fg_exe_lower(pid) {
        Some(p) => {
            p.contains("\\windowsapps\\")
                || p.contains("\\systemapps\\")
                || p.ends_with("\\applicationframehost.exe")
        }
        None => true, // 查不到（权限/竞态）——保守豁免，不误收
    }
}

fn fg_same_app_dir(pid: u32) -> bool {
    let Some(fg_path) = fg_exe_lower(pid) else {
        return false;
    };
    let fg_dir = std::path::PathBuf::from(fg_path)
        .parent()
        .map(|p| p.to_path_buf());
    // 【大小写统一 2026-09-12 WPS 被挡根因】fg 路径经 fg_exe_lower 已
    // 小写化，current_exe 保持原样（`Kingsoft\WPS Office` vs `kingsoft/
    // wps office`）——WPS 多进程同 exe（前台 wps.exe ≠ 打字 wps.exe
    // 实例）同目录豁免失效，poll 每拍收窗：候选「闪现一下就被挡/消
    // 失、新键入又闪现」（notes 实锤收窗日志）。两侧统一小写比较。
    let my_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .map(|p| p.to_string_lossy().to_lowercase());
    let fg_dir = fg_dir.map(|p| p.to_string_lossy().to_lowercase());
    match (fg_dir, my_dir) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// 【三十四修·死代码清理】i_am_launcher() 已删：三十九修勘误后不再
/// 参与拦截、全库零调用（保留诊断价值由 git 历史承担）。

/// 【三十九次修正·show 级焦点守卫】本进程是否有资格显示候选窗：
/// 前台=本进程，或同应用族（WPS 全家同目录：et.exe 打字会话的前台
/// 是 wps.exe 框架窗），或 UWP 框架。在 candwin2::show 入口调用。
///（et.exe 是表格真实宿主，不做启动器排除。）
// 【T3-e 2026-11-07】host_may_show 慢路径每次 6-10 syscall（GetGUIThreadInfo
// + OpenProcess/QueryFullProcessImageNameW×2 + current_exe 等）且 show
// 每键都调——小容量结论缓存：键=(前台 hwnd, pid)（窗口销毁/进程退出后
// 句柄被复用会换 pid，自然失配；同 pid 竞态由 2s TTL 兜底）；容量 32
// 满即整表清空。宁浅勿深：不做类名校验等复杂结构。
struct MayShowEntry {
    fg: usize,
    pid: u32,
    verdict: bool,
    at: std::time::Instant,
}
static MAY_SHOW_CACHE: std::sync::Mutex<Vec<MayShowEntry>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn host_may_show() -> bool {
    // 【二十四修·冒烟豁免】hufu-tsf-smoke 自测进程设置 HUFU_TSF_SMOKE=1：
    // 前台焦点门只对生产宿主有意义（无控制台的测试进程前台判定随机
    // 翻脸——本会话实测 [12] 放行、2 秒后 [18] 全拦）。冒烟显式豁免。
    // 【T3-d 2026-11-07】env 查询改进程内缓存（口径不变）。
    if smoke_env() {
        return true;
    }
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return true; // 查不到前台不拦（保守放行）
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        if pid == std::process::id() {
            return true;
        }
        // 【T3-e 2026-11-07】结论缓存命中：同前台窗连续打字零 syscall。
        // 【防回归修复(09-reg P2) 2026-11-07】TTL 并入 find 谓词：旧写法
        // 恒命中最旧过期条目→过期即永久 miss（每键全价 syscall+重复
        // push，比无缓存更差）直到 32 条满清空。
        if let Ok(c) = MAY_SHOW_CACHE.lock() {
            if let Some(e) = c.iter().find(|e| {
                e.fg == fg.0 as usize
                    && e.pid == pid
                    && e.at.elapsed() < std::time::Duration::from_millis(2000)
            }) {
                return e.verdict;
            }
        }
        let verdict = host_may_show_slow(pid);
        if let Ok(mut c) = MAY_SHOW_CACHE.lock() {
            c.retain(|e| !(e.fg == fg.0 as usize && e.pid == pid));
            if c.len() >= 32 {
                c.clear(); // 容量逐出：整表清空（浅结构，重建成本可忽略）
            }
            c.push(MayShowEntry {
                fg: fg.0 as usize,
                pid,
                verdict,
                at: std::time::Instant::now(),
            });
        }
        verdict
    }
}

/// 慢路径（缓存 miss 时）：WebView2 焦点归属 + UWP 框架族 + 同目录族
/// 判定——原 host_may_show 尾部原样搬入，语义零改动。
/// 【T3-e 2026-11-07】每键 6-8 syscall 只付在缓存 miss 的那一拍。
unsafe fn host_may_show_slow(pid: u32) -> bool {
    // 【WebView2 宿主放行 2026-11】Tauri/Electron(WebView2) 应用
    //（爱跟打/花笺等，用户实锤「能打字不显候选」）：TSF DLL 载在
    // msedgewebview2.exe 子进程，而顶层前台窗属于宿主主进程
    //（爱跟打.exe）——前台 pid 恒不等=候选窗被本门拦死（键照吃、
    // 文字照上，仅不显窗）。键盘焦点真值=GetGUIThreadInfo(0).
    // hwndFocus：焦点窗在本进程=本进程就是活跃输入宿主，放行。
    // 失焦残留收窗语义不变——焦点移走后 hwndFocus 归属即变，
    // 照拦（双候选窗修复的前提不破）。
    #[repr(C)]
    struct GTI4 {
        cb: u32,
        flags: u32,
        hwnd_active: windows::Win32::Foundation::HWND,
        hwnd_focus: windows::Win32::Foundation::HWND,
        hwnd_capture: windows::Win32::Foundation::HWND,
        hwnd_menu_owner: windows::Win32::Foundation::HWND,
        hwnd_move_size: windows::Win32::Foundation::HWND,
        hwnd_caret: windows::Win32::Foundation::HWND,
        rc_caret: windows::Win32::Foundation::RECT,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetGUIThreadInfo(tid: u32, gi: *mut GTI4) -> i32;
    }
    let mut gi4 = GTI4 {
        cb: std::mem::size_of::<GTI4>() as u32,
        flags: 0,
        hwnd_active: windows::Win32::Foundation::HWND(std::ptr::null_mut()),
        hwnd_focus: windows::Win32::Foundation::HWND(std::ptr::null_mut()),
        hwnd_capture: windows::Win32::Foundation::HWND(std::ptr::null_mut()),
        hwnd_menu_owner: windows::Win32::Foundation::HWND(std::ptr::null_mut()),
        hwnd_move_size: windows::Win32::Foundation::HWND(std::ptr::null_mut()),
        hwnd_caret: windows::Win32::Foundation::HWND(std::ptr::null_mut()),
        rc_caret: windows::Win32::Foundation::RECT::default(),
    };
    if GetGUIThreadInfo(0, &mut gi4) != 0 && !gi4.hwnd_focus.0.is_null() {
        let mut fpid = 0u32;
        GetWindowThreadProcessId(gi4.hwnd_focus, Some(&mut fpid));
        if fpid == std::process::id() {
            return true;
        }
    }
    if host_is_uwp_family() && !host_is_searchhost() && fg_is_uwp_frame(pid) {
        return true;
    }
    if fg_same_app_dir(pid) {
        return true;
    }
    false
}

/// 【三十五修】收起本进程候选窗（含沉浸式两通道）——供两处复用：
/// ①前台他进程残留兜底（原内联逻辑抽出）；②非输入宿主进程的闪窗
/// 收拾（双实例闪窗修复）。锁外执行 COM/IPC（EndUIElement 回宿主、
/// cand_hide 走同步管道——持 shared 锁做会卡键路径，参照
/// ui_element_show 的先 drop 再调姿势）。
fn poll_collapse_stale(shared: &SharedRef) {
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    // 【有编码不消失 2026-09-16】编码在手（raw_last 非空）不收窗——
    // 用户拍板不变量「只要有编码就不准消失」（mine 判定的 composition
    // 竞态兜底：组段句柄丢失但编码仍显示中的窗口）。
    // 【二十一修·双源判定】raw_last 是 DLL 本地缓存，server 组段被
    // 外部清掉/空帧丢失时它是孤儿——孤儿把本拦截变成永久显示（30ms
    // 快打竞态实锤：候选永存）。server 侧 raw 也连续空超 800ms =
    // 孤儿，解除保护照常收窗（正常打字 server 几十 ms 内必有 raw，
    // 800ms 阈值不会误伤「思考中编码在手」的真场景）。
    if !g.raw_last.is_empty() {
        let orphan = g
            .srv_raw_empty_since
            .is_some_and(|t| t.elapsed() > std::time::Duration::from_millis(800));
        if !orphan {
            return;
        }
        diag_note("poll: 孤儿编码（server 侧已空>800ms）→ 解除不消失保护，收窗");
    }
    let mut any_visible = false;
    if let Some(c) = g.cand2.as_mut() {
        any_visible |= c.is_visible();
        // 【动效·stale 不续期】hide_stale：停留钟在身不动（照走），
        // 无钟才起臂——这里 110ms 轮询反复调，用 hide() 会把停留钟
        // 无限重臂=永不退场。
        c.hide_stale();
    }
    let ui_active = g.cand_ui_active;
    let ui_host_draws = g.cand_ui_host_draws;
    let ui_id = g.cand_ui_id;
    let mgr = if ui_active && ui_host_draws {
        g.thread_mgr.as_ref().and_then(|tm| {
            tm.cast::<windows::Win32::UI::TextServices::ITfUIElementMgr>()
                .ok()
        })
    } else {
        None
    };
    g.cand_ui_active = false;
    drop(g);
    if ui_active {
        if ui_host_draws {
            if let Some(m) = &mgr {
                let _ = unsafe { m.EndUIElement(ui_id) };
                diag_note("poll: 收起 → EndUIElement");
            }
        } else {
            let _ = crate::ipc::call(&serde_json::json!({"op": "cand_hide"}));
            diag_note("poll: 收起 → srv cand_hide");
        }
    }
    if any_visible {
        diag_note("poll: 非输入宿主/前台他进程 → 收起候选窗（三十五修）");
    }
}

fn poll_tick() {
    // 重入保护（update_ui 过程中不会再泵本消息，双保险）。
    // 【四十六修】改线程局部：多标签宿主各线程的 poll 并发合法，
    // 全局互斥会互相丢拍。
    if POLL_IN_TICK_TL.with(|f| f.replace(true)) {
        return;
    }
    let _guard = scopeguard_release();
    // 【交互收场自愈·poll 路 2026-10-12】dispatch 键入口的自愈在键路已
    // 死（候选窗左键把 TSF 焦点抖成 NULL——IME sink 不再收键）时永远等
    // 不到第一键（BUG① 左键路径用户实锤：空格/选重全无反应只剩字母）。
    // poll 窗与 dispatch 同线程（窗口线程亲和）——每拍顺手执行挂起的
    // 自愈：焦点复活+锚点补探不再依赖键路（≤140ms 到达，人手速之外）。
    // 【菜单期也跑 2026-10-12 二次】菜单 owner 抢前台瞬间宿主杀组段
    //（虚线立刻没了）——菜单模态循环也泵定时器，此刻即复活（焦点归
    // 位自带菜单闸不抢）；渲染独占保护不受影响（本块不渲染）。
    {
        let sp = POLL_SHARED_TL.with(|s| s.borrow().clone());
        if let Some(s) = sp {
            cand_interact_recover_pending(&s);
        }
    }
    // 【2026-11-02 复审】caps 急停旗标（caps-no-hook）原先只在 ime_switch_abort
    // 里刷新，钩子装上后没有周期调用者 → 急停文件建了也不生效。这里挂到
    // 已有的 poll 节拍（约 110ms，内部还有 1s 节流），文件 IO 仍不在 LL 回调里。
    // 延迟挂载兜底：Activate 时无文档焦点 → 等 OnSetFocus；宿主有可编辑焦点
    // 却不发焦点事件（或焦点事件被吞）就永远挂不上 ⇒ 该进程完全打不出中文。
    // poll 每 500ms 复查：TSM 一旦报出文档焦点，就按与 OnSetFocus 相同的
    // 判据补挂（try_advise_deferred；硬画像复检 + 软判定 caret_evidence）。
    {
        let sp = POLL_SHARED_TL.with(|s| s.borrow().clone());
        if let Some(shared) = sp {
            {
                let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                caps_snap_refresh(&g);
            }
            if DEFER_ADVISE.with(|c| c.get()) && !SINK_ADVISED.with(|c| c.get()) {
                let now = raw_fs_cache_now_ms();
                if now.saturating_sub(DEFER_TRY_MS.with(|c| c.get())) >= 500 {
                    DEFER_TRY_MS.with(|c| c.set(now));
                    let _ = try_advise_deferred(&shared, true);
                }
            }
        }
    }
    // 【候选窗焦点矫正·记忆 2026-10-12】每拍记忆前台宿主编辑窗（本
    // 输入法窗口不记）——交互收场 SetFocus 归位用。只读 GUIThreadInfo
    // +类名，无锁无管道，零扰动。
    win32_host_focus_remember();
    // 【右键调频·单写者 2026-10-07】免死金牌期内（含收场 1200ms 宽限）
    // poll 整拍跳过：调频帧是唯一渲染者。此前 poll 在宽限内带着重查
    // 的光标锚+编码段再画一帧（=「编码又出现/框又动」的第二写者）。
    if crate::candwin2::cand_menu_open() {
        return;
    }
    // 【加词小窗独占渲染 2026-09-12】小窗打开期间，主线程（本 poll）
    // 跳过——cand2/D2D 上下文是进程级单例，小窗线程的 dispatch 渲染
    // 与主线程 poll 渲染交错会污染 D2D/DWrite 状态（用户实测词框候选
    // 「右边字缺且持续」：宽度/裁剪按旧布局渲染后不再修正）。小窗期
    // 间 server session 归词框用，主线程无组段无需刷新；小窗关闭后
    // 本 poll 自然恢复。
    if crate::addword::is_open() && !crate::addword::in_window_thread() {
        return;
    }
    // 【首键延迟优化·候选窗预热 2026-09-14】首键 110ms 实测大头=
    // 候选窗冷创建（DComp 设备+DWrite 系统字体集首次加载；引擎
    // 全链仅 1ms、热显示 2ms）。poll 窗与 TSF dispatch 同线程（窗口
    // 线程亲和正确）：闲拍顺手把窗建好（隐藏态不显示），首键直接
    // show。进程生命周期只发生一次。
    {
        let sp = POLL_SHARED_TL.with(|s| s.borrow().clone());
        if let Some(s) = sp {
            let (none, dead, busy) = {
                let g = s.lock().unwrap_or_else(|e| e.into_inner());
                (g.cand2.is_none(), g.cand2_dead, g.cand2_busy)
            };
            // 【预热排除打包宿主 2026-09-16】SearchHost（开始菜单）/UWP
            // 沙盒进程的候选窗走 OWNED 分层窗（new_owned）或 server 代画
            // ——闲拍预热的是普通 DComp 窗，建进 SearchHost 后 OWNED 分支
            // 见 cand2=Some 直接复用（沙盒里 D3D/锚点异常=「开始菜单候选
            // 跑右上角」实锤）。打包宿主不预热，保持 1.5.9 行为：首需时
            // new_owned。
            if none && !dead && !busy && !crate::addword::is_open() && !host_is_packaged() {
                match CandidateWindowV2::new() {
                    Some(v2) => {
                        let mut g = s.lock().unwrap_or_else(|e| e.into_inner());
                        if g.cand2.is_none() {
                            g.cand2 = Some(v2);
                            diag_note("preheat: 候选窗预热完成（闲拍冷创建挪出首键路径）");
                        }
                    }
                    None => {}
                }
            }
        }
    }
    // 【打字期静默】500ms 内有按键 → 键路径在活跃，poll 只会抢管道
    // /抢锁（键请求被队头阻塞的温床）。跳过本拍。
    // 【回归修复 2026-09-08】首帧抑制的 35ms 补显走 poll 路径——
    // 打字期全静默把补显也饿死（用户实测「没有候选框」：连打期间
    // suppress_pending 永不消费）。豁免：待补显/上屏重查/皮肤重绘
    // 在身时 poll 必须跑（跑一拍消费掉标志后恢复静默）。
    // 【三十五修·双实例闪窗 2026-09-13】WPS 全家（wps.exe 框架/文字 +
    // et.exe 表格）各自加载本 DLL、各持候选窗。同应用族豁免
    // （fg_same_app_dir）保住了"打字进程不被误收"，但**另一个进程**
    // 的 poll 仍按全局候选签名刷窗/补显——两窗各画各的锚在屏上交替
    // 闪（用户实锤"WPS 里候选位置很跳"；trace：前台 wps.exe 打字时
    // et.exe 同时跑「首帧抑制→补显」46 次/刷新 140 次）。刷窗资格
    // 收紧为"本进程是当前输入宿主"：近 2s 有键或组段活着；否则只收
    // 残留窗后跳过本拍（残留收起复用下方兜底逻辑，抽 poll_collapse）。
    {
        let sp = POLL_SHARED_TL.with(|s| s.borrow().clone());
        if let Some(s) = sp {
            let (busy, owes, mine) = {
                let g = s.lock().unwrap_or_else(|e| e.into_inner());
                let busy = g.last_key_at.is_some_and(|t| t.elapsed().as_millis() < 500);
                let owes = g.suppress_pending || g.caret_recheck_due || g.skin_repaint;
                let mine = g
                    .last_key_at
                    .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(2))
                    || g.composition.is_some();
                // 【四十六修·撤除前景键轮询检测 2026-10-29】四十五修在
                // 此加过「组段在身 + ITfKeystrokeMgr::GetForeground 非
                // 自己 → 冲销」兜底——多标签宿主（Win11 记事本第二窗口
                // 独立线程）实测该查询在正常打字中会瞬时返回别的 CLSID
                //（两次实锤：首段组段 200ms 内假阳性冲销，用户输入丢
                // 失「首编录入失效」）。真实切输入法由 langsink（跨进程
                // 广播实测可达）+ Deactivate + OnSetFocus 三路覆盖，此
                // 兜底弊大于利，整体撤除。
                (busy, owes, mine)
            };
            if busy && !owes {
                return;
            }
            if !mine {
                // 【语言栏缓存修复 2026-11】空闲进程（近 2s 无键、无组段）
                // 也要刷方案清单缓存——原实现 refresh 只在「mine」路径执行，
                // 没打字过的进程右键指示符永远空菜单/旧 ✓。5s 节流在
                // refresh 内部，空闲进程也只是一轮一个管道 schemas 调用。
                crate::langbar::refresh_schemas_cache();
                refresh_idle_keymaps(&s);
                poll_collapse_stale(&s);
                return;
            }
        }
    }
    let n = POLL_TICKS.fetch_add(1, AtomicOrdering::Relaxed);
    if n < 3 {
        diag_note(&format!("poll: tick #{} 开始", n + 1));
    }
    // 【语言栏缓存 2026-09-11】方案清单/音效快照在 poll 线程刷新
    //（5s 节流）——右键菜单 msctf 回调里零管道。
    crate::langbar::refresh_schemas_cache();
    let shared = POLL_SHARED_TL.with(|s| s.borrow().clone());
    let Some(shared) = shared else { return };
    // 【残留兜底】前台窗口属于别的进程（宿主失焦：切到别的应用打字、
    // 开始菜单/UWP 宿主关闭）→ 收起本进程候选窗并跳过本帧刷新。
    // 组段会话不动（切回原宿主 poll 恢复显示）；正常显示期前台必然
    // 是本进程宿主（候选窗自身不抢焦点）。OnSetFocus(false) 是同步
    // 路径，这里是 140ms 兜底——个别宿主关闭时键盘 sink 回调不触发。
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.0.is_null() {
            let mut pid = 0u32;
            GetWindowThreadProcessId(fg, Some(&mut pid));
            // 【UWP 豁免】Store 等 UWP 的可见窗口属于框架进程
            // ApplicationFrameHost（pid≠内容进程）——前台判据会把
            // 正在打字的 UWP 误判成「他进程」→ 候选闪现即被收
            //（用户实测 Store 候选只闪一下）。SearchHost 例外：它
            // 的前台窗属于自己（打字时 pid==我，不触发）；开始菜单
            // 关闭后前台离开才需要兜底收残留——不能豁免。
            // 【同应用族豁免 2026-09-06】WPS 多进程架构：编辑上下文
            // 在 et.exe（表格宿主，本 DLL 进程），前台框架窗口属于
            // wps.exe（pid≠我、非 UWP）——原判据把正在打字的 WPS
            // 误判成「他进程」，40ms 轮询反复收窗：候选闪现一下就
            // 消失（空格上字正常）。同应用族=前台进程 exe 与本进程
            // exe 同目录（WPS 全家同目录），不当他进程收窗。
            // （三十九次勘误：et.exe 是表格真实宿主不是启动器，
            // 保留同目录豁免。）
            if pid != std::process::id()
                && !(host_is_uwp_family() && !host_is_searchhost() && fg_is_uwp_frame(pid))
                && !fg_same_app_dir(pid)
            {
                // 【三十五修】内联收窗逻辑抽出为 poll_collapse_stale 复用
                poll_collapse_stale(&shared);
                return;
            }
        }
    }
    let Some(state) = ipc::state_request() else {
        return;
    };
    // 【二十一修·孤儿组段兜底】记录 server 侧 raw 连续空的时长
    //（poll_collapse_stale 双源判定用）。
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        sync_keymaps(&mut g, &state);
        let srv_raw_empty = state
            .get("raw")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .is_empty();
        g.srv_raw_empty_since = if srv_raw_empty {
            g.srv_raw_empty_since
                .or_else(|| Some(std::time::Instant::now()))
        } else {
            None
        };
    }
    let raw_empty = state
        .get("raw")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .is_empty();
    let sig = state_sig(&state);
    let mut need_show;
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        // 【皮肤版本失效 2026-09-08】server 保存过皮肤（版本号变化）
        // → 强制重拉绕 2.5s 时限：设置页连续调参时实机预览即时生效。
        // 放 raw_empty 判定前——预览流程 reset（断段）与打 w 之间的
        // 任意一拍都会走到这里。skin_repaint 置位：签名未变时也按
        // 新皮肤重绘一次（一次性，下方消费清除）。
        // 【方案变更兜底 2026-09-11】state 常带 current_schema：比对变
        // 化即置皮肤失效——entrance_anim 等方案相关字段即时跟随
        //（覆盖设置页/langbar 切方案；Ctrl+M 键路径另有即时标记）。
        if let Some(cs) = state.get("current_schema").and_then(|v| v.as_str()) {
            // 【✓ 即时跟随 2026-11】方案变了顺手把语言栏菜单缓存的
            // current 同步掉——设置页/Ctrl+M/他进程菜单切的方案，
            // 本进程右键菜单的 ✓ 一拍内跟上（原要等 5s 节流重拉）。
            crate::langbar::set_current_schema_hint(cs);
            if !cs.is_empty() && cs != g.last_schema_seen {
                g.last_schema_seen = cs.to_string();
                g.skin_failed_at = None;
                if !g.skin.is_null() {
                    g.skin_stale = true;
                }
            }
        }
        // 先记录本帧方案再拉取，成功快照与其方案保持一致，避免下键重复拉。
        let sv = state.get("skin_ver").and_then(|v| v.as_u64()).unwrap_or(0);
        if sv != g.skin_ver_last {
            g.skin_ver_last = sv;
            g.skin_failed_at = None;
            if !g.skin.is_null() {
                g.load_skin_forced();
                g.skin_repaint = true;
            }
        }
        // 【Ctrl+M/Space 预判门控 2026-11】同步两开关镜像（TestDown
        // 预吞门用；键/poll 响应都经 update_ui，改设置后 ~110ms 收敛）
        g.switch_recent_schema = state
            .get("switch_recent_schema")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        g.ctrl_space_switch = state
            .get("ctrl_space_switch")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if raw_empty {
            g.cand_sig_last = String::new();
            g.suppress_pending = false;
            g.suppress_since = None;
            // 【三十六修】同 update_ui 空帧分支：迟到首显旗标一并清，
            // 防带入下一段首显（错误免入场滑）。
            g.entered_late = false;
            g.cand_shown_this_segment = false;
            g.wps_caret_prev = None;
            g.wps_settle_start = None; // click_sticky 保留：上屏帧垃圾锚需黏性拦
            // 【皮肤热更新】断段时拉新皮肤（2.5s 过期检查在 load_skin
            // 内）：键路径不再做管道往返（性能），改皮肤下一组段生效。
            if !g.skin.is_null() {
                g.load_skin();
            }
            return;
        }
        // 补显：首帧稳定期抑制过的窗（suppress_pending），轮询时
        // 无条件刷新——此时 220ms 稳定期已过、布局已稳，update_ui
        // 以正确 rect 显示（op 重跑 edit session 顺带重查 caret）。
        need_show = g.suppress_pending;
        // 【有编码必显示·恢复通道 2026-09-16】用户实锤「编码在手候选
        // 还是消失了」（输入法切换抖动/Deactivate 等生命周期路径
        // hide_now 藏窗后无人恢复——sig 没变 poll 不重画）。编码在手
        //（raw 非空）而窗口在但不可见 → 强制走一遍 update_ui 重显
        //（update_ui 内的 suppress/delay/host 门全部照走，不破坏任何
        // 故意不显示的语义；焦点真不在本进程时 show 的 host 门自拦）。
        if !need_show && g.cand2.as_ref().is_some_and(|c| !c.is_visible()) {
            need_show = true;
        }
        if sig == g.cand_sig_last && !need_show {
            // 【实机预览重绘·仅限皮肤刚变化 2026-09-08】签名未变且
            // 皮肤刚重拉（skin_repaint 一次性标志）时按上帧渲染参数
            // 重绘一次。此前为无条件——候选窗显示期间 poll 每 40ms
            // 全帧重绘（每秒 25 次白绘），打字卡顿实锤（用户实测
            // 「打着打着会卡」）。
            if g.skin_repaint && g.cand_shown_this_segment {
                g.skin_repaint = false;
                let last = g.last_show.take();
                let skin = g.skin.clone();
                let caret = g.caret;
                let anchor = state.get("preview_anchor").cloned();
                // 【小窗线程 last_show 丢失修复·二十六修】原条件只匹配
                // g.cand2（主线程窗）——小窗线程 g.cand2=None → if 不进
                // → take 出的 last 直接丢弃 → g.last_show 永久为 None →
                // 动画 tick（fade_tick TL 分支靠 last_show 复渲染）断粮，
                // 入场/尺寸动画 armed 后一步不跑（实锤 tick取
                // last_some=false）。先放回再按线程取窗。
                // 【流畅度二批 2026-11-07】last_show Arc 化：as_deref 借用
                // 取内层（候选/编码/选中），放回处原样还 Arc；TL 侧组段
                // 镜像由线程内 fade/expand tick 的取窗块刷新
                //（alive 先取——下方 cand2 可变借用期间不能再借 g）
                let alive = g.comp_alive();
                if let Some((cands, raw2, sel)) = last.as_deref() {
                    // 【框内不画编码·内联关闭放行 2026-10-11 用户实锤】
                    // 同 T8/内联回归修口径：皮肤重拉重绘帧的编码行也过
                    // inline_preedit 开关——开着恒空（真值留在 last_show），
                    // 关着显示真实编码。此前硬编码空串：设置页一改皮肤/
                    // 开关触发重拉，重绘帧编码行直接空（有的场合显示有
                    // 的不显示的种子）。
                    let inline_on = skin
                        .pointer("/skin/layout/inline_preedit")
                        .or_else(|| skin.get("layout").and_then(|l| l.get("inline_preedit")))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    let raw2_disp = if !inline_on { raw2.clone() } else { String::new() };
                    if crate::addword::in_window_thread() {
                        let anchor_rect = anchor.and_then(|a| {
                            let x = a.get("x").and_then(|v| v.as_i64())? as i32;
                            let y = a.get("y").and_then(|v| v.as_i64())? as i32;
                            Some(RECT {
                                left: x,
                                top: y,
                                right: x,
                                bottom: y,
                            })
                        });
                        let caret2 = anchor_rect.or(caret);
                        tl_cand_show(cands, &raw2_disp, &skin, caret2.as_ref(), *sel);
                        g.last_show = last;
                    } else if let Some(c) = g.cand2.as_mut() {
                        let anchor_rect = anchor.and_then(|a| {
                            let x = a.get("x").and_then(|v| v.as_i64())? as i32;
                            let y = a.get("y").and_then(|v| v.as_i64())? as i32;
                            Some(RECT {
                                left: x,
                                top: y,
                                right: x,
                                bottom: y,
                            })
                        });
                        let caret2 = anchor_rect.or(caret);
                        // 【流畅度二批 2026-11-07】组段镜像：show 前刷给窗口
                        c.comp_alive.set(alive);
                        c.show(cands, &raw2_disp, &skin, caret2.as_ref(), *sel);
                        g.last_show = last;
                    } else {
                        // 无可用窗：放回，别丢动画数据
                        g.last_show = last;
                    }
                }
            }
            return;
        }
        g.suppress_pending = false;
    }
    trace(if need_show {
        "poll: 首帧抑制 → 补显"
    } else {
        "poll: 候选签名变化 → 刷新"
    });
    let _ = update_ui(shared, String::new(), state);
}

/// 【特化删除 2026-11·BUG8 前置实验】跟打器宿主探测器全家已删：
/// - host_async_layout（进程名含「跟打」→ 首帧 35ms 抑制）
/// - exe_is_hupo（虎魄/晴/pain + typing-trainers.txt 外部名单）
/// - exe_is_hupo_qie（虎魄严格判定 → qie 段模型链）
/// - host_follow_caret（三十四修已删的死代码，此处一并归档）
/// 所有宿主统一走标准锚定链（seg1 selection 优先 → 组段 END 折叠
/// GetTextExt → 连续性过滤 → 极端锚拦截 → est 兜底）。实验性删除，
/// 历史实现见 git（43修→74修 链）。

fn scopeguard_release() -> PollGuard {
    PollGuard
}
struct PollGuard;
impl Drop for PollGuard {
    fn drop(&mut self) {
        // 【四十六修】线程局部版（见 poll_tick 注释）
        POLL_IN_TICK_TL.with(|f| f.set(false));
    }
}

/// Enumerate the owning TSF thread's actual windows; works for agile getters too.
pub(crate) fn candidate_window_visible(thread: u32) -> bool {
    unsafe extern "system" fn visit(hwnd: HWND, value: LPARAM) -> BOOL {
        let mut name=[0u16;64];
        let n=windows::Win32::UI::WindowsAndMessaging::GetClassNameW(hwnd,&mut name);
        if String::from_utf16_lossy(&name[..n.max(0) as usize]) == "HuFuCandWin2"
            && windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd).as_bool() {
            *(value.0 as *mut bool)=true;
        }
        BOOL(1)
    }
    let mut local=false;
    unsafe {
        let _=windows::Win32::UI::WindowsAndMessaging::EnumThreadWindows(thread,Some(visit),LPARAM(&mut local as *mut bool as isize),
        );
        local || windows::Win32::UI::WindowsAndMessaging::FindWindowW(
            windows::core::w!("HuFuSrvCand"), windows::core::PCWSTR::null(),
            ).ok()
            .is_some_and(|h| windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(h).as_bool())
    }
}

#[cfg(test)]
mod caps_settle_tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;

    /// 结算制核心判定：注入/落地计数与超时丢失对齐（纯逻辑，不碰键盘）。
    /// 每测例先把三口钟拨到已知态（单测串行，无并发互扰）。
    fn reset(inj: i64, seen: i64, inj_at: u64) {
        CAPS_PAIR_INJ.store(inj, Relaxed);
        CAPS_PAIR_SEEN.store(seen, Relaxed);
        CAPS_PAIR_INJ_AT.store(inj_at, Relaxed);
    }

    #[test]
    fn settled_when_balanced() {
        reset(0, 0, 0);
        assert!(caps_pairs_settled(1_000_000));
        reset(3, 3, 999_000);
        assert!(caps_pairs_settled(1_000_000));
    }

    #[test]
    fn inflight_blocks_until_seen_or_stale() {
        // 注入 1、落地 0：在飞 → 不结算（此刻读到的 ON 是滞后假象，
        // 旧竞态里复检就是在这里叠加注入导致大写位卡 ON）。
        reset(1, 0, 1_000_000);
        assert!(!caps_pairs_settled(1_000_000 + 100));
        // 落地追平 → 结算。
        CAPS_PAIR_SEEN.store(1, Relaxed);
        assert!(caps_pairs_settled(1_000_000 + 120));
        // 多对在飞同理。
        reset(3, 1, 1_000_000);
        assert!(!caps_pairs_settled(1_000_000 + 200));
        CAPS_PAIR_SEEN.store(3, Relaxed);
        assert!(caps_pairs_settled(1_000_000 + 220));
    }

    #[test]
    fn stale_inflight_aligned_as_lost() {
        // 在飞超 1.5s：宿主没回送魔法 down（键路改道/标记被剥）——按丢
        // 失结算并自动对齐（防复检永久瘫痪=灯常亮漏修回归）。
        reset(2, 0, 1_000_000);
        assert!(caps_pairs_settled(1_000_000 + CAPS_PAIR_STALE_MS + 1));
        assert_eq!(CAPS_PAIR_SEEN.load(Relaxed), 2, "超时应把 SEEN 对齐到 INJ");
        // 未超时不动。
        reset(2, 0, 1_000_000);
        assert!(!caps_pairs_settled(1_000_000 + CAPS_PAIR_STALE_MS - 1));
    }

    #[test]
    fn hook_gate_only_with_composition_and_mapping() {
        // 十七修拦截门：仅「组段在身 且 caps 有映射」虚拟化物理键；
        // 空组段（锁定大写/英文态）一律放行真键——灯=状态天然成立。
        assert!(caps_hook_gate(true, true), "组段+映射 → 拦");
        assert!(!caps_hook_gate(false, true), "空组段放行（锁大写走物理路）");
        assert!(!caps_hook_gate(true, false), "caps 未映射放行（默认行为）");
        assert!(!caps_hook_gate(false, false), "双无放行");
    }
}

#[cfg(test)]
mod modekey_tests {
    use super::{ctrl_up_arm_space, modekey_admit, Shared, SharedRef};

    const CAPS: usize = 0x14;
    /// 模拟一次「慢击」的完整四事件序列（Notepad3 形态）：
    /// TestDown / KeyDown / TestUp / KeyUp。返回 (发火次数, 各事件准入)。
    fn full_press(g: &mut Shared, age_out: bool) -> (u32, [bool; 4]) {
        if age_out {
            // 把上一击的 80ms 遗留窗拨过期（模拟真实击键间隔，免睡眠）
            g.modekey_last = None;
        }
        let a = modekey_admit(g, CAPS, false); // TestDown
        let b = modekey_admit(g, CAPS, false); // KeyDown
        let c = modekey_admit(g, CAPS, true); // TestUp
        let d = modekey_admit(g, CAPS, true); // KeyUp
        (a as u32 + b as u32 + c as u32 + d as u32, [a, b, c, d])
    }

    /// 【BUG②回归·Notepad3 全四件形态】一次物理按压恰好一发：
    /// TestDown 发 → KeyDown 吞 → TestUp 吞 → **KeyUp 必须吞**
    ///（修复前 KeyUp 落 80ms 窗外二次直发=引擎翻转两次净零=大写锁死）。
    #[test]
    fn full_four_host_exactly_one_fire() {
        let mut g = Shared::new();
        let (fires, ev) = full_press(&mut g, false);
        assert_eq!(ev, [true, false, false, false], "事件准入序列错误");
        assert_eq!(fires, 1, "一次物理按压必须恰好一发");
    }

    /// 连续两次完整按压（事件驱动去重，不依赖时长）：各一发。
    #[test]
    fn two_presses_each_one_fire() {
        let mut g = Shared::new();
        let (f1, _) = full_press(&mut g, false);
        let (f2, _) = full_press(&mut g, true); // 拨过期模拟真实间隔
        assert_eq!((f1, f2), (1, 1), "每次按压应各恰好一发");
    }

    /// 跟打器形态（test/testup 成对、down 全无）：TestUp 放行。
    #[test]
    fn testup_only_host_admits() {
        let mut g = Shared::new();
        assert!(modekey_admit(&mut g, CAPS, true), "down 全无时 TestUp 必须放行");
        // 同键第二个 up（若该宿主也投 KeyUp）仍吞
        assert!(!modekey_admit(&mut g, CAPS, true));
    }

    /// key/keyup 成对宿主：KeyDown 发、KeyUp 吞。
    #[test]
    fn key_keyup_host_single_fire() {
        let mut g = Shared::new();
        assert!(modekey_admit(&mut g, CAPS, false));
        assert!(!modekey_admit(&mut g, CAPS, true));
    }

    /// 键自动重复（按住 Caps 不放）：首 down 发、重复 down 全吞
    ///（模式键不得连发——旧 80ms 窗挡不住 >80ms 的重复）。
    #[test]
    fn auto_repeat_swallowed() {
        let mut g = Shared::new();
        assert!(modekey_admit(&mut g, CAPS, false));
        for _ in 0..3 {
            // 拨过期 80ms 窗，只靠 down_seen 挂起防线挡
            g.modekey_last = None;
            assert!(!modekey_admit(&mut g, CAPS, false), "重复 down 必须吞");
        }
    }

    /// down_seen 陈旧保护：宿主真丢 up（>1s）后新按压不得永久卡死。
    #[test]
    fn stale_down_seen_expires() {
        let mut g = Shared::new();
        g.modekey_down_seen =
            Some((CAPS, std::time::Instant::now() - std::time::Duration::from_secs(2),
        ));
        g.modekey_last = None;
        assert!(modekey_admit(&mut g, CAPS, false), "陈旧挂起标记不得吞新按压");
    }

    /// Ctrl+Space armed：up 放行即消费 armed（八十五修语义保持）。
    #[test]
    fn ctrl_space_armed_consumed_on_up() {
        let mut g = Shared::new();
        g.space_ctrl_armed = true;
        g.modekey_last = None; // 免 80ms 窗干扰
        assert!(modekey_admit(&mut g, 0x20, true), "armed up 应放行");
        assert!(!g.space_ctrl_armed, "armed 必须在放行时消费");
    }

    /// 【调频模态堵洞 2026-10-16】ctrl 抬起被 freq_modal_key 消费时，
    /// 布防原语必须照样生效：space 按住 → armed=true（此后到的 space
    /// up 算 Ctrl+Space 成形）；space 未按住 → 不布防。
    #[test]
    fn ctrl_up_arm_space_primitive() {
        let gg: SharedRef = std::sync::Arc::new(std::sync::Mutex::new(Shared::new()));
        ctrl_up_arm_space(&gg, true);
        assert!(
            gg.lock().unwrap_or_else(|e| e.into_inner()).space_ctrl_armed,
            "space 按住时 ctrl up 必须布防"
        );
        let gg2: SharedRef = std::sync::Arc::new(std::sync::Mutex::new(Shared::new()));
        ctrl_up_arm_space(&gg2, false);
        assert!(
            !gg2.lock().unwrap_or_else(|e| e.into_inner()).space_ctrl_armed,
            "space 未按住不布防"
        );
    }
}

#[cfg(test)]
mod keycombo_tests {
    use super::*;

    /// 键名 → VK 基础映射（修饰键/功能键/F 区/字母数字/符号）。
    #[test]
    fn keyname_map() {
        assert_eq!(keyname_to_vk("ctrl"), Some(0x11));
        assert_eq!(keyname_to_vk("Control"), Some(0x11));
        assert_eq!(keyname_to_vk("alt"), Some(0x12));
        assert_eq!(keyname_to_vk("shift"), Some(0x10));
        assert_eq!(keyname_to_vk("shiftleft"), Some(0xA0));
        assert_eq!(keyname_to_vk("capslock"), Some(0x14));
        assert_eq!(keyname_to_vk("f5"), Some(0x74));
        assert_eq!(keyname_to_vk("E"), Some(0x45));
        assert_eq!(keyname_to_vk("7"), Some(0x37));
        assert_eq!(keyname_to_vk(";"), Some(0xBA));
        assert_eq!(keyname_to_vk("space"), Some(0x20));
        assert_eq!(keyname_to_vk("nope"), None);
        assert_eq!(keyname_to_vk("f13"), None);
        assert_eq!(keyname_to_vk("ab"), None); // 多字符非功能键
    }

    /// 组合解析：默认值精确复刻旧版（freq=[Ctrl]、del=[Ctrl,Shift]）。
    #[test]
    fn combo_parse_defaults_and_syntax() {
        assert_eq!(parse_key_combo("ctrl"), vec![0x11]);
        assert_eq!(parse_key_combo("ctrl+shift"), vec![0x11, 0x10]);
        assert_eq!(parse_key_combo("Ctrl+Alt+E"), vec![0x11, 0x12, 0x45]);
        assert_eq!(parse_key_combo("capslock"), vec![0x14]);
        assert_eq!(parse_key_combo("ctrl+ctrl"), vec![0x11]); // 去重
        assert!(parse_key_combo("").is_empty()); // 空=停用
        assert!(parse_key_combo("  ").is_empty());
        assert!(parse_key_combo("ctrl+zzz").is_empty()); // 未知键名=停用
        assert!(parse_key_combo("a+b+c+d+e").is_empty()); // >4 键停用
    }

    /// Shared 初始态 = 默认组合（无 state 镜像前=旧版行为）。
    #[test]
    fn shared_defaults_combos() {
        let g = Shared::new();
        assert_eq!(g.freq_key, vec![0x11]);
        assert_eq!(g.del_key, vec![0x11, 0x10]);
        assert!(g.export_key.is_empty());
    }

    /// combo_held_except 语义：完成键免查、其余必按。
    ///（单测环境无真实键盘——GetKeyState 恒非按，断言只验「事件键
    /// 免查」之外的假阴性路径与成员资格判定。）
    #[test]
    fn combo_membership_semantics() {
        let dk = parse_key_combo("ctrl+shift");
        // 完成键成员资格
        assert!(dk.contains(&0x10) && dk.contains(&0x11));
        // 非成员组合 complete-except 恒 false
        assert!(!combo_held_except(&dk, 0x41));
        // 空组合恒 false
        assert!(!combo_held(&[]));
        assert!(!combo_held_except(&[], 0x11));
    }
}
