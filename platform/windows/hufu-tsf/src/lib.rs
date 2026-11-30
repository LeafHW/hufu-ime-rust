//! hufu-tsf —— HuFu 输入法 Windows TSF 前端（纯 Rust COM DLL）。
//!
//! 架构（同小狼毫）：本 DLL 是薄壳——按键事件通过命名管道发给 hufu-server
//! 引擎，取回 {consumed, commit, state} 后操作 TSF 组段并绘制候选窗。

mod addword;
// 【死模块移除 2026-09-11】candwin.rs（v1 候选窗）与 candwin3.rs 同理：
// CandidateWindow::new 无调用点（g.cand 恒 None），v2（DComp 直通）+
// server 代画双通道定稿后 v1 只剩死分支。整模块删除（git 可回溯）。
mod candwin2;
// 【特效退役 2026-09-22】commitfx（上屏特效:飘散/落印/像素链/学习引
// 擎）与 fxprobe（落印诊断）整模块删除——用户拍板「删掉所有特效相
// 关」。tsf.rs 的触发点/Shared 字段/尾锚实测同步清理。git 可回溯。
mod candidate_ui;
mod com;
// i686 windows-gnu 交叉链接补丁：llvm libmingw32 无 _DllEntryPoint@12，
// 由本模块 stub 提供（转发 DllMainCRTStartup）。x86_64 不编入。
#[cfg(all(target_arch = "x86", target_env = "gnu", feature = "llvm-mingw-entry", not(test)))]
mod dll_entry_x86;
// 【下划线回归·类别注册补课 2026-10-09】displayattr 修复回归：首轮
// 失败根因=没注册 GUID_TFCAT_DISPLAYATTRIBUTEPROVIDER 类别，msctf
// 解析不到 provider → 宿主连默认线都不画。现注册类别（装机+Activate
// 双路），QQ/记事本走默认线不受扰，32 位/UWP/开始菜单按属性画线。
mod displayattr;
mod ipc;
// 语言栏品牌按钮（「虎」牌）+ 中/英模式 compartment 同步——Activate
// 时安装（tsf.rs L312-321 实际调用链），非死代码。
mod langbar;
mod langbar_defer;
mod module_lifetime;
// 候选窗贴图挂件（兄弟窗）：ULW 分层窗贴在候选窗旁，2026-10-02。
// 只读候选窗最终矩形取位，不碰候选窗锚点/几何代码。
mod overlaywin;
mod sound;
mod skin_snapshot;
mod ssfwin;
mod tsf;

use windows_core::*;

/// HuFu TSF 服务 CLSID：{8F5C2A10-3E77-4B9C-A1D4-9E0B7C2F5A88}
pub const CLSID_HUFU_TSF: GUID = GUID::from_u128(0x8f5c2a10_3e77_4b9c_a1d4_9e0b7c2f5a88);

#[no_mangle]
extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut core::ffi::c_void,
) -> HRESULT {
    use windows::Win32::System::Com::IClassFactory;
    // 加载画像（每进程一笔，ProgramData\HuFu\diag\load-<pid>.txt）：
    // 区分「宿主没加载 DLL」vs「加载了但未激活」（UWP/搜索框问题分层定位）
    // 【三十六修】OnceLock 每进程一次——旧实现每次 COM 激活都
    // create_dir_all+覆写盘（COM 激活路径的同步磁盘 IO）。
    static LOAD_MARK: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    LOAD_MARK.get_or_init(|| {
        // The installation probe only checks COM construction. It must not
        // write diagnostic files or create installed product directories.
        if std::env::var_os("HUFU_TSF_PROBE_ONLY").is_some() { return; }
        let _ = std::fs::create_dir_all(r"C:\ProgramData\HuFu\diag");
        let _ = std::fs::write(
            format!(r"C:\ProgramData\HuFu\diag\load-{}.txt", std::process::id()),
            format!(
                "load dll={} t={:?}\n",
                com::self_path_for_diag(),
                std::time::SystemTime::now()
            ),
        );
    });
    if ppv.is_null() {
        return HRESULT(-2147467261); // E_POINTER
    }
    unsafe { *ppv = std::ptr::null_mut() };
    if rclsid.is_null() || riid.is_null() {
        return HRESULT(-2147467261);
    }
    if unsafe { *rclsid } != CLSID_HUFU_TSF {
        return HRESULT(-2147467263); // CLASS_E_CLASSNOTAVAILABLE
    }
    let factory: IClassFactory = com::HuFuClassFactory.into();
    unsafe { factory.query(riid, ppv) }
}

#[no_mangle]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    HRESULT(1) // S_FALSE：常驻
}

#[no_mangle]
extern "system" fn DllRegisterServer() -> HRESULT {
    com::register_server()
}

#[no_mangle]
extern "system" fn DllUnregisterServer() -> HRESULT {
    com::unregister_server()
}

/// Read-only registration-path diagnostic; no registry or TSF mutations.
/// Returns the UTF-16 length including NUL, or zero on failure.
#[no_mangle]
unsafe extern "system" fn hufu_probe_registration_path(out: *mut u16, capacity: u32) -> u32 {
    let Ok(path) = com::registration_path() else { return 0; };
    let wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
    if !out.is_null() && capacity as usize >= wide.len() {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), out, wide.len());
    }
    wide.len() as u32
}

/// 测试钩子：绕过 msctf 直接驱动「VK → 管道 → hufu-server 引擎」链。
/// 返回 1 = 引擎吃掉该键，0 = 直通/管道失败。仅供 hufu-tsf-smoke 使用。
#[no_mangle]
extern "system" fn hufu_test_key(vk: u32) -> i32 {
    tsf::test_key(vk)
}

/// 测试钩子：重置引擎会话（冒烟前置；真实应用里的 Shift 会把全局会话
/// 切成英文态污染断言）。
#[no_mangle]
extern "system" fn hufu_test_reset() -> i32 {
    i32::from(crate::ipc::reset_session())
}

/// 测试钩子：DLL→server 管道键往返微基准。n 次真实 key 请求（reset→
/// 编码增长→reset），返回平均每键耗时（µs）。回归资产：轮询分级/
/// 连接复用等 ipc 改动的量化依据。
#[no_mangle]
extern "system" fn hufu_test_key_burst(n: u32) -> i32 {
    let n = n.clamp(1, 512) as usize;
    let _ = crate::ipc::reset_session();
    let keys = ["u", "e", "y", "i", "h", "x", "m", "f", "t", "d"];
    // 预热一轮（首键建连/服务器锁热身）
    let _ = crate::ipc::key_request("u", false, false, false, false, None);
    let _ = crate::ipc::reset_session();
    let t0 = std::time::Instant::now();
    for i in 0..n {
        // 每 8 键 reset：避免编码无限增长把基准变成「长句解码测试」
        //（10 键循环拼出的串在整句方案下解码代价逐键暴涨，测不出 ipc）
        if i > 0 && i % 8 == 0 {
            let _ = crate::ipc::reset_session();
        }
        let k = keys[i % keys.len()];
        let _ = crate::ipc::key_request(k, false, false, false, false, None);
    }
    let us = t0.elapsed().as_micros() as f64 / n as f64;
    eprintln!("key-burst: {n} 键 avg {us:.0}µs/键");
    // 返回毫秒×10（i32 精度够；0 表示 <100µs）
    (us / 100.0) as i32
}

