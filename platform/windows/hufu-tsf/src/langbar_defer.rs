//! Owner-STA mailbox. The STATIC class belongs to USER32; our callback exists
//! only on this instance. No process-wide window class retains a DLL address.
use std::cell::Cell;
use std::sync::{Mutex, atomic::{AtomicUsize, Ordering}};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;
use crate::module_lifetime::OwnerWatch;

pub(super) const DEFER: u32 = 0x8002;
pub(super) const MODE_SYNC: u32 = 0x8003;
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
struct Target { id: usize, sta: usize, hwnd: isize }
static TARGETS: Mutex<Vec<Target>> = Mutex::new(Vec::new());
thread_local! {
    static IN_PROC: Cell<bool> = const { Cell::new(false) };
    // OS thread IDs can be reused before the wait callback runs.
    static STA_ID: usize = NEXT_ID.fetch_add(1, Ordering::Relaxed);
}

fn forget(id: usize) {
    TARGETS.lock().unwrap_or_else(|p| p.into_inner()).retain(|t| t.id != id);
}

pub(super) fn post(message: u32, this_sta: bool) -> bool {
    let sta = STA_ID.with(|id| *id);
    let targets = TARGETS.lock().unwrap_or_else(|p| p.into_inner());
    let Some(t) = targets.iter().rev().find(|t| !this_sta || t.sta == sta) else { return false };
    // Serialize handle lookup AND the asynchronous post with withdrawal.
    unsafe { PostMessageW(HWND(t.hwnd as _), message, WPARAM(t.id), LPARAM(0)).is_ok() }
}

unsafe extern "system" fn dispatch(h: HWND, msg: u32, w: WPARAM, l: LPARAM, id: usize, _: usize) -> LRESULT {
    let nested = IN_PROC.with(|s| s.replace(true));
    let result = if w.0 == id && (msg == DEFER || msg == MODE_SYNC) {
        if msg == MODE_SYNC { crate::tsf::defer_apply_chinese_sync(); }
        else { super::langbar::apply_deferred_mode(); }
        LRESULT(0)
    } else {
        if msg == WM_NCDESTROY {
            forget(id);
            let _ = RemoveWindowSubclass(h, Some(dispatch), id);
        }
        DefSubclassProc(h, msg, w, l)
    };
    IN_PROC.with(|s| s.set(nested));
    result
}

pub(super) struct Mailbox { id: usize, sta: usize, watch: OwnerWatch }

impl Mailbox {
    pub(super) fn new() -> Option<Self> {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let sta = STA_ID.with(|id| *id);
        let watch = OwnerWatch::new(forget, id).ok()?;
        unsafe {
            let window = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("HuFu defer"),
                WS_POPUP, 0, 0, 0, 0, HWND_MESSAGE, None, None, None);
            let Ok(h) = window else { watch.cancel_on_owner(); return None };
            if !SetWindowSubclass(h, Some(dispatch), id, 0).as_bool() {
                let _ = DestroyWindow(h);
                watch.cancel_on_owner();
                return None;
            }
            TARGETS.lock().unwrap_or_else(|p| p.into_inner()).push(Target {
                id, sta, hwnd: h.0 as isize,
            });
        }
        Some(Self { id, sta, watch })
    }

    pub(super) fn close(self) {
        let sta = STA_ID.with(|id| *id);
        if sta != self.sta { return; }
        let target = {
            let mut targets = TARGETS.lock().unwrap_or_else(|p| p.into_inner());
            targets.iter().position(|t| t.id == self.id && t.sta == sta).map(|i| targets.remove(i))
        };
        let Some(t) = target else {
            // WM_NCDESTROY has already removed this window. The unique STA
            // identity proves that its thread-exit wait cannot have fired.
            if !IN_PROC.with(Cell::get) { unsafe { self.watch.cancel_on_owner() }; }
            return;
        };
        unsafe {
            let h = HWND(t.hwnd as _);
            let detached = RemoveWindowSubclass(h, Some(dispatch), self.id).as_bool();
            let destroyed = DestroyWindow(h).is_ok();
            if (detached || destroyed) && !IN_PROC.with(Cell::get) {
                self.watch.cancel_on_owner();
            }
            // A nested Deactivate may still return through dispatch(). In that
            // case the owner-thread wait releases the lease after thread exit.
        }
    }
}

// Linked only into the private regression DLL.
#[cfg(feature = "issue23-regression")]
#[no_mangle]
unsafe extern "system" fn hufu_issue23_component_test(rejecting_manager: *mut std::ffi::c_void) -> u32 {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use windows::core::Interface;
    use windows::Win32::UI::TextServices::ITfLangBarItemMgr;

    let Some(manager) = ITfLangBarItemMgr::from_raw_borrowed(&rejecting_manager) else { return 1 };
    if crate::langbar::install(manager).is_ok() || post(MODE_SYNC, false) { return 2; }

    let Some(first) = Mailbox::new() else { return 3 };
    let Some(second) = Mailbox::new() else { return 4 };
    // Exercise actual owner-thread dispatch of a deferred update. No service,
    // compartment, conversion engine or named pipe is attached to this station.
    if !post(DEFER, true) { return 5; }
    let mut msg = MSG::default();
    if !PeekMessageW(&mut msg, None, DEFER, DEFER, PM_REMOVE).as_bool() ||
        msg.wParam.0 != second.id { return 6; }
    let second_hwnd = msg.hwnd;
    DispatchMessageW(&msg);
    second.close();
    if IsWindow(second_hwnd).as_bool() || !post(MODE_SYNC, false) { return 7; }
    if !PeekMessageW(&mut msg, None, MODE_SYNC, MODE_SYNC, PM_REMOVE).as_bool() ||
        msg.wParam.0 != first.id { return 8; }
    let first_hwnd = msg.hwnd;
    DispatchMessageW(&msg);
    first.close();
    if IsWindow(first_hwnd).as_bool() || post(MODE_SYNC, false) { return 9; }

    // A worker posts while its window is still live; leave that message pending
    // across orderly close, and verify that no new target can be selected.
    let Some(pending) = Mailbox::new() else { return 10 };
    let (tx, rx) = mpsc::channel();
    crate::module_lifetime::spawn_ipc(move || { let _ = tx.send(post(MODE_SYNC, false)); });
    if rx.recv_timeout(Duration::from_secs(5)) != Ok(true) { return 11; }
    pending.close();
    if post(MODE_SYNC, false) { return 12; }
    while PeekMessageW(&mut msg, None, MODE_SYNC, MODE_SYNC, PM_REMOVE).as_bool() {
        DispatchMessageW(&msg);
    }

    // End the owning GUI thread without normal mailbox teardown, keeping the
    // host's outer load reference throughout. Wait for actual target withdrawal.
    if std::thread::spawn(|| Mailbox::new().is_some()).join().ok() != Some(true) { return 13; }
    let until = Instant::now() + Duration::from_secs(5);
    while !TARGETS.lock().unwrap_or_else(|p| p.into_inner()).is_empty() {
        if Instant::now() >= until { return 14; }
        std::thread::sleep(Duration::from_millis(1));
    }
    0
}

#[cfg(feature = "issue23-regression")]
#[no_mangle]
extern "system" fn hufu_issue23_published_targets() -> usize {
    TARGETS.lock().unwrap_or_else(|p| p.into_inner()).len()
}
