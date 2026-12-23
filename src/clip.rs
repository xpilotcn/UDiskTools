//! 读系统剪贴板里的文本（只读）。
//!
//! egui 只给了"写"的接口（`Context::copy_text`），没有"读"。而文本框的右键菜单要
//! "粘贴"就必须自己把系统剪贴板读回来——Ctrl+V 能粘贴是因为 eframe 的 `clipboard`
//! 特性把 winit 收到的 `Paste` 事件带了文本进来，菜单点击没有这条链路。
//!
//! 和 `picker.rs` 一样手写 FFI，不引第三方 crate（体积敏感，NFR-02）。

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;

    const CF_UNICODETEXT: u32 = 13;

    #[link(name = "user32")]
    // SAFETY: user32 官方导出（剪贴板），签名照 windows.h。
    unsafe extern "system" {
        fn OpenClipboard(hwnd_new_owner: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn GetClipboardData(format: u32) -> *mut c_void;
    }

    #[link(name = "kernel32")]
    // SAFETY: kernel32 官方导出（全局内存），签名照 windows.h。
    unsafe extern "system" {
        fn GlobalLock(hmem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(hmem: *mut c_void) -> i32;
        fn GlobalSize(hmem: *mut c_void) -> usize;
    }

    /// 读剪贴板文本。剪贴板被别的进程占着时最多重试 4 次（每次 30 ms）。
    ///
    /// 返回 `None` 表示"没拿到"（被占用 / 没有文本 / 空串以外读失败），
    /// 调用方按"粘贴成空操作"处理即可，不要当成错误弹窗。
    pub fn read_text() -> Option<String> {
        let mut opened = false;
        for _ in 0..4 {
            // SAFETY: `OpenClipboard` 无指针参数，失败最多重试 4 次。
            unsafe {
                if OpenClipboard(std::ptr::null_mut()) != 0 {
                    opened = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        if !opened {
            return None;
        }

        // SAFETY: 这一段全程持有剪贴板（`OpenClipboard` 已成功）：`GetClipboardData` 的句柄在 `CloseClipboard` 前有效，`GlobalLock` 后的指针按 `GlobalSize` 定长借用，`GlobalUnlock` 在借用结束前调用。
        let text = unsafe {
            if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
                None
            } else {
                let h = GetClipboardData(CF_UNICODETEXT);
                if h.is_null() {
                    None
                } else {
                    let p = GlobalLock(h) as *const u16;
                    if p.is_null() {
                        None
                    } else {
                        let bytes = GlobalSize(h);
                        // GlobalSize 是字节数；末尾通常带一个 NUL，按最坏情况减一个
                        let cap = (bytes / 2).saturating_sub(1);
                        let slice = std::slice::from_raw_parts(p, cap);
                        let end = slice.iter().position(|&c| c == 0).unwrap_or(cap);
                        let s = String::from_utf16_lossy(&slice[..end]);
                        let _ = GlobalUnlock(h);
                        Some(s)
                    }
                }
            }
        };
        // SAFETY: `CloseClipboard` 与前面的 `OpenClipboard` 成对，无指针参数。
        unsafe {
            CloseClipboard();
        }
        text
    }
}

#[cfg(windows)]
pub use imp::read_text;

/// 非 Windows 平台（理论上不会用到）：一律读不到。
#[cfg(not(windows))]
pub fn read_text() -> Option<String> {
    None
}