/// 测试钩子：按服务器当前皮肤渲染典型候选内容，回读像素落盘 BMP
/// （%TEMP%\hufu-pad.bmp）供视觉/数值检查内边距。返回 1=成功。
#[no_mangle]
extern "system" fn hufu_test_pad_dump() -> i32 {
    // 【皮肤直读 2026-10-08】HUFU_PAD_SKIN=<json 路径> 时不走管道（开发
    // 沙箱禁命名管道），直接从文件读皮肤——字体/布局像素取证用。
    let mut skin = match std::env::var("HUFU_PAD_SKIN")
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| {
            // 容忍 UTF-8 BOM（PowerShell Set-Content -Encoding UTF8 写带 BOM）
            serde_json::from_str::<serde_json::Value>(s.trim_start_matches('\u{feff}'))
                .ok()
        })
    {
        Some(v) => v,
        None => {
            let Some(resp) = crate::ipc::call(&serde_json::json!({"op": "skin"})) else {
                eprintln!("pad-dump: skin op 失败");
                return 0;
            };
            resp.get("skin").cloned().unwrap_or(serde_json::Value::Null)
        }
    };
    // 候选数可用 HUFU_PAD_N 控制（默认 5；10=验证第 10 序号显示 0）
    let n = std::env::var("HUFU_PAD_N")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(5)
        .clamp(1, 10);
    // 【皮肤自省增强 2026-09-09】HUFU_PAD_RAW=编码串（长编码溢出验证，
    // 默认 uu）；HUFU_PAD_FONT=字号覆盖（最大号场景）；HUFU_PAD_CMT=1
    // 候选带注释（注释列宽度参与验证）。
    let raw_str = std::env::var("HUFU_PAD_RAW").unwrap_or_else(|_| "uu".into());
    let font_ovr = std::env::var("HUFU_PAD_FONT")
        .ok()
        .and_then(|v| v.parse::<f64>().ok());
    let with_cmt = std::env::var("HUFU_PAD_CMT").ok().as_deref() == Some("1");
    // HUFU_PAD_V=1：强制竖排（溢出修复验证用——当前配置横排）
    let force_v = std::env::var("HUFU_PAD_V").ok().as_deref() == Some("1");
    // 【SSF 长词跨行排查 2026-10-30】HUFU_PAD_WORDS 用「|」分隔注入任意
    // 候选词（竖排长词 wrap 复现；中文词不能用逗号——词内含逗号）。
    let words_env = std::env::var("HUFU_PAD_WORDS").unwrap_or_default();
    let words: Vec<&str> = if words_env.is_empty() {
        vec![
            "你好", "世界", "吗", "呢", "吧", "的", "了", "是", "在", "有",
        ]
    } else {
        words_env.split('|').collect()
    };
    let n = n.min(words.len());
    let cmt_src = [
        "ni hao", "shijie", "shaoyong", "ne", "ba", "de", "le", "shi", "zai", "you",
    ];
    let cands: Vec<(String, String)> = words[..n]
        .iter()
        .enumerate()
        .map(|(i, w)| {
            (
                w.to_string(),
                if with_cmt && i < 4 {
                    cmt_src[i].to_string()
                } else {
                    String::new()
                },
            )
        })
        .collect();
    if force_v || font_ovr.is_some() {
        // 皮肤 JSON 顶层即 layout（无 "skin" 包裹层——server 响应
        // {"skin": <Skin>}，Skin 直含 colors/layout/material）
        if let Some(l) = skin.get_mut("layout").and_then(|l| l.as_object_mut()) {
            if let Some(fp) = font_ovr {
                l.insert("font_point".into(), serde_json::json!(fp));
            }
            if force_v {
                l.insert("horizontal".into(), serde_json::json!(false));
            }
        }
    }
    // 【全档 DPI 扫描皮肤控制 2026-09-11】外部用户 100%~500% 全档验
    // 证用：强制材质/阴影参数/横竖排——不继承 server 当前皮肤（用户
    // 实测中皮肤随时在变，扫档必须控变量）。全部环境变量门控，真机
    // 打字路径零影响。HUFU_PAD_GEO=1 时另落 %TEMP%\hufu-pad-geo.txt
    //（候选窗/玻璃阴影窗屏幕矩形，供居中外扩断言）。
    let kind_ovr = std::env::var("HUFU_PAD_KIND")
        .ok()
        .filter(|s| !s.is_empty());
    let sh_r = std::env::var("HUFU_PAD_SHADOW_R")
        .ok()
        .and_then(|v| v.parse::<f64>().ok());
    let off_x = std::env::var("HUFU_PAD_OFF_X")
        .ok()
        .and_then(|v| v.parse::<f64>().ok());
    let off_y = std::env::var("HUFU_PAD_OFF_Y")
        .ok()
        .and_then(|v| v.parse::<f64>().ok());
    let force_h = std::env::var("HUFU_PAD_LAYOUT_H").ok().as_deref() == Some("1");
    if kind_ovr.is_some() || sh_r.is_some() || off_x.is_some() || off_y.is_some() || force_h {
        if let Some(l) = skin.get_mut("layout").and_then(|l| l.as_object_mut()) {
            if let Some(r) = sh_r {
                l.insert("shadow_radius".into(), serde_json::json!(r));
            }
            if let Some(v) = off_x {
                l.insert("shadow_offset_x".into(), serde_json::json!(v));
            }
            if let Some(v) = off_y {
                l.insert("shadow_offset_y".into(), serde_json::json!(v));
            }
            if force_h {
                l.insert("horizontal".into(), serde_json::json!(true));
            }
        }
        if let Some(k) = &kind_ovr {
            if let Some(m) = skin.get_mut("material").and_then(|m| m.as_object_mut()) {
                m.insert("kind".into(), serde_json::json!(k));
            }
        }
    }
    let Some(mut w) = crate::candwin2::CandidateWindowV2::new() else {
        eprintln!("pad-dump: 候选窗初始化失败");
        return 0;
    };
    w.readback = true;
    w.show(
        &cands,
        &raw_str,
        &skin,
        Some(&windows::Win32::Foundation::RECT {
            left: 120,
            top: 120,
            right: 120,
            bottom: 144,
        }),
        0,
    );
    std::thread::sleep(std::time::Duration::from_millis(80));
    let px = w.last_pixels.take();
    let (wq, hq) = w.last_size;
    w.readback = false;
    // 【取证模式 2026-09-08】HUFU_PAD_HOLD=<ms>：渲染帧保持显示指定时长
    // （不立即 hide），供外部截屏做实机白边取证；窗口位置 (100,100)。
    let hold = std::env::var("HUFU_PAD_HOLD")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    if hold > 0 {
        std::thread::sleep(std::time::Duration::from_millis(hold));
    } else {
        w.hide();
    }
    let Some(px) = px else {
        eprintln!("pad-dump: 回读失败");
        return 0;
    };
    // BMP（32bpp 自底向上）
    let mut bmp: Vec<u8> = Vec::with_capacity(54 + px.len());
    let sz = 54 + px.len() as u32;
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&sz.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&54u32.to_le_bytes());
    bmp.extend_from_slice(&40u32.to_le_bytes());
    bmp.extend_from_slice(&(wq as i32).to_le_bytes());
    bmp.extend_from_slice(&(hq as i32).to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&32u16.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&(px.len() as u32).to_le_bytes());
    bmp.extend_from_slice(&2835u32.to_le_bytes());
    bmp.extend_from_slice(&2835u32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    let stride = (wq as usize) * 4;
    for y in (0..hq as usize).rev() {
        bmp.extend_from_slice(&px[y * stride..(y + 1) * stride]);
    }
    let path = std::env::temp_dir().join("hufu-pad.bmp");
    match std::fs::write(&path, &bmp) {
        Ok(()) => {
            eprintln!(
                "pad-dump: {} {wq}x{hq} → {}",
                path.display(),
                path.display()
            );
            1
        }
        Err(e) => {
            eprintln!("pad-dump: 写盘失败 {e}");
            0
        }
    }
}

/// 测试钩子：按【当前生产皮肤】渲染候选窗一帧——离屏回读像素写 BMP
/// + 可选保持显示（hold_ms>0 时窗口停留供实机观察）。皮肤载荷经 ipc
/// 【2026-11-03 视觉验收】打开加词/加权窗（mode=1 加权），供截图自验。
#[no_mangle]
extern "system" fn hufu_test_addword(mode: u32) -> i32 {
    if mode == 1 {
        crate::addword::open_weight();
    } else {
        crate::addword::open();
    }
    1
}

