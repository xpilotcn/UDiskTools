//! 托盘常驻（v1.34）：任务栏通知区图标 + 左键恢复 / 右键菜单。
//!
//! 为什么手写：需求方要求"原生优先"，但 winit/eframe 没有托盘能力，而引 tray-icon
//! 之类 crate 会再带一层窗口与事件循环。这里只用 user32/shell32 的老 API：
//!
//! * `Shell_NotifyIconW` 加/删图标（`NOTIFYICONDATAW` 全量结构，x64 = 976 字节，有布局单测）；
//! * 托盘回调消息靠**替换窗口过程**（`SetWindowLongPtrW(GWLP_WNDPROC)` + `CallWindowProcW`
//!   转发老过程）——只认 `WM_APP+81`，其它一律原样转交，不碰 winit 自己的逻辑；
//! * 菜单用 `CreatePopupMenu` + `TrackPopupMenu`（同步返回选中项）。
//!
//! 事件不跨界：窗口过程只往 `FLAGS` 里置位，主线程每帧 `take_flags()` 取走，
//! 全程单线程，没有跨线程回调。

use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};

/// 托盘图标被左键点（单击 / 双击都算"我要看窗口"）
pub const FLAG_SHOW: u32 = 1;
/// 托盘图标被右键点（要弹菜单）
pub const FLAG_MENU: u32 = 2;

const WM_TRAY: u32 = 0x8000 + 81; // WM_APP + 81
const GWLP_WNDPROC: i32 = -4;
const NIM_ADD: u32 = 0;
const NIM_MODIFY: u32 = 1;
const NIM_DELETE: u32 = 2;
const NIF_MESSAGE: u32 = 0x01;
const NIF_ICON: u32 = 0x02;
const NIF_TIP: u32 = 0x04;
const IDI_APPLICATION: usize = 32512;
const IMAGE_ICON: u32 = 1;
const LR_DEFAULTCOLOR: u32 = 0;
const MF_STRING: u32 = 0x0000;
const TPM_RIGHTBUTTON: u32 = 0x0002;
const TPM_RETURNCMD: u32 = 0x0100;
const TPM_NONOTIFY: u32 = 0x0080;

static FLAGS: AtomicU32 = AtomicU32::new(0);
static OLD_PROC: AtomicIsize = AtomicIsize::new(0);

#[repr(C)]
struct NotifyIconDataW {
    cb_size: u32,
    hwnd: isize,
    u_id: u32,
    u_flags: u32,
    u_callback_message: u32,
    h_icon: isize,
    sz_tip: [u16; 128],
    dw_state: u32,
    dw_state_mask: u32,
    sz_info: [u16; 256],
    u_timeout_or_version: u32,
    sz_info_title: [u16; 64],
    dw_info_flags: u32,
    guid_item: [u8; 16],
    h_balloon_icon: isize,
}

#[link(name = "shell32")]
// SAFETY: shell32 官方导出，签名照 windows.h。
unsafe extern "system" {
    fn Shell_NotifyIconW(msg: u32, data: *mut NotifyIconDataW) -> i32;
}

