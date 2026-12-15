//! Optional UFlinux desktop formatter. Keep standalone builds and recovery
//! environments usable without the desktop or a build dependency on ICU.
use std::{ffi::c_char, sync::OnceLock};
type Format = unsafe extern "C" fn(i32, f64, *mut c_char, i32) -> i32;

pub fn render(style: i32, value: f64) -> Option<String> {
    static FORMAT: OnceLock<Option<Format>> = OnceLock::new();
    let format = (*FORMAT.get_or_init(|| {
        // SAFETY: resolve the versioned session formatter once. The handle
        // stays open for this process, including thread cache destructors.
        unsafe {
            let lib = libc::dlopen(
                c"libuflinux-format.so.1".as_ptr(),
                libc::RTLD_LOCAL | libc::RTLD_NOW,
            );
            if lib.is_null() {
                return None;
            }
            let ptr = libc::dlsym(lib, c"uf_session_format".as_ptr());
            if ptr.is_null() {
                return None;
            }
            Some(std::mem::transmute::<*mut libc::c_void, Format>(ptr))
        }
    }))?;
    let mut buffer = [0u8; 768];
    // SAFETY: the C interface writes at most the supplied byte count.
    let len = unsafe {
        format(
            style,
            value,
            buffer.as_mut_ptr().cast(),
            buffer.len() as i32,
        )
    };
    if len <= 0 {
        return None;
    }
    std::str::from_utf8(buffer.get(..len as usize)?)
        .ok()
        .map(str::to_owned)
}