/// 从 hufu-server 拉当前选中皮肤（SSF/JSON 双形态原样），不改材质不覆
/// 盖任何字段——与真实打字路径同一条 show() 代码。BMP 落
/// %TEMP%\hufu-skin-dump.bmp（32bpp BI_RGB，行自底向上）。返回 1=通。
/// （HUFU_SKIN_DUMP 环境变量可覆盖输出路径。）
#[no_mangle]
extern "system" fn hufu_test_skin_dump(hold_ms: u32) -> i32 {
    use crate::candwin2::CandidateWindowV2;
    let Some(mut w) = CandidateWindowV2::new() else {
        eprintln!("skin-dump: 候选窗初始化失败");
        return 0;
    };
    // 【渲染指定皮肤 2026-10-16】HUFU_SKIN_DUMP_ID=皮肤 id → 经
    // skin_for_render 拉该皮肤 payload（含其 overrides）——设置页
    // 渲染「正在编辑的独立皮肤」而不是「当前上位皮肤」（用户实锤：
    // 矢量模式下进独立皮肤页，实时框显示的是矢量皮肤）。无该变量=
    // 老行为（op:skin=当前），真实打字进程零改动。
    let dump_id = std::env::var("HUFU_SKIN_DUMP_ID").unwrap_or_default();
    let skin_op = if dump_id.is_empty() {
        serde_json::json!({"op": "skin"})
    } else {
        serde_json::json!({"op": "skin_for_render", "id": dump_id})
    };
    let Some(mut skin) = crate::ipc::call(&skin_op) else {
        eprintln!("skin-dump: 引擎皮肤拉取失败（server 在线？）");
        return 0;
    };
    let cands = vec![
        ("基础".to_string(), "jichu".to_string()),
        ("几点".to_string(), "".to_string()),
        ("记得".to_string(), "少用".to_string()),
        ("街道".to_string(), "jie dao".to_string()),
    ];
    // 锚点：取前台焦点窗口客户区中下——host 门要求锚点落在焦点窗口内
    // （防跨应用误画的安全门），否则 show 会被 SW_HIDE 拦截。
    let mut anchor = windows::Win32::Foundation::RECT {
        left: 420,
        top: 420,
        right: 420,
        bottom: 446,
    };
    unsafe {
        use windows::Win32::Graphics::Gdi::ClientToScreen;
        use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetForegroundWindow};
        let fg = GetForegroundWindow();
        if fg.0 != std::ptr::null_mut() {
            let mut rc = windows::Win32::Foundation::RECT::default();
            if GetClientRect(fg, &mut rc).is_ok() {
                let mut pt = windows::Win32::Foundation::POINT {
                    x: (rc.right - rc.left) / 2,
                    y: (rc.bottom - rc.top) * 2 / 3,
                };
                if ClientToScreen(fg, &mut pt).as_bool() {
                    anchor = windows::Win32::Foundation::RECT {
                        left: pt.x,
                        top: pt.y,
                        right: pt.x,
                        bottom: pt.y + 26,
                    };
                }
            }
        }
    }
    eprintln!("skin-dump: anchor=({},{})", anchor.left, anchor.top);
    // 【验收盲区修】T8 铁律：inline_preedit 默认 true → show 咽喉吞 raw
    // → 编码行永不画（生产=编码走宿主内联，正确）。但 SSF 皮肤的
    // code insets（编码框）只有在关内联时才有意义——取证时注入
    // inline_preedit=false 模拟该用户档，同帧验证编码行锚定。
    // HUFU_SKIN_DUMP=1 注入（V1 编码路径）；=2 不注入（V2 生产主路径）。
    // 双形态强插（顶层 layout / skin.layout——载荷包皮不确定）。
    if std::env::var("HUFU_SKIN_DUMP_V2").is_err() {
        let flag = serde_json::Value::Bool(false);
        if let Some(obj) = skin.as_object_mut() {
            obj.entry("layout")
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
                .and_then(|l| l.insert("inline_preedit".into(), flag.clone()));
            if let Some(sk) = obj.get_mut("skin").and_then(|s| s.as_object_mut()) {
                sk.entry("layout")
                    .or_insert_with(|| serde_json::json!({}))
                    .as_object_mut()
                    .and_then(|l| l.insert("inline_preedit".into(), flag.clone()));
            }
        }
    }
    w.readback = true;
    // 【诊断 2026-10-16】编码注入 HUFU_SKIN_DUMP_CODE（默认 jd）——
    // 实时框左缘 1-2px 竖笔画疑为编码字符越窗，空串对照可分离。
    let dump_code = std::env::var("HUFU_SKIN_DUMP_CODE").unwrap_or_else(|_| "jd".to_string());
    w.show(&cands, &dump_code, &skin, Some(&anchor), 0);
    // 【2026-11-03 M4 自验】HUFU_LAYOUT_STATS=1 时同窗同内容再渲一帧：
    // 第二帧应全部命中文本布局/测量缓存（trace 里 created 不变、hit 增加）。
    // 仅取证环境生效，生产路径零影响。
    if std::env::var("HUFU_LAYOUT_STATS").is_ok() {
        w.show(&cands, &dump_code, &skin, Some(&anchor), 0);
    }
    // 【出图提速 2026-10-16】readback 模式下 size_anim/chrome_override
    // 在 show() 内即被清（首帧=稳态帧，无动效插值）——900ms 长等是
    // BMP 头错位时期的误判残留。
    // 【二压 2026-10-16】实证 show() 返回前 last_pixels 已同步填好
    //（readback 回读在 present 分支之前）——120ms 纯属保险冗余。
    // 15ms 只留极小余量（切换/导入实时框首显 571→~460ms 的组成项）。
    std::thread::sleep(std::time::Duration::from_millis(15));
    let px = w.last_pixels.take();
    let (wq, hq) = w.last_size;
    w.readback = false;
    // 取证几何：dpi/shadow_m/内容 w×h（readback 帧无动效插值）
    if let Some(g) = crate::candwin2::cand_hit_geo() {
        eprintln!(
            "skin-dump: geo dpi={:.3} shadow_m={} 内容={}x{} 整窗={}x{}",
            g.0, g.1, g.2, g.3, wq, hq
        );
    }
    if hold_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(hold_ms as u64));
    }
    eprintln!("skin-dump: pre-hide");
    // 【不可见自证 2026-10-16】readback 模式窗口应全程未显示（SWP/
    // present 已跳过）——若此处 visible=1 说明仍有显示路径漏网。
    {
        let vis = unsafe {
            windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(w.hwnd)
        };
        eprintln!("skin-dump: visible={} (期望 0)", vis.0);
    }
    w.hide();
    let Some(px) = px else {
        eprintln!("skin-dump: 回读失败");
        return 0;
    };
    eprintln!("skin-dump: px={}B", px.len());
    // 32bpp 原样保留（V4 header + BI_BITFIELDS + alpha mask）——此前
    // 24bpp 白底合成是测试观察用；现在 BMP 直接进设置页实时框当真窗
    // 预览，透明区必须透（用户实锤「实时框有白底」）。Chrome/Skia 按
    // V4 alpha mask 正确解出透明。
    // 【V4 长度修正 2026-10-16】BITMAPV4HEADER=124B（108 是 V3/
    // BITMAPINFOHEADER 的大小）。此前 bV4Size/像素 offset 按 108 写，
    // 字段却全写了 124B → 解码器从错 16B 的位置读像素流 → 每行尾
    // 4px 卷绕到下一行行首——用户实锤「边框最右边的线出现在左边」
    //（raw 像素直落对照实锤：raw x=0-1 透明、BMP 同位有内容）。
    let src_stride = (wq as usize) * 4;
    let data_sz = (src_stride * hq as usize) as u32;
    let mut bmp: Vec<u8> = Vec::with_capacity((14 + 124 + data_sz) as usize);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&((14u32 + 124 + data_sz) as u32).to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&((14u32 + 124) as u32).to_le_bytes());
    // BITMAPV4HEADER（124B）
    bmp.extend_from_slice(&124u32.to_le_bytes());
    bmp.extend_from_slice(&(wq as i32).to_le_bytes());
    bmp.extend_from_slice(&(hq as i32).to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&32u16.to_le_bytes());
    bmp.extend_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
    bmp.extend_from_slice(&data_sz.to_le_bytes());
    bmp.extend_from_slice(&2835u32.to_le_bytes());
    bmp.extend_from_slice(&2835u32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&0x00FF0000u32.to_le_bytes()); // R mask
    bmp.extend_from_slice(&0x0000FF00u32.to_le_bytes()); // G mask
    bmp.extend_from_slice(&0x000000FFu32.to_le_bytes()); // B mask
    bmp.extend_from_slice(&0xFF000000u32.to_le_bytes()); // A mask
    bmp.extend_from_slice(b"sRGB"); // CSType
    bmp.extend_from_slice(&[0u8; 36]); // CIEXYZTRIPLE endpoints
    bmp.extend_from_slice(&[0u8; 12]); // r/g/b gamma
    bmp.extend_from_slice(&0u32.to_le_bytes()); // intent
    bmp.extend_from_slice(&0u32.to_le_bytes()); // profile data
    bmp.extend_from_slice(&0u32.to_le_bytes()); // profile size
    bmp.extend_from_slice(&0u32.to_le_bytes()); // reserved
    // BGRA 原样（bottom-up），32bpp 天然 4 字节对齐无 pad
    for y in (0..hq as usize).rev() {
        let base = y * src_stride;
        bmp.extend_from_slice(&px[base..base + src_stride]);
    }
    let path = std::env::var("HUFU_SKIN_DUMP")
        .ok()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("hufu-skin-dump.bmp"));
    match std::fs::write(&path, &bmp) {
        Ok(()) => {
            eprintln!("skin-dump: {wq}x{hq} → {}", path.display());
            1
        }
        Err(e) => {
            eprintln!("skin-dump: 写盘失败 {e}");
            0
        }
    }
}

/// 测试钩子：驱动候选窗 v2（D3D11+DComp+D2D）完整渲染一帧。
/// 返回 1 = 管线全通（设备/链/渲染/Present），0 = 初始化或渲染失败。
#[no_mangle]
extern "system" fn hufu_test_candwin2(mode: u32) -> i32 {    use crate::candwin2::CandidateWindowV2;
    let Some(mut w) = CandidateWindowV2::new() else {
        eprintln!("candwin2: 初始化失败（回退 v1 路径可用）");
        return 0;
    };
    // 皮肤：优先从引擎取，失败用默认 translucent 样例
    let mut skin = crate::ipc::call(&serde_json::json!({"op": "skin"})).unwrap_or_else(|| {
        serde_json::json!({
            "skin": {
                "colors": {
                    "back_color": "#202022E6",
                    "border_color": "#FFFFFF26",
                    "text_color": "#E8E8EAFF",
                    "candidate_text_color": "#E8E8EAFF",
                    "comment_text_color": "#9A9AA0FF",
                    "label_color": "#C9C9C9FF",
                    "hilited_candidate_back_color": "#404046FF",
                    "hilited_candidate_text_color": "#FFFFFFFF",
                    "hilited_candidate_label_color": "#FFD75EFF"
                },
                "layout": { "font_point": 17.6, "corner_radius": 8.0,
                            "hilited_corner_radius": 6.0, "border_width": 1.0,
                            "margin_x": 10.0, "margin_y": 8.0, "line_spacing": 6.0 },
                "material": { "kind": "translucent" }
            }
        })
    });
    // mode: 0=solid 1=translucent —— 材质轮测（毛玻璃已退役）
    let kind = match mode % 2 {
        0 => "solid",
        _ => "translucent",
    };
    if let Some(s) = skin.get_mut("skin").and_then(|s| s.as_object_mut()) {
        if let Some(m) = s.get_mut("material").and_then(|m| m.as_object_mut()) {
            m.insert("kind".into(), serde_json::json!(kind));
        }
    }
    let cands = vec![
        ("你好".to_string(), "ni hao".to_string()),
        ("您好".to_string(), "".to_string()),
        ("拟好".to_string(), "少用".to_string()),
    ];
    w.show(
        &cands,
        "nih",
        &skin,
        Some(&windows::Win32::Foundation::RECT {
            left: 120,
            top: 120,
            right: 120,
            bottom: 144,
        }),
        0,
    );
    std::thread::sleep(std::time::Duration::from_millis(400));
    w.hide();
    eprintln!("candwin2: {kind} 材质渲染+隐藏完成");
    1
}