#[link(name = "user32")]
// SAFETY: user32 官方导出，签名照 windows.h。
unsafe extern "system" {
    fn SetWindowLongPtrW(hwnd: isize, index: i32, value: isize) -> isize;
    fn CallWindowProcW(prev: isize, hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize;
    // 以下四个与 single.rs / icon.rs 里的声明必须一致（同名 extern 不允许签名不同）
    fn EnumWindows(
        cb: Option<unsafe extern "system" fn(*mut core::ffi::c_void, isize) -> i32>,
        l: isize,
    ) -> i32;
    fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
    fn IsWindowVisible(w: *mut core::ffi::c_void) -> i32;
    fn GetWindowTextLengthW(hwnd: isize) -> i32;
    fn LoadIconW(inst: isize, name: usize) -> isize;
    fn LoadImageW(inst: isize, name: *const u16, ty: u32, cx: i32, cy: i32, flags: u32) -> isize;
    fn GetModuleHandleW(name: *const u16) -> isize;
    fn DestroyIcon(icon: *mut core::ffi::c_void) -> i32;
    fn SetForegroundWindow(w: *mut core::ffi::c_void) -> i32;
    fn ShowWindow(w: *mut core::ffi::c_void, cmd: i32) -> i32;
    fn CreatePopupMenu() -> isize;
    fn AppendMenuW(menu: isize, flags: u32, id: usize, text: *const u16) -> i32;
    fn TrackPopupMenu(
        menu: isize,
        flags: u32,
        x: i32,
        y: i32,
        reserved: i32,
        hwnd: isize,
        rect: *const core::ffi::c_void,
    ) -> i32;
    fn DestroyMenu(menu: isize) -> i32;
    fn GetCursorPos(p: *mut [i32; 2]) -> i32;
    fn PostMessageW(hwnd: isize, msg: u32, wp: usize, lp: isize) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// SAFETY: `wnd_proc` 由系统在消息循环线程上调用；`hwnd` 是有效窗口句柄，其余参数按 Win32 约定给出。
unsafe extern "system" fn wnd_proc(hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize {
    if msg == WM_TRAY {
        // lparam 低位是鼠标消息
        match (lp as u32) & 0xFFFF {
            0x0202 | 0x0203 => {
                // WM_LBUTTONUP / WM_LBUTTONDBLCLK
                FLAGS.fetch_or(FLAG_SHOW, Ordering::SeqCst);
                // SAFETY: `hwnd` 来自消息参数，是本进程注册的隐藏窗口；`bring_back` 只做显示/置前。
                unsafe { bring_back(hwnd) };
            }
            0x0205 => {
                // WM_RBUTTONUP：先叫回窗口（最小化时 egui 没有帧，菜单得等它有帧才能画）
                FLAGS.fetch_or(FLAG_MENU, Ordering::SeqCst);
                // SAFETY: 同上，`WM_LBUTTONUP` 分支里的同一个 `hwnd`。
                unsafe { bring_back(hwnd) };
            }
            _ => {}
        }
        return 0;
    }
    let prev = OLD_PROC.load(Ordering::SeqCst);
    if prev != 0 {
        // SAFETY: `prev` 是 `SetWindowLongPtrW` 返回的原窗口过程，非 0 才转发；参数原样透传，符合子类化约定。
        return unsafe { CallWindowProcW(prev, hwnd, msg, wp, lp) };
    }
    0
}

/// 把窗口从"最小化 / 隐藏"状态拉回前台。
///
/// 为什么不只发 `ViewportCommand`：窗口最小化或 `Visible(false)` 时 winit 不再派发
/// 重绘，egui 的 `update` 不跑，托盘事件就永远读不到——所以恢复这一步必须发生在
/// 窗口过程里（同步），egui 那边只做幂等补刀。
// SAFETY: `hwnd` 由窗口过程传入，是系统给的有效句柄。
unsafe fn bring_back(hwnd: isize) {
    let h = hwnd as *mut core::ffi::c_void;
    // SAFETY: 前置条件见上面的函数级 SAFETY（hwnd 是本进程窗口）。
    unsafe {
        ShowWindow(h, 9); // SW_RESTORE
        ShowWindow(h, 5); // SW_SHOW（隐藏状态时 RESTORE 不顶用）
        SetForegroundWindow(h);
    }
}

// SAFETY: `lp` 是 EnumWindows 回传的、调用方传入的 `*mut Vec<isize>`（见 `Tray::init`），同步枚举期间有效。
unsafe extern "system" fn enum_cb(hwnd: *mut core::ffi::c_void, lp: isize) -> i32 {
    let me = std::process::id();
    let mut pid = 0u32;
    let h = hwnd as isize;
    // SAFETY: `h` 由系统给出；`&mut pid` 是本地变量。
    unsafe { GetWindowThreadProcessId(h, &mut pid) };
    if pid == me {
        // SAFETY: `lp` 就是 `Tray::init` 传出的 `*mut Vec<isize>`，只在本次同步枚举内被调用，独占可变借用成立。
        let out = unsafe { &mut *(lp as *mut Vec<isize>) };
        out.push(h);
    }
    1
}

/// 托盘句柄；`Drop` 时自动移除图标
pub struct Tray {
    hwnd: isize,
    icon: isize,
    own_icon: bool,
    tip: String,
}

/// 右键菜单的选择
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuPick {
    Show,
    Hide,
    Exit,
}
impl Tray {
    /// 建托盘图标。`tip` 是悬停文字（超过 64 个 UTF-16 会被截断，系统限制）。
    pub fn init(tip: &str) -> Option<Tray> {
        // SAFETY: 窗口类注册、建窗、挂图标都在本函数同一条线程上完成；`EnumWindows` 用的 `wins` 是本地 Vec，枚举期间存活。
        unsafe {
            // 挑主窗口：优先「可见 + 有标题」的，退一步要「有标题」，再不行取第一个
            let mut wins: Vec<isize> = Vec::new();
            EnumWindows(Some(enum_cb), &mut wins as *mut Vec<isize> as isize);
            let scored = |h: isize| -> (bool, bool) {
                let vis = IsWindowVisible(h as *mut core::ffi::c_void) != 0;
                let titled = GetWindowTextLengthW(h) > 0;
                (vis, titled)
            };
            crate::log::info(format!("托盘：本进程顶层窗口 {} 个", wins.len()));
            let hwnd = wins
                .iter()
                .copied()
                .find(|h| scored(*h) == (true, true))
                .or_else(|| wins.iter().copied().find(|h| scored(*h).1))
                .or_else(|| wins.first().copied())
                .unwrap_or(0);
            crate::log::info(format!("托盘：主窗口句柄 {hwnd}"));
            // 优先用 exe 里的图标资源（winres 生成的是 id 1），取不到再现画，最后才退回系统默认
            let hmod = GetModuleHandleW(std::ptr::null());
            // MAKEINTRESOURCE(1)：把 1 当成资源 id，而不是字符串指针
            let res = std::ptr::without_provenance::<u16>(1);
            let mut icon = 0;
            // v1.40：16 px 取不到就往上试——.ico 里没那一档时 LoadImage 会挑最近的，但资源段缺失时全 0
            for px in [16, 32, 48] {
                icon = LoadImageW(hmod, res, IMAGE_ICON, px, px, LR_DEFAULTCOLOR);
                if icon != 0 {
                    break;
                }
            }
            let mut own = icon != 0;
            if icon == 0 {
                // v1.40：exe 资源段没图标（比如构建时没找到 rc.exe）时不要摆出系统默认图标
                if let Some(h) = crate::icon::make_hicon(16) {
                    crate::log::warn("托盘：exe 里没取到图标资源，改用现画的品牌图标");
                    icon = h;
                    own = true;
                }
            }
            if icon == 0 {
                icon = LoadIconW(0, IDI_APPLICATION);
            }
            if icon == 0 {
                crate::log::warn("托盘：取不到图标");
                return None;
            }
            let mut t = Tray {
                hwnd,
                icon,
                own_icon: own,
                tip: tip.to_string(),
            };
            if !t.add() {
                crate::log::warn("托盘：Shell_NotifyIcon 加图标失败");
                return None;
            }
            // 替换窗口过程（老过程存起来，回调里原样转发）
            let prev = SetWindowLongPtrW(
                hwnd,
                GWLP_WNDPROC,
                // SAFETY: `wnd_proc` 的签名与 `WNDPROC` 一致，这里只取地址当函数指针传，不在此处调用。
                wnd_proc as unsafe extern "system" fn(isize, u32, usize, isize) -> isize as usize
                    as isize,
            );
            if prev != 0 {
                OLD_PROC.store(prev, Ordering::SeqCst);
            } else {
                // 换不上窗口过程 = 点了没反应，别留一个死图标
                crate::log::warn("托盘：替换窗口过程失败");
                t.remove();
                return None;
            }
            Some(t)
        }
    }

    fn data(&self) -> NotifyIconDataW {
        let mut d = NotifyIconDataW {
            cb_size: std::mem::size_of::<NotifyIconDataW>() as u32,
            hwnd: self.hwnd,
            u_id: 1,
            u_flags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            u_callback_message: WM_TRAY,
            h_icon: self.icon,
            sz_tip: [0u16; 128],
            dw_state: 0,
            dw_state_mask: 0,
            sz_info: [0u16; 256],
            u_timeout_or_version: 0,
            sz_info_title: [0u16; 64],
            dw_info_flags: 0,
            guid_item: [0u8; 16],
            h_balloon_icon: 0,
        };
        // sz_tip 上限 128 个 UTF-16（含结尾），超了直接截断
        let w: Vec<u16> = self.tip.encode_utf16().take(127).collect();
        d.sz_tip[..w.len()].copy_from_slice(&w);
        d
    }

    fn add(&mut self) -> bool {
        let mut d = self.data();
        // SAFETY: `d` 是本地 `NOTIFYICONDATAW`，`cbSize` 已按结构体大小填好；`NIM_ADD` 会复制内容，不保留指针。
        unsafe { Shell_NotifyIconW(NIM_ADD, &mut d) != 0 }
    }

    /// 改了 `tip`（例如包数量变化）后刷新悬停文字
    pub fn set_tip(&mut self, tip: &str) {
        if self.tip == tip {
            return;
        }
        self.tip = tip.to_string();
        let mut d = self.data();
        // SAFETY: 同 `add`：本地结构体、`cbSize` 正确，`NIM_MODIFY` 只读本次调用期间的数据。
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut d) };
    }

    fn remove(&mut self) {
        let mut d = self.data();
        // SAFETY: 同上：本地结构体、`cbSize` 正确，`NIM_DELETE` 按 uID 删该图标。
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &mut d);
        }
    }

    /// 取走并清空累积的托盘事件
    pub fn take_flags() -> u32 {
        FLAGS.swap(0, Ordering::SeqCst)
    }

    /// 弹右键菜单（同步），返回用户选的那一项
    pub fn popup(&self) -> Option<MenuPick> {
        // SAFETY: 弹菜单用的都是本地句柄（`CreatePopupMenu` 创建、用完 `DestroyMenu`），`d` 的 `cbSize` 已填。
        unsafe {
            let menu = CreatePopupMenu();
            if menu == 0 {
                return None;
            }
            let show_t = wide("显示主窗口");
            let hide_t = wide("隐藏窗口");
            let exit_t = wide("退出 UDiskTools");
            AppendMenuW(menu, MF_STRING, 1, show_t.as_ptr());
            AppendMenuW(menu, MF_STRING, 3, hide_t.as_ptr());
            AppendMenuW(menu, MF_STRING, 2, exit_t.as_ptr());
            let mut pt = [0i32; 2];
            GetCursorPos(&mut pt);
            // 不先抢前台，菜单点外面关不掉（这是 Shell_NotifyIcon 的老毛病）
            SetForegroundWindow(self.hwnd as *mut core::ffi::c_void);
            let pick = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                pt[0],
                pt[1],
                0,
                self.hwnd,
                std::ptr::null(),
            );
            DestroyMenu(menu);
            // 让菜单随后的 WM_NULL 把菜单关干净
            PostMessageW(self.hwnd, 0, 0, 0);
            match pick {
                1 => Some(MenuPick::Show),
                3 => Some(MenuPick::Hide),
                2 => Some(MenuPick::Exit),
                _ => None,
            }
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.remove();
        // SAFETY: `icon` 只在 `own_icon` 为真时由 `add` 创建，`Drop` 里销毁一次，之后随结构体一起消失。
        unsafe {
            if self.own_icon && self.icon != 0 {
                DestroyIcon(self.icon as *mut core::ffi::c_void);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NOTIFYICONDATAW 在 x64 上是 976 字节；布局错了一位，`Shell_NotifyIconW`
    /// 就会读到别的字段（图标出不来或把 szInfo 当版本号）。
    #[test]
    fn notify_icon_data_layout() {
        assert_eq!(std::mem::size_of::<NotifyIconDataW>(), 976);
    }
}
