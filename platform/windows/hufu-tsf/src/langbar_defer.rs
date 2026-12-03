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