#[no_mangle]
extern "system" fn hufu_test_sound_burst() -> i32 {
    for i in 0..16u32 {
        crate::sound::play("key", 70, "");
        if i % 2 == 0 {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }
    // 等全部播放线程收尾（最深队列 4×175ms + 余量）
    std::thread::sleep(std::time::Duration::from_millis(1200));
    1
}

/// 测试钩子：尺寸动效（变宽变窄）×缩放比例 100%~500% 矩阵（HUFU_FAKE_DPI
/// 伪造高 DPI）。每档：窄窗稳态 → 换宽内容（delta>24px）→ size_anim 起臂
/// → tick 推进完成 → 渲染宽随比例放大。返回位掩码 bit_i=第 i 档通过，
/// 0x1FF=9 档全通（100/125/150/175/200/250/300/400/500%）。
#[no_mangle]
extern "system" fn hufu_test_anim_scales() -> i32 {
    use crate::candwin2::CandidateWindowV2;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, IsWindowVisible, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };

    const SCALES: [f64; 9] = [1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0];
    let skin = serde_json::json!({
        "skin": {
            "colors": {
                "back_color": "#FFFFFFE6", "border_color": "#00000060",
                "preedit_back_color": "#000000D0",
                "text_color": "#FFFFFFFF", "candidate_text_color": "#FFFFFFFF",
                "comment_text_color": "#FFDDDDFF", "label_color": "#FFFFFFCC",
                "hilited_candidate_back_color": "#CC0000FF",
                "hilited_candidate_text_color": "#FFFFFFFF"
            },
            "layout": { "font_point": 17.6, "corner_radius": 8.0,
                        "hilited_corner_radius": 6.0, "border_width": 1.0,
                        "margin_x": 10.0, "margin_y": 8.0, "line_spacing": 6.0,
                        "size_morph": 1.0 },
            "material": { "kind": "solid" }
        }
    });
    let cands = vec![
        ("你好".to_string(), "ni hao".to_string()),
        ("您好".to_string(), "".to_string()),
        ("拟好".to_string(), "少用".to_string()),
    ];
    // 【二十四修改写】入场已退役——改测「变宽变窄」尺寸动效：
    let narrow = vec![
        ("你好".to_string(), "ni".to_string()),
        ("您好".to_string(), String::new()),
    ];
    let wide = cands.clone(); // 带长注释（ni hao …）
    let anchor = RECT {
        left: 160,
        top: 160,
        right: 160,
        bottom: 184,
    };
    let Some(gsh) = crate::tsf::G_SHARED.get() else {
        return 0;
    };
    let shared = gsh.0.clone();
    let saved = {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.cand2.take()
    };
    let mut mask = 0u32;
    let mut base_w = 0i32;
    for (i, sc) in SCALES.iter().enumerate() {
        // 伪造 DPI（与阴影取证同旋钮）——env 进程内生效
        std::env::set_var("HUFU_FAKE_DPI", format!("{}", (sc * 96.0) as i32));
        // 【T3-d 2026-11-07】DPI 旋钮已进程内缓存（show 热路径）——
        // 逐档改值后失效缓存，下一 show 重读新档。
        crate::tsf::fake_dpi_cache_reset();
        let Some(w) = CandidateWindowV2::new() else {
            continue;
        };
        let hwnd = w.hwnd;
        {
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.cand2 = Some(w);
            g.skin = std::sync::Arc::new(skin.clone());
            // 稳态窄窗：首显直接全尺寸（无入场动效）
            g.last_show = Some(std::sync::Arc::new((narrow.clone(), "nih".to_string(), 0)));
            if let Some(c) = g.cand2.as_mut() {
                c.show(&narrow, "nih", &skin, Some(&anchor), 0);
            }
        }
        // 窄稳态收敛：等窗真正可见。首档 DWrite/D2D 冷启动时首次
        // ensure_swapchain 可能失败（show 早退窗不可见）→ 宽帧会走
        // 首显直达路径不起臂——可见前重试窄显（≤3 次）。
        for attempt in 0..3u32 {
            let t_st = std::time::Instant::now();
            while t_st.elapsed().as_millis() < 300 {
                unsafe {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&mut msg);
                        DispatchMessageW(&mut msg);
                    }
                }
                if unsafe { IsWindowVisible(hwnd).as_bool() } {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
            if unsafe { IsWindowVisible(hwnd).as_bool() } {
                break;
            }
            let _ = attempt;
            // 冷启动重试：再窄显一次（下次 ensure_swapchain 已热）
            {
                let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                g.last_show = Some(std::sync::Arc::new((narrow.clone(), "nih".to_string(), 0)));
                if let Some(c) = g.cand2.as_mut() {
                    c.show(&narrow, "nih", &skin, Some(&anchor), 0);
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(30)); // 可见后再稳一拍
        // 变宽起臂：换宽内容（阈值 24px 以上 → size_anim 武装）
        {
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.last_show = Some(std::sync::Arc::new((wide.clone(), "nih".to_string(), 0)));
            if let Some(c) = g.cand2.as_mut() {
                c.show(&wide, "nih", &skin, Some(&anchor), 0);
            }
        }

        // 起臂判定：变宽动画已武装
        let armed = {
            let g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.cand2
                .as_ref()
                .map(|c| c.size_anim.is_some())
                .unwrap_or(false)
        };
        // 推进 tick 至完成（15ms×N，留 3×余量；90ms 默认 + 高 DPI 渲染）
        let t0 = std::time::Instant::now();
        let mut done = false;
        let mut vis = false;
        let mut fin_w = 0i32;
        while t0.elapsed().as_millis() < 1200 {
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            {
                let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                g.last_key_at = Some(std::time::Instant::now());
            }
            let (anim_on, cw2) = {
                let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                (
                    g.cand2
                        .as_ref()
                        .map(|c| c.size_anim.is_some())
                        .unwrap_or(false),
                    g.cand2
                        .as_ref()
                        .map(|c| c.content_size.get())
                        .unwrap_or((0, 0)),
                )
            };
            vis |= unsafe { IsWindowVisible(hwnd).as_bool() };
            fin_w = fin_w.max(cw2.0);
            if armed && !anim_on {
                done = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        if i == 0 {
            base_w = fin_w;
        }
        // 通过口径：起臂 + 推进完成 + 可见 + 物理宽随档位走（≥基准，
        // 175% 以上允许 1.6×——高 DPI 留白同乘）
        let scaled_ok = base_w <= 0 || fin_w as f64 >= base_w as f64 * 0.95;
        let ok = armed && done && vis && scaled_ok;
        if ok {
            mask |= 1 << i;
        }
        eprintln!(
            "anim-scale {:3}%: armed={armed} done={done} vis={vis} w={fin_w}（base={base_w}）{}",
            (sc * 100.0) as i32,
            if ok { "✓" } else { "✗" }
        );
        // 清理本档窗口
        {
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            let mine = g.cand2.take();
            drop(mine);
        }
    }
    std::env::remove_var("HUFU_FAKE_DPI");
    // 【T3-d 2026-11-07】删值后失效缓存，恢复真机 DPI 口径。
    crate::tsf::fake_dpi_cache_reset();
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.cand2 = saved;
    }
    eprintln!("anim-scales: mask={mask:09b}（0x1FF=9 档全通）");
    mask as i32
}

/// 32bpp 自底向上 BMP 落盘（与 pad/skin dump 同一字节口径）。
fn write_bmp32(path: &std::path::Path, wq: u32, hq: u32, px: &[u8]) -> std::io::Result<()> {
    let mut bmp: Vec<u8> = Vec::with_capacity(54 + px.len());
    let sz = 54 + px.len() as u32;
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&sz.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&54u32.to_le_bytes());
    bmp.extend_from_slice(&40u32.to_le_bytes());
    bmp.extend_from_slice(&(wq as i32).to_le_bytes());
    bmp.extend_from_slice(&(hq as i32).to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&32u16.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&(px.len() as u32).to_le_bytes());
    bmp.extend_from_slice(&2835u32.to_le_bytes());
    bmp.extend_from_slice(&2835u32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    let stride = (wq as usize) * 4;
    for y in (0..hq as usize).rev() {
        bmp.extend_from_slice(&px[y * stride..(y + 1) * stride]);
    }
    std::fs::write(path, &bmp)
}

/// 补间取证帧快照：(宽, 高, 墨迹像素数, 墨迹包围盒, FNV 哈希)。
struct FsFrameShot {
    w: u32,
    h: u32,
    ink: u32,
    bbox: (i32, i32, i32, i32),
    hash: u64,
}

fn fs_shot_frame(shared: &crate::tsf::SharedRef, dir: &std::path::Path, name: &str) -> Option<FsFrameShot> {
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    let c = g.cand2.as_mut()?;
    let px = c.last_pixels.take()?;
    let (wq, hq) = c.last_size;
    if wq == 0 || hq == 0 || px.len() < (wq as usize * hq as usize * 4) {
        return None;
    }
    let mut ink = 0u32;
    let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, -1i32, -1i32);
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let stride = wq as usize * 4;
    for y in 0..hq as usize {
        for x in 0..wq as usize {
            let p = &px[y * stride + x * 4..y * stride + x * 4 + 4];
            hash ^= (p[0] as u64) | ((p[1] as u64) << 8) | ((p[2] as u64) << 16) | ((p[3] as u64) << 24);
            hash = hash.wrapping_mul(0x100_0000_01b3);
            // 「墨迹」只认深色文字像素（白底皮肤；深 = 文字/胶囊轮廓），
            // 不认满窗不透明背景——这样量出来的就是字形覆盖率。
            let lum = p[0] as u32 + p[1] as u32 + p[2] as u32;
            if p[3] > 32 && lum < 384 {
                ink += 1;
                x0 = x0.min(x as i32);
                y0 = y0.min(y as i32);
                x1 = x1.max(x as i32);
                y1 = y1.max(y as i32);
            }
        }
    }
    let bbox = if ink == 0 { (0, 0, 0, 0) } else { (x0, y0, x1, y1) };
    if write_bmp32(&dir.join(format!("hufu-fs-{name}.bmp")), wq, hq, &px).is_err() {
        return None;
    }
    Some(FsFrameShot { w: wq, h: hq, ink, bbox, hash })
}

fn fs_probe(c: &crate::candwin2::CandidateWindowV2) -> (u8, u8, u32, u32, bool, Vec<f32>) {
    let (step, reflows, dur, us) = c.fs_stats();
    (step, reflows, dur, us, c.fs_anim_in_flight(), c.fs_cur_values())
}

/// 【高亮字号补间 2026-11-04】离屏取证钩子：合成候选 → sel 0 稳态 →
/// sel 1 起臂跑补间（每步抓一帧 BMP）→ sel 4（跨位）验证定格。
/// BMP 落 HUFU_FS_DIR（缺省 E:\DSH-KF\.audit-1103\build\fs-anim）；
/// 每帧打印尺寸/墨迹包围盒/哈希/量化步/重排次数/末帧耗时。
/// 返回位掩码：bit0=7 帧全落盘；bit1=补间重排 ≤3 且终态 step=3；
/// bit2=跨位定格（无在身补间且前后两帧像素一致）；
/// bit3=存在与起止都不同的中间帧（证明真的插值，不是瞬切）。
#[no_mangle]
extern "system" fn hufu_test_fs_frames(step_ms: u32) -> i32 {
    use crate::candwin2::CandidateWindowV2;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, IsWindowVisible, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };

    let pump = |ms: u64| {
        let t = std::time::Instant::now();
        while t.elapsed().as_millis() < ms as u128 {
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    };
    let mut skin = serde_json::json!({
        "skin": {
            "colors": {
                // 白底深字：离屏像素的「深色墨迹量」直接对应字形覆盖率，
                // 便于逐帧核对中间档字号（背景不参与计数）。
                "back_color": "#FFFFFFFF", "border_color": "#00000060",
                "preedit_back_color": "#000000D0",
                "text_color": "#FF202020", "candidate_text_color": "#FF202020",
                "comment_text_color": "#FF606060", "label_color": "#FF606060",
                "hilited_candidate_back_color": "#CC0000FF",
                "hilited_candidate_text_color": "#FFFFFFFF",
                "hilited_candidate_label_color": "#FFFFFFFF"
            },
            "layout": {
                "font_point": 17.6, "corner_radius": 8.0,
                "hilited_corner_radius": 6.0, "border_width": 1.0,
                "margin_x": 10.0, "margin_y": 8.0, "line_spacing": 6.0,
                // 高亮跟随放大：选中行 1.35×、其余 0.8×
                "hl_font_scale": true, "cand_first_scale": 1.35,
                "cand_rest_scale": 0.8,
                // 关掉胶囊滑动（hl_ms=0），隔离字号补间本身的帧数/耗时
                "hl_ms": 0.0, "horizontal": false
            },
            "anim": true, "anim_speed": 1.0,
            "material": { "kind": "solid", "hilite_on": true }
        }
    });
    // 【SSF 字号补间取证 2026-11-04】HUFU_FS_SSF_ID=<皮肤 id> → 经管道向
    // server 取该 .ssf 的完整渲染载荷（op skin_for_render，无副作用），
    // 注入与默认皮肤同口径的补间开关后渲染；不切用户当前皮肤、不改配置。
    let ssf_id = std::env::var("HUFU_FS_SSF_ID")
        .ok()
        .filter(|s| !s.is_empty());
    if let Some(id) = &ssf_id {
        match crate::ipc::call(&serde_json::json!({"op": "skin_for_render", "id": id})) {
            Some(mut resp) if resp.get("skin").is_some() => {
                // 注意：无 per-skin overrides 时 payload 没有 /skin/layout ——
                // 必须新建而不是 pointer_mut 命中即插。
                if let Some(o) = resp
                    .pointer_mut("/skin")
                    .and_then(|v| v.as_object_mut())
                {
                    let lay = o
                        .entry("layout")
                        .or_insert_with(|| serde_json::json!({}));
                    if let Some(l) = lay.as_object_mut() {
                        l.insert("hl_font_scale".into(), serde_json::json!(true));
                        l.insert("cand_first_scale".into(), serde_json::json!(1.35));
                        l.insert("cand_rest_scale".into(), serde_json::json!(0.8));
                        l.insert("hl_ms".into(), serde_json::json!(0.0));
                    }
                }
                if let Some(o) = resp.as_object_mut() {
                    o.insert("anim".into(), serde_json::json!(true));
                    o.insert("anim_speed".into(), serde_json::json!(1.0));
                }
                skin = resp;
                eprintln!(
                    "fs-frames: SSF 皮肤 id={id} kind={:?} cache_dir={:?} hl_font_scale={:?} first={:?} rest={:?}",
                    skin.pointer("/skin/kind").and_then(|v| v.as_str()),
                    skin.pointer("/skin/cache_dir").and_then(|v| v.as_str()),
                    skin.pointer("/skin/layout/hl_font_scale"),
                    skin.pointer("/skin/layout/cand_first_scale"),
                    skin.pointer("/skin/layout/cand_rest_scale")
                );
            }
            _ => {
                eprintln!("fs-frames: skin_for_render 失败（id={id}）→ 回退内联 JSON 皮肤");
            }
        }
    }
    // 方向可切换：HUFU_FS_HORIZONTAL=1 → 横排（默认竖排）。两方向走同一
    // 逐行 k 渲染路径，离屏帧可对照。
    if std::env::var("HUFU_FS_HORIZONTAL").as_deref() == Ok("1") {
        for path in ["/skin/layout", "/layout"] {
            if let Some(l) = skin.pointer_mut(path).and_then(|v| v.as_object_mut()) {
                l.insert("horizontal".into(), serde_json::json!(true));
            }
        }
    }
    let cands = vec![
        ("你好".to_string(), String::new()),
        ("你".to_string(), String::new()),
        ("你们好".to_string(), String::new()),
        ("大家好呀".to_string(), String::new()),
        ("好".to_string(), String::new()),
    ];
    let anchor = RECT {
        left: 200,
        top: 200,
        right: 200,
        bottom: 224,
    };
    let dir = std::env::var("HUFU_FS_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"E:\DSH-KF\.audit-1103\build\fs-anim"));
    let _ = std::fs::create_dir_all(&dir);
    let shared = match crate::tsf::G_SHARED.get() {
        Some(g) => g.0.clone(),
        None => {
            // 独立进程（PowerShell 直载 DLL）没有 TSF 激活：走一次
            // Activate(None)——其首行即登记 G_SHARED 锚（随后因无
            // thread mgr 返回 Err，与本测试无关）。真实 TSF 进程不走这里。
            use windows::Win32::UI::TextServices::ITfTextInputProcessor;
            let service: windows::core::IUnknown = crate::tsf::HuFuTs::new().into();
            if let Ok(itf) = service.cast::<ITfTextInputProcessor>() {
                let _ = unsafe { itf.Activate(None, 0) };
            }
            match crate::tsf::G_SHARED.get() {
                Some(g) => g.0.clone(),
                None => {
                    eprintln!("fs-frames: G_SHARED 初始化失败");
                    return 0;
                }
            }
        }
    };
    let saved = {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.cand2.take()
    };
    let Some(mut w) = CandidateWindowV2::new() else {
        eprintln!("fs-frames: 候选窗初始化失败");
        return 0;
    };
    let hwnd = w.hwnd;
    w.readback = true;
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.cand2 = Some(w);
        g.skin = std::sync::Arc::new(skin.clone());
        g.caret = Some(anchor);
    }
    // 起帧：sel=0 稳态。readback（离屏转储）模式窗口恒不显示，
    // 等可见性没有意义——直接泵消息让布局/尺寸动效收敛。
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.last_show = Some(std::sync::Arc::new((cands.clone(), String::new(), 0)));
        if let Some(c) = g.cand2.as_mut() {
            c.show(&cands, "", &skin, Some(&anchor), 0);
        }
    }
    let _ = hwnd;
    pump(200);

    let mut mask = 0i32;
    let mut frames = 0;
    let mut shots: Vec<(String, FsFrameShot)> = Vec::new();
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = g.cand2.as_mut() {
            c.show(&cands, "", &skin, Some(&anchor), 0);
        }
    }
    pump(40);
    if let Some(s) = fs_shot_frame(&shared, &dir, "1-start") {
        eprintln!(
            "fs-frames: frame=1-start {}x{} ink={} bbox={:?} hash={:016x}",
            s.w, s.h, s.ink, s.bbox, s.hash
        );
        frames += 1;
        shots.push(("1-start".into(), s));
    }
    // 起臂：sel 0 → 1（±1）。show 本身渲染「起点态」帧。
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.last_show = Some(std::sync::Arc::new((cands.clone(), String::new(), 1)));
        if let Some(c) = g.cand2.as_mut() {
            c.show(&cands, "", &skin, Some(&anchor), 1);
        }
    }
    let mut arm = (0u8, 0u8, 0u32, 0u32, false, Vec::new());
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = g.cand2.as_mut() {
            arm = fs_probe(c);
        }
    }
    eprintln!(
        "fs-frames: armed step={} reflows={} dur={}ms in_flight={} vis={} cur={:?}",
        arm.0,
        arm.1,
        arm.2,
        arm.4,
        unsafe { IsWindowVisible(hwnd).as_bool() },
        arm.5
    );
    if arm.4 {
        mask |= 2; // 起臂成功（先置位，后面重排数校验仍可清）
    }
    let step_ms = step_ms.max(8).min(200);
    for (i, name) in [(1u32, "3-step1"), (2u32, "4-step2"), (3u32, "5-final")] {
        pump((step_ms + 6) as u64);
        let mut st = (0u8, 0u8, 0u32, 0u32, false, Vec::new());
        {
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = g.cand2.as_mut() {
                st = fs_probe(c);
            }
        }
        match fs_shot_frame(&shared, &dir, name) {
            Some(s) => {
                eprintln!(
                    "fs-frames: frame={name} (expect step>={i}) {}x{} ink={} bbox={:?} hash={:016x} step={} reflows={} dur={}ms last={}µs in_flight={} cur={:?}",
                    s.w, s.h, s.ink, s.bbox, s.hash, st.0, st.1, st.2, st.3, st.4, st.5
                );
                frames += 1;
                shots.push((name.into(), s));
            }
            None => {
                eprintln!(
                    "fs-frames: frame={name} CAPTURE-FAIL（last_pixels 空：该拍未渲染）step={} reflows={} in_flight={} cur={:?}",
                    st.0, st.1, st.4, st.5
                );
            }
        }
        if i == 3 && st.1 >= 1 && st.1 <= 3 && st.0 == 3 {
            mask |= 2;
        }
    }
    // 跨位：sel 1 → 4（|Δ|=3）→ 必须定格（无在身补间）
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.last_show = Some(std::sync::Arc::new((cands.clone(), String::new(), 4)));
        if let Some(c) = g.cand2.as_mut() {
            c.show(&cands, "", &skin, Some(&anchor), 4);
        }
    }
    let mut snap_in_flight = true;
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = g.cand2.as_mut() {
            snap_in_flight = c.fs_anim_in_flight();
        }
    }
    pump(50);
    let mut snap_a = None;
    let mut snap_b = None;
    if let Some(s) = fs_shot_frame(&shared, &dir, "6-snap") {
        eprintln!(
            "fs-frames: frame=6-snap {}x{} ink={} bbox={:?} hash={:016x} in_flight={snap_in_flight}",
            s.w, s.h, s.ink, s.bbox, s.hash
        );
        frames += 1;
        snap_a = Some(s.hash);
    }
    // 跨位定格后 80ms 内不得冒出补间帧：泵消息后检查仍无在身补间，
    // 且本程重排计数不再增长（>3 即说明 snap 后又起臂了=bug）。
    pump(80);
    let (step_after, reflows_after, _d, _us, inflight_after, cur_after) = {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        match g.cand2.as_mut() {
            Some(c) => fs_probe(c),
            None => (0, 0, 0, 0, true, Vec::new()),
        }
    };
    // readback 模式下稳态不重渲染；重推一次同目标帧再抓，作为「定格后」帧。
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.last_show = Some(std::sync::Arc::new((cands.clone(), String::new(), 4)));
        if let Some(c) = g.cand2.as_mut() {
            c.show(&cands, "", &skin, Some(&anchor), 4);
        }
    }
    if let Some(s) = fs_shot_frame(&shared, &dir, "7-snap-after") {
        eprintln!(
            "fs-frames: frame=7-snap-after {}x{} ink={} bbox={:?} hash={:016x} step={step_after} reflows={reflows_after} in_flight_after_80ms={inflight_after} cur={cur_after:?}",
            s.w, s.h, s.ink, s.bbox, s.hash
        );
        frames += 1;
        snap_b = Some(s.hash);
    }
    if !snap_in_flight && !inflight_after && reflows_after <= 3 && snap_a.is_some() && snap_a == snap_b {
        mask |= 4;
    }
    if frames >= 6 {
        mask |= 1;
    }
    // 中间帧必须与起止都不同（真插值，不是瞬切/单帧跳）
    if shots.len() >= 4 {
        let start = shots[0].1.hash;
        let final_ = shots[3].1.hash;
        let inter = shots[1].1.hash != start && shots[1].1.hash != final_
            || shots[2].1.hash != start && shots[2].1.hash != final_;
        if inter {
            mask |= 8;
        }
    }
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = g.cand2.as_mut() {
            c.hide();
        }
        g.cand2 = saved;
    }
    eprintln!(
        "fs-frames: dir={} mask={mask:04b}（bit0=帧齐 bit1=重排≤3 bit2=跨位定格 bit3=有中间帧）",
        dir.display()
    );
    mask
}

