//! 单实例：同一套数据目录只允许一个"会写盘"的进程。
//!
//! 为什么需要：`catalog.json` 是单文件、整份覆盖写。双击两次开出两个实例后，
//! 两边各自持有一份内存清单，后保存的把先保存的整个盖掉——刚导入的包、
//! 刚删掉的行、`update_fail` 标记都会凭空消失。v1.20 为了同一个原因已经放弃
//! "并发替换两个包"，双开正好从背面绕过这层保护。
//!
//! 做法：命名互斥量（`Local\` 限定当前登录会话），名字带上数据目录的哈希——
//! 用不同 `--root` 管理两套库是合理场景，不该互相锁。只读的 CLI
//! （`--check-update` / `--shot` / `--bench` / `--help` …）不进这套闸门。

use std::ffi::c_void;
use std::path::Path;

type Handle = *mut c_void;

const ERROR_ALREADY_EXISTS: u32 = 183;
/// 第二个实例的退出码：让人能从 `$LASTEXITCODE` 认出"已经在跑了"
pub const EXIT_ALREADY_RUNNING: i32 = 4;

/// 互斥量句柄：Drop 时释放（进程退出也会释放，这里只是收拾干净）
pub struct Guard {
    handle: Handle,
}

/// 获取结果
pub enum Acquire {
    /// 拿到了，本进程是唯一会写盘的那个
    Ok(Guard),
    /// 已有实例
    Busy,
    /// 建不出来（权限等），按"不受管"处理，不阻塞启动
    Failed(String),
}

#[link(name = "kernel32")]
// SAFETY: kernel32 官方导出，签名照 windows.h。
unsafe extern "system" {
    fn CreateMutexW(attr: *const c_void, owner: i32, name: *const u16) -> Handle;
    fn CloseHandle(h: Handle) -> i32;
    fn GetLastError() -> u32;
}

#[link(name = "user32")]
// SAFETY: user32 官方导出，签名照 windows.h。
unsafe extern "system" {
    fn EnumWindows(cb: Option<unsafe extern "system" fn(Handle, isize) -> i32>, l: isize) -> i32;
    fn GetWindowTextW(w: Handle, buf: *mut u16, n: i32) -> i32;
    fn IsWindowVisible(w: Handle) -> i32;
    fn ShowWindow(w: Handle, cmd: i32) -> i32;
    fn SetForegroundWindow(w: Handle) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 数据目录 → 互斥量名。路径先小写（Windows 不区分大小写），再用 FNV-1a 压成 16 位十六进制。
fn mutex_name(root: &Path) -> String {
    let key = root
        .canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .to_lowercase();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    format!(r"Local\UDiskTools-{h:016x}")
}

/// 尝试成为唯一实例
pub fn acquire(root: &Path) -> Acquire {
    let name = wide(&mutex_name(root));
    // SAFETY: `name` 是以 NUL 结尾的宽字符串（`wide()` 产出，调用期间存活），其余参数取默认值。
    let h = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if h.is_null() {
        // SAFETY: `GetLastError` 无指针参数，只读本线程的错误码。
        return Acquire::Failed(format!("CreateMutexW 失败（错误码 {}）", unsafe {
            GetLastError()
        }));
    }
    // SAFETY: 同上，读本线程错误码判断是否已有同名实例。
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // 这个句柄也要关，否则会多留一个引用
        // SAFETY: `h` 是 `CreateMutexW` 刚返回的有效句柄，此时还没有别的持有者。
        unsafe { CloseHandle(h) };
        return Acquire::Busy;
    }
    Acquire::Ok(Guard { handle: h })
}

impl Drop for Guard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `handle` 是 `Drop` 里的自有句柄，判空后关闭一次，不会重复关闭。
            unsafe { CloseHandle(self.handle) };
        }
    }
}

/// 把已经开着的窗口拉到前台（第二个实例被拒时，让用户看见那一个而不是"什么都没发生"）
pub fn focus_existing(title: &str) -> bool {
    let want: Vec<u16> = title.encode_utf16().collect();
    // SAFETY: `&want` 作为 `l` 传给 `enum_cb`，EnumWindows 同步枚举期间 `want` 一直存活。
    let found = unsafe { EnumWindows(Some(enum_cb), &want as *const Vec<u16> as isize) };
    // 回调返回 0 表示"找到了、停止枚举"，所以 EnumWindows 返回 0
    found == 0
}

// SAFETY: `enum_cb` 由 EnumWindows 调用；`l` 是调用点传出的 `*const Vec<u16>`。
unsafe extern "system" fn enum_cb(h: Handle, l: isize) -> i32 {
    // SAFETY: `h` 由系统给出，`IsWindowVisible` 只读它。
    if unsafe { IsWindowVisible(h) } == 0 {
        return 1;
    }
    // SAFETY: `l` 就是调用点传的 `&want`（`*const Vec<u16>`），同步枚举期间有效且不再被改。
    let want = unsafe { &*(l as *const Vec<u16>) };
    let mut buf = [0u16; 512];
    // SAFETY: `buf` 是本地 512 长数组，`GetWindowTextW` 按给定长度写入并返回实际字符数。
    let n = unsafe { GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32) };
    if n <= 0 {
        return 1;
    }
    if &buf[..n as usize] == want.as_slice() {
        // SAFETY: `h` 是标题匹配上的本进程窗口；`ShowWindow`/`SetForegroundWindow` 只作用于它。
        unsafe {
            ShowWindow(h, 9); // SW_RESTORE
            SetForegroundWindow(h);
        }
        return 0;
    }
    1
}
