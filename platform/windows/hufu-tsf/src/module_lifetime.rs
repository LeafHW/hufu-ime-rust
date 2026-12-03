//! Keep the implementation image mapped through the end of a real Win32 thread,
//! including its Rust/CRT thread-exit callbacks. No work runs under DllMain.
use std::ffi::c_void;
use std::os::windows::io::IntoRawHandle;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, FreeLibrary, HANDLE, HMODULE};
use windows::Win32::System::LibraryLoader::{GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS};
use windows::Win32::System::Threading::*;

struct Watch {
    module: HMODULE,
    thread: HANDLE,
    wait: PTP_WAIT,
    on_exit: Option<fn(usize)>,
    id: usize,
}

unsafe extern "system" fn finished(instance: PTP_CALLBACK_INSTANCE, ctx: *mut c_void, _: PTP_WAIT, _: u32) {
    let watch = Box::from_raw(ctx.cast::<Watch>());
    FreeLibraryWhenCallbackReturns(instance, watch.module);
    if let Some(cleanup) = watch.on_exit {
        cleanup(watch.id);
    }
    CloseThreadpoolWait(watch.wait);
    let _ = CloseHandle(watch.thread);
}

impl Watch {
    fn prepare(on_exit: Option<fn(usize)>, id: usize) -> windows::core::Result<Box<Self>> {
        unsafe {
            let mut module = HMODULE::default();
            GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, PCWSTR(finished as *const () as _), &mut module)?;
            let mut w = Box::new(Self { module, thread: HANDLE::default(), wait: PTP_WAIT::default(), on_exit, id });
            match CreateThreadpoolWait(Some(finished), Some((&mut *w as *mut Self).cast()), None) {
                Ok(wait) => { w.wait = wait; Ok(w) }
                Err(error) => { let _ = FreeLibrary(module); Err(error) }
            }
        }
    }

    // After publication the wait owns the box. Its callback may run immediately.
    fn arm(mut self: Box<Self>, thread: HANDLE) -> *mut Self {
        self.thread = thread;
        let wait = self.wait;
        let ptr = Box::into_raw(self);
        unsafe { SetThreadpoolWait(wait, thread, None) };
        ptr
    }

    // Only before arming, or on the still-running watched thread while the
    // caller holds the DLL and there is no callback stack depending on this ref.
    unsafe fn cancel(self: Box<Self>) {
        SetThreadpoolWait(self.wait, HANDLE::default(), None);
        CloseThreadpoolWait(self.wait);
        if !self.thread.is_invalid() { let _ = CloseHandle(self.thread); }
        let _ = FreeLibrary(self.module);
    }
}

// This token can outlive the owner thread. Only the owner may cancel it,
// before the OS signals that thread; otherwise finished() owns all cleanup.
pub(super) struct OwnerWatch(*mut Watch);

impl OwnerWatch {
    pub(super) fn new(on_exit: fn(usize), id: usize) -> windows::core::Result<Self> {
        let watch = Watch::prepare(Some(on_exit), id)?;
        unsafe {
            match OpenThread(THREAD_SYNCHRONIZE, false, GetCurrentThreadId()) {
                Ok(thread) => Ok(Self(watch.arm(thread))),
                Err(error) => { watch.cancel(); Err(error) }
            }
        }
    }

    pub(super) unsafe fn cancel_on_owner(self) {
        Box::from_raw(self.0).cancel();
    }
}

pub(super) fn spawn_ipc(job: impl FnOnce() + Send + 'static) {
    let Ok(watch) = Watch::prepare(None, 0) else { return };
    match std::thread::Builder::new().spawn(job) {
        Ok(thread) => { watch.arm(HANDLE(thread.into_raw_handle())); }
        Err(_) => unsafe { watch.cancel() },
    }
}