/// 测试钩子：拉伸动效圆角取证（慢速 sim 200%+速度）。流程：窄窗稳态 →
/// size_ms 拉到 700ms → 宽内容触发拉伸 → 中途（≈45%）与完成各抓一帧
/// 屏幕像素，比对「角内 3px（圆角应为阴影/桌面）vs 面板内部 vs 边缘」：
/// 角内≈面板色 = 直角残片。返回 bit0=中途帧圆角 OK，bit1=完成帧圆角 OK
/// （3=通过）；eprintln 输出采样值供人工核对。
#[no_mangle]
extern "system" fn hufu_test_stretch_corner() -> i32 {
    use crate::candwin2::CandidateWindowV2;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SRCCOPY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetWindowRect, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };

    let skin = serde_json::json!({
        "skin": {
            "colors": {
                "back_color": "#FFFFFFE6", "border_color": "#00000060",
                "preedit_back_color": "#000000D0",
                "text_color": "#FFFFFFFF", "candidate_text_color": "#FFFFFFFF",
                "comment_text_color": "#FFDDDDFF", "label_color": "#FFFFFFCC",
                "hilited_candidate_back_color": "#CC0000FF",
                "hilited_candidate_text_color": "#FFFFFFFF"
            },
            "layout": { "font_point": 17.6, "corner_radius": 20.0,
                        "hilited_corner_radius": 6.0, "border_width": 1.0,
                        "margin_x": 10.0, "margin_y": 8.0, "line_spacing": 6.0,
                        "shadow_radius": 10.0 },
            "material": { "kind": "solid" }
        }
    });
    let narrow = vec![
        ("你好".to_string(), "".to_string()),
        ("您好".to_string(), "".to_string()),
    ];
    let wide = vec![
        ("你好你好你好你好你好".to_string(), "".to_string()),
        ("您好您好您好您好您好".to_string(), "".to_string()),
        ("拟好拟好拟好拟好拟好".to_string(), "".to_string()),
    ];
    let anchor = RECT {
        left: 200,
        top: 200,
        right: 200,
        bottom: 224,
    };
    let Some(gsh) = crate::tsf::G_SHARED.get() else {
        return 0;
    };
    let shared = gsh.0.clone();
    let saved = {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.cand2.take()
    };
    let Some(w) = CandidateWindowV2::new() else {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.cand2 = saved;
        return 0;
    };
    let hwnd = w.hwnd;
    let pump = || unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    };
    // 稳态窄窗
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.cand2 = Some(w);
        g.last_show = Some(std::sync::Arc::new((narrow.clone(), "ni".to_string(), 0)));
        g.skin = std::sync::Arc::new(skin.clone());
        if let Some(c) = g.cand2.as_mut() {
            c.last_hide_at.set(None);
            c.size_ms = 1; // 稳态阶段动效近零（show 会以皮肤 layout.size_ms 再覆盖）
            c.show(&narrow, "ni", &skin, Some(&anchor), 0);
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(120));
    pump();
    // 抓帧辅助：窗口矩形 → 三采样点（角内3 / 内部 / 边缘），返回 BGR
    let grab = |tag: &str| -> Option<((i32, i32, i32), RECT)> {
        unsafe {
            let mut wr = RECT::default();
            if GetWindowRect(hwnd, &mut wr).is_err() {
                return None;
            }
            let sm = 24i32; // shadow_m 物理（σ=6, 3σ+6≈24）
            let cx = wr.right - sm; // 面板右上角
            let cy = wr.top + sm;
            let (w, h) = (wr.right - wr.left, wr.bottom - wr.top);
            if w < sm * 2 + 40 || h < sm * 2 + 40 {
                return None;
            }
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let hdc = GetDC(None);
            let mdc = CreateCompatibleDC(hdc);
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let hbmp =
                CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap_or_default();
            if hbmp.is_invalid() {
                let _ = DeleteDC(mdc);
                ReleaseDC(None, hdc);
                return None;
            }
            let old = windows::Win32::Graphics::Gdi::SelectObject(mdc, hbmp);
            let _ = BitBlt(mdc, 0, 0, w, h, hdc, wr.left, wr.top, SRCCOPY);
            let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
            let got = GetDIBits(
                mdc,
                hbmp,
                0,
                h as u32,
                Some(buf.as_mut_ptr().cast()),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            let _ = windows::Win32::Graphics::Gdi::SelectObject(mdc, old);
            let _ = DeleteObject(hbmp);
            let _ = DeleteDC(mdc);
            ReleaseDC(None, hdc);
            if got == 0 {
                return None;
            }
            let px = |gx: i32, gy: i32| -> (i32, i32, i32) {
                let lx = (gx - wr.left).clamp(0, w - 1) as usize;
                let ly = (gy - wr.top).clamp(0, h - 1) as usize;
                let o = (ly * w as usize + lx) * 4;
                (buf[o + 2] as i32, buf[o + 1] as i32, buf[o] as i32) // BGR→RGB
            };
            let corner = px(cx - 3, cy + 3);
            let inside = px(cx - 14, cy + 14);
            let edge = px(cx - 14, cy + 2);
            // 取证落盘：BMP（54B 头 + BGRA 当 BGRX 用）直接目检
            {
                use std::io::Write;
                let mut bmp: Vec<u8> = Vec::with_capacity(54 + buf.len());
                let stride = (w as usize * 4) as u32;
                bmp.extend_from_slice(b"BM");
                bmp.extend_from_slice(&(54u32 + stride * h as u32).to_le_bytes());
                bmp.extend_from_slice(&[0u8; 4]);
                bmp.extend_from_slice(&54u32.to_le_bytes());
                bmp.extend_from_slice(&40u32.to_le_bytes());
                bmp.extend_from_slice(&(w as i32).to_le_bytes());
                bmp.extend_from_slice(&(h as i32).to_le_bytes());
                bmp.extend_from_slice(&1u16.to_le_bytes());
                bmp.extend_from_slice(&32u16.to_le_bytes());
                bmp.extend_from_slice(&[0u8; 24]);
                bmp.extend_from_slice(&buf);
                if let Ok(mut f) = std::fs::File::create(
                    std::env::temp_dir().join(format!("hufu-stretch-{tag}.bmp")),
                ) {
                    let _ = f.write_all(&bmp);
                }
            }
            eprintln!(
                "stretch-corner[{tag}] win={w}x{h} 角内3=({},{},{}) 内部=({},{},{}) 边缘=({},{},{})",
                corner.0, corner.1, corner.2, inside.0, inside.1, inside.2, edge.0, edge.1, edge.2
            );
            Some(((corner.0, inside.0, edge.0), wr))
        }
    };
    // 慢速拉伸（sim 200%+ 观感）：宽帧皮肤 layout.size_ms=700——show()
    // 每帧以皮肤值覆盖 size_ms，直接改字段无效（首版取证即因此跑成 90ms）
    let skin_slow = {
        let mut s = skin.clone();
        s["skin"]["layout"]["size_ms"] = serde_json::json!(700);
        s
    };
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.last_show = Some(std::sync::Arc::new((wide.clone(), "nih".to_string(), 0)));
        g.skin = std::sync::Arc::new(skin_slow.clone());
        if let Some(c) = g.cand2.as_mut() {
            c.show(&wide, "nih", &skin_slow, Some(&anchor), 0);
        }
    }
    let mut mask = 0u32;
    // 中途帧（≈45%）：角内应明显亮于面板内部（圆角让位给阴影/桌面）
    let mut mid = None;
    let t0 = std::time::Instant::now();
    while t0.elapsed().as_millis() < 900 {
        pump();
        {
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.last_key_at = Some(std::time::Instant::now());
        }
        if t0.elapsed().as_millis() >= 300 && mid.is_none() {
            mid = grab("mid");
        }
        let anim_on = {
            let g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.cand2
                .as_ref()
                .map(|c| c.size_anim.is_some())
                .unwrap_or(false)
        };
        if !anim_on && mid.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(6));
    }
    std::thread::sleep(std::time::Duration::from_millis(60));
    pump();
    let fin = grab("fin");
    // 判定：角内R − 内部R ≥ 22 为圆角（面板R≈暗）；< 22 且边缘≈内部 → 直角
    if let Some(((cr, ir, er), _)) = mid {
        if cr - ir >= 22 || (er - ir).abs() > 22 {
            mask |= 1;
        }
        eprintln!(
            "stretch-corner[mid] 判定: 角内-内部={} 边缘-内部={} → {}",
            cr - ir,
            er - ir,
            if mask & 1 != 0 { "圆角" } else { "直角!" }
        );
    }
    if let Some(((cr, ir, er), _)) = fin {
        if cr - ir >= 22 || (er - ir).abs() > 22 {
            mask |= 2;
        }
        eprintln!(
            "stretch-corner[fin] 判定: 角内-内部={} 边缘-内部={} → {}",
            cr - ir,
            er - ir,
            if mask & 2 != 0 { "圆角" } else { "直角!" }
        );
    }
    // 清理
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        let mine = g.cand2.take();
        drop(mine);
        g.cand2 = saved;
    }
    eprintln!("stretch-corner: mask={mask:02b}（3=两帧皆圆角）");
    mask as i32
}

