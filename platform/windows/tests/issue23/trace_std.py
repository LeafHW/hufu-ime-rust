"""Mark LazyKey operations in the private CI toolchain for allocation attribution."""
import pathlib
import sys

path = pathlib.Path(sys.argv[1]) / "lib/rustlib/src/rust/library/std/src/sys/thread_local/key/windows.rs"
source = path.read_text(encoding="utf-8")
alloc = "let key = unsafe { c::TlsAlloc() };"
free = "let r = c::TlsFree(key);"
assert source.count(alloc) == 2 and source.count(free) == 1

# A fixed-size write avoids allocating memory or entering Rust stdio/TLS.
trace = r"""
#[cfg(target_env = "gnu")]
fn trace_key(op: u8, index: u32, owner: usize) {
    unsafe extern "system" {
        fn GetStdHandle(kind: u32) -> *mut crate::ffi::c_void;
        fn WriteFile(handle: *mut crate::ffi::c_void, data: *const u8, len: u32,
                     written: *mut u32, overlapped: *mut crate::ffi::c_void) -> i32;
        fn GetLastError() -> u32;
        fn SetLastError(err: u32);
    }
    fn hex(mut value: u64, dest: &mut [u8]) {
        for slot in dest.iter_mut().rev() {
            *slot = b"0123456789abcdef"[(value & 15) as usize];
            value >>= 4;
        }
    }
    let mut msg = *b"lazykey ? index=00000000 owner=0000000000000000\n";
    msg[8] = op;
    hex(index as u64, &mut msg[16..24]);
    hex(owner as u64, &mut msg[31..47]);
    unsafe {
        let saved = GetLastError();
        let mut n = 0;
        WriteFile(GetStdHandle(-12i32 as u32), msg.as_ptr(), msg.len() as u32,
                  &mut n, crate::ptr::null_mut());
        SetLastError(saved);
    }
}
"""
source = source.replace("pub type Key = u32;", trace + "\npub type Key = u32;")
source = source.replace(alloc, alloc + "\n            trace_key(b'A', key, self as *const Self as usize);")
source = source.replace(free, free + "\n                    if r == c::TRUE { trace_key(b'F', key, self as *const Self as usize); }")
path.write_text(source, encoding="utf-8")