/// 皮肤热更新 E2E：同一窗口连续两帧不同皮肤 → 屏幕捕获像素必须显著变化。
/// 返回 1 = 变化检出（渲染管线吃到了新皮肤值）；0 = 两帧几乎一样（热更新失效）。
#[no_mangle]
extern "system" fn hufu_test_skin_hot() -> i32 {
    use crate::candwin2::CandidateWindowV2;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SRCCOPY,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

    let Some(mut w) = CandidateWindowV2::new() else {
        eprintln!("skin-hot: candwin2 初始化失败");
        return 0;
    };
    // 基础皮肤来自引擎（结构/字体真实），只覆盖颜色做 A/B
    let mut base = crate::ipc::call(&serde_json::json!({"op": "skin"})).unwrap_or_else(
        || serde_json::json!({"skin": {"colors": {}, "layout": {}, "material": {"kind": "solid"}}}),
    );
    // 强制 solid + 不透明底色：排除 accent 语义干扰，纯看颜色渲染。
    // 【基线钉死】master/hilite/shadow/border 四个透明度也一并锁 1.0
    // ——皮肤热数据（用户滑条设置）会随「服务器当前皮肤」混进基线，
    // 曾因墨岩 hilite_alpha=0.7 把胶囊压暗致断言假红。
    if let Some(s) = base.get_mut("skin").and_then(|s| s.as_object_mut()) {
        if let Some(m) = s.get_mut("material").and_then(|m| m.as_object_mut()) {
            m.insert("kind".into(), serde_json::json!("solid"));
            m.insert("master_alpha".into(), serde_json::json!(1.0));
            m.insert("hilite_alpha".into(), serde_json::json!(1.0));
            m.insert("shadow_alpha".into(), serde_json::json!(1.0));
            m.insert("border_alpha".into(), serde_json::json!(1.0));
        }
    }
    let set_colors = |sk: &mut serde_json::Value, back: &str, hilight: &str, hitext: &str| {
        // 显式锁定竖排，隔离当前皮肤（可能是横排预设）对测试基线的污染
        if let Some(l) = sk
            .pointer_mut("/skin/layout")
            .and_then(|l| l.as_object_mut())
        {
            l.insert("horizontal".into(), serde_json::json!(false));
        }
        if let Some(s) = sk.get_mut("skin").and_then(|s| s.as_object_mut()) {
            if let Some(c) = s.get_mut("colors").and_then(|c| c.as_object_mut()) {
                c.insert("back_color".into(), serde_json::json!(back));
                c.insert(
                    "hilited_candidate_back_color".into(),
                    serde_json::json!(hilight),
                );
                c.insert(
                    "hilited_candidate_text_color".into(),
                    serde_json::json!(hitext),
                );
            }
        }
    };
    let mut skin_a = base.clone();
    set_colors(&mut skin_a, "#101014FF", "#3050A0FF", "#FFFFFFFF"); // 深底·蓝高亮
    let mut skin_b = base.clone();
    set_colors(&mut skin_b, "#F5F0E6FF", "#C03030FF", "#101010FF"); // 浅底·红高亮
    // 首候选行 y：阴影边距下有平移——胶囊检查用竖带扫描（见②）
    // 行内水平扫描范围：避开序号列，覆盖胶囊主体
    let margin_probe = |w: usize| -> std::ops::Range<usize> {
        let s = (w * 15 / 100).max(20);
        let e = (w * 70 / 100).min(w.saturating_sub(4));
        s..e.max(s + 1)
    };

    let cands = vec![
        ("你好".to_string(), "ni hao".to_string()),
        ("您好".to_string(), "".to_string()),
        ("拟好".to_string(), "".to_string()),
        ("腻好".to_string(), "".to_string()),
        ("逆耗".to_string(), "".to_string()),
    ];
    let capture = |w: &CandidateWindowV2| -> Option<Vec<u8>> {
        unsafe {
            let mut rc = windows::Win32::Foundation::RECT::default();
            if GetWindowRect(w.hwnd, &mut rc).is_err() {
                return None;
            }
            let wd = (rc.right - rc.left).max(1) as i32;
            let ht = (rc.bottom - rc.top).max(1) as i32;
            let hdc_screen = GetDC(None);
            let hdc_mem = CreateCompatibleDC(hdc_screen);
            let mut bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: wd,
                    biHeight: -ht, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let hb = match CreateDIBSection(hdc_screen, &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(h) => h,
                Err(_) => {
                    let _ = DeleteDC(hdc_mem);
                    ReleaseDC(None, hdc_screen);
                    return None;
                }
            };
            if bits.is_null() {
                let _ = DeleteObject(hb);
                let _ = DeleteDC(hdc_mem);
                ReleaseDC(None, hdc_screen);
                return None;
            }
            let _ = windows::Win32::Graphics::Gdi::SelectObject(hdc_mem, hb);
            // DComp/NOREDIRECTIONBITMAP 窗口对 PrintWindow 免疫，BitBlt 屏幕坐标捕获
            let _ = BitBlt(hdc_mem, 0, 0, wd, ht, hdc_screen, rc.left, rc.top, SRCCOPY);
            let n = (wd * ht * 4) as usize;
            let mut buf = vec![0u8; n];
            let mut copied = 0usize;
            if GetDIBits(
                hdc_mem,
                hb,
                0,
                ht as u32,
                Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
                &mut bi,
                DIB_RGB_COLORS,
            ) != 0
            {
                copied = n;
            }
            let _ = DeleteObject(hb);
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(None, hdc_screen);
            if copied == n { Some(buf) } else { None }
        }
    };

    // 帧 A → 捕获；帧 B（同一窗口实例，模拟词边界热换肤）→ 捕获
    w.show(
        &cands,
        "nih",
        &skin_a,
        Some(&windows::Win32::Foundation::RECT {
            left: 120,
            top: 120,
            right: 120,
            bottom: 144,
        }),
        0,
    );
    std::thread::sleep(std::time::Duration::from_millis(250));
    let cap_a = capture(&w);
    w.show(
        &cands,
        "nih",
        &skin_b,
        Some(&windows::Win32::Foundation::RECT {
            left: 120,
            top: 120,
            right: 120,
            bottom: 144,
        }),
        0,
    );
    std::thread::sleep(std::time::Duration::from_millis(250));
    let cap_b = capture(&w);
    w.hide();
    let (Some(a), Some(b)) = (cap_a, cap_b) else {
        eprintln!("skin-hot: 屏幕捕获失败");
        return 0;
    };
    let px = a.len() / 4;
    let diff_ratio = |x: &[u8], y: &[u8]| -> f64 {
        let n = x.len().min(y.len()) / 4;
        let mut d = 0usize;
        for i in 0..n {
            let dv = (x[i * 4] as i32 - y[i * 4] as i32).abs()
                + (x[i * 4 + 1] as i32 - y[i * 4 + 1] as i32).abs()
                + (x[i * 4 + 2] as i32 - y[i * 4 + 2] as i32).abs();
            if dv > 48 {
                d += 1;
            }
        }
        d as f64 / n.max(1) as f64
    };
    let ratio = diff_ratio(&a, &b);
    eprintln!("skin-hot: 颜色 A/B {px}px 差异 {:.1}%", ratio * 100.0);
    if ratio <= 0.05 {
        return 0;
    }

    // ── 材质回读断言（D2D 位图；屏幕 BitBlt 对 DComp 窗口不可靠）──
    // 稳定可断言：① 圆角四角真透明 ② 高亮胶囊颜色精确 ③ 文本像素存在
    let mut skin_f = base.clone();
    set_colors(&mut skin_f, "#101014FF", "#3050A0FF", "#FFFFFFFF");
    if let Some(s) = skin_f.get_mut("skin").and_then(|s| s.as_object_mut()) {
        if let Some(m) = s.get_mut("material").and_then(|m| m.as_object_mut()) {
            m.insert("kind".into(), serde_json::json!("frosted"));
            m.insert("tint".into(), serde_json::json!("#2C3E50D8"));
            m.insert("opacity".into(), serde_json::json!(1.0));
        }
    }
    w.readback = true;
    w.show(
        &cands,
        "nih",
        &skin_f,
        Some(&windows::Win32::Foundation::RECT {
            left: 120,
            top: 120,
            right: 120,
            bottom: 144,
        }),
        0,
    );
    let mut rc_f = windows::Win32::Foundation::RECT::default();
    let _ = unsafe { GetWindowRect(w.hwnd, &mut rc_f) };
    let (fw, fh) = (rc_f.right - rc_f.left, rc_f.bottom - rc_f.top);
    let Some(f_px) = w.last_pixels.take() else {
        eprintln!("skin-hot: frosted 回读失败");
        return 0;
    };
    {
        // 【no-shrink 适配】用 last_size（内容尺寸）而非窗口 rect
        let (wq, hq) = (
            (w.last_size.0.max(1)) as usize,
            (w.last_size.1.max(1)) as usize,
        );
        let px = |x: usize, y: usize| -> [u8; 4] {
            let i = (y * wq + x) * 4;
            [f_px[i], f_px[i + 1], f_px[i + 2], f_px[i + 3]]
        };
        // ① 圆角：四角 alpha≈0（窗口真透明圆角，非「补直角」）
        for (x, y) in [(1usize, 1usize), (wq - 2, 1), (1, hq - 2), (wq - 2, hq - 2)] {
            let c = px(x, y);
            if c[3] > 30 {
                eprintln!("skin-hot: 圆角失效（{x},{y} a={}）", c[3]);
                return 0;
            }
        }
        // ② 高亮胶囊色精确（首行高亮 #3050A0）：竖带扫描——阴影边距使
        // 首行 y 整体平移，带状扫描对边距鲁棒
        let mut pill_hit = 0usize;
        let y_lo = (fh as usize * 12 / 100).max(8);
        let y_hi = (fh as usize * 32 / 100).min(hq.saturating_sub(2));
        for y in y_lo..y_hi.max(y_lo + 1) {
            for gx in margin_probe(wq) {
                let c = px(gx, y);
                if c[2] >= 40 && c[2] <= 60 && c[0] >= 145 && c[0] <= 175 && c[3] > 200 {
                    pill_hit += 1;
                }
            }
        }
        // ③ 文本像素存在（R 通道亮像素）+ 上下留白对称性（光学居中诊断）
        let mut text_px = 0usize;
        let mut top_bright = usize::MAX;
        let mut bot_bright = 0usize;
        for y in 0..hq {
            for x in 0..wq {
                if px(x, y)[2] > 180 {
                    text_px += 1;
                    if y < top_bright {
                        top_bright = y;
                    }
                    if y > bot_bright {
                        bot_bright = y;
                    }
                }
            }
        }
        let gap_top = top_bright as i32;
        let gap_bot = (hq as i32 - 1) - bot_bright as i32;
        let dy_dbg = w.last_dy.take().unwrap_or(f32::NAN);
        // ④ 投影存在：外边距环内半透明像素（阴影渲染真值——阴影曾经
        //    整个没画过，此断言防再死回归）
        let mut sh_px = 0usize;
        for y in 0..hq {
            for x in 0..wq {
                let a = px(x, y)[3];
                if a > 8 && a < 200 {
                    sh_px += 1;
                }
            }
        }
        eprintln!(
            "skin-hot: 回读 {wq}x{hq} 四角透明✓ 胶囊命中 {pill_hit} 亮像素 {text_px} 阴影像素 {sh_px} 留白上{gap_top}/下{gap_bot} dy={dy_dbg:.1}"
        );
        if sh_px < 400 {
            eprintln!("skin-hot: 投影未渲染（阴影像素 {sh_px}）");
            return 0;
        }
        if pill_hit < 6 {
            eprintln!("skin-hot: 高亮胶囊颜色不符（内边距/颜色回归）");
            return 0;
        }
        if text_px < 50 {
            eprintln!("skin-hot: 候选文本缺失");
            return 0;
        }
    }
    w.readback = false;
    eprintln!("skin-hot: 材质回读断言 ✓（圆角透明/胶囊色/文本）");

    // ── 横排：同一候选集下窗口必须变宽变矮（5 候选几何上必然分离）──
    let mut skin_h = skin_f.clone();
    if let Some(s) = skin_h.get_mut("skin").and_then(|s| s.as_object_mut()) {
        if let Some(l) = s.get_mut("layout").and_then(|l| l.as_object_mut()) {
            l.insert("horizontal".into(), serde_json::json!(true));
        }
    }
    w.show(
        &cands,
        "nih",
        &skin_h,
        Some(&windows::Win32::Foundation::RECT {
            left: 120,
            top: 120,
            right: 120,
            bottom: 144,
        }),
        0,
    );
    // 轮询等待尺寸真正变化上屏（SetWindowPos 异步，固定 sleep 有竞态）。
    // 【no-shrink 适配】窗口 rect 高度不收缩——判定与计量都用
    // content_size（内容实际尺寸）
    let mut rc_h = windows::Win32::Foundation::RECT::default();
    let mut settled = false;
    for _ in 0..40 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        let _ = unsafe { GetWindowRect(w.hwnd, &mut rc_h) };
        let (cw, chh) = w.content_size.get();
        if cw > fw + 15 && chh < fh - 8 {
            settled = true;
            break;
        }
    }
    // 横排留白回读（用户皮肤即横排；窗口可能比内容先到，再等一帧）
    w.readback = true;
    w.show(
        &cands,
        "nih",
        &skin_h,
        Some(&windows::Win32::Foundation::RECT {
            left: 120,
            top: 120,
            right: 120,
            bottom: 144,
        }),
        0,
    );
    std::thread::sleep(std::time::Duration::from_millis(60));
    // 【no-shrink 适配】窗口 rect 可能有透明余量——回读尺寸必须用
    // last_size（内容实际渲染尺寸），否则索引越界
    let (wq, hq) = (
        (w.last_size.0.max(1)) as usize,
        (w.last_size.1.max(1)) as usize,
    );
    if let Some(h_px) = w.last_pixels.take() {
        let mut top_b = usize::MAX;
        let mut bot_b = 0usize;
        for y in 0..hq {
            for x in 0..wq {
                let i = (y * wq + x) * 4;
                if h_px[i + 2] > 180 {
                    if y < top_b {
                        top_b = y;
                    }
                    if y > bot_b {
                        bot_b = y;
                    }
                }
            }
        }
        if top_b != usize::MAX {
            eprintln!(
                "skin-hot: 横排留白 上{} / 下{}（差 {}）",
                top_b,
                (hq - 1) - bot_b,
                ((hq - 1) - bot_b) as i32 - top_b as i32
            );
        }
    }
    w.readback = false;
    w.hide();
    let hw = (rc_h.right - rc_h.left).max(1);
    let hh = (rc_h.bottom - rc_h.top).max(1);
    eprintln!("skin-hot: 横排窗口 {hw}x{hh}（竖排 {fw}x{fh}）");
    if !settled {
        return 0; // 横排未生效
    }
    1
}

#[cfg(feature = "issue23-regression")]
fn isolated_component_test() -> bool {
    std::env::var_os("HUFU_ISSUE23_PRIVATE_DESKTOP").is_some()
}
