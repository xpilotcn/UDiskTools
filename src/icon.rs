//! S3：从 exe 提取真实图标。
//! 链路：`PrivateExtractIconsW`（可取 48/64 px）→ HICON → 32bpp 自顶向下 DIB section
//! → `DrawIconEx` 渲染 → 读出 BGRA 转 RGBA。全程只用 user32/gdi32，不引第三方库。

use std::ffi::c_void;

type Handle = *mut c_void;

#[repr(C)]
struct BitmapInfoHeader {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    x_ppm: i32,
    y_ppm: i32,
    clr_used: u32,
    clr_important: u32,
}

#[repr(C)]
struct BitmapInfo {
    header: BitmapInfoHeader,
    colors: [u32; 1],
}

#[link(name = "user32")]
// SAFETY: 以下为 user32 官方导出，签名与 windows.h 逐字对应；每个调用点各自在 `unsafe` 块上写明前置条件。
unsafe extern "system" {
    fn PrivateExtractIconsW(
        file: *const u16,
        index: i32,
        cx: i32,
        cy: i32,
        icons: *mut Handle,
        ids: *mut u32,
        count: u32,
        flags: u32,
    ) -> u32;
    fn DrawIconEx(
        hdc: Handle,
        x: i32,
        y: i32,
        icon: Handle,
        cx: i32,
        cy: i32,
        step: u32,
        brush: Handle,
        flags: u32,
    ) -> i32;
    fn DestroyIcon(icon: Handle) -> i32;
}

#[link(name = "gdi32")]
// SAFETY: gdi32 官方导出，签名照 windows.h。
unsafe extern "system" {
    fn CreateCompatibleDC(hdc: Handle) -> Handle;
    fn CreateDIBSection(
        hdc: Handle,
        bmi: *const BitmapInfo,
        usage: u32,
        bits: *mut *mut c_void,
        section: Handle,
        offset: u32,
    ) -> Handle;
    fn SelectObject(hdc: Handle, obj: Handle) -> Handle;
    fn DeleteObject(obj: Handle) -> i32;
    fn DeleteDC(hdc: Handle) -> i32;
}

const DI_NORMAL: u32 = 0x0003;
const DIB_RGB_COLORS: u32 = 0;

#[repr(C)]
struct ShFileInfo {
    icon: Handle,
    icon_index: i32,
    attributes: u32,
    display_name: [u16; 260],
    type_name: [u16; 80],
}

impl Default for ShFileInfo {
    fn default() -> Self {
        ShFileInfo {
            icon: std::ptr::null_mut(),
            icon_index: 0,
            attributes: 0,
            display_name: [0; 260],
            type_name: [0; 80],
        }
    }
}

const SHGFI_ICON: u32 = 0x0000_0100;
const SHGFI_LARGEICON: u32 = 0x0000_0000;

#[link(name = "shell32")]
// SAFETY: shell32 官方导出，签名照 windows.h。
unsafe extern "system" {
    fn ExtractIconExW(
        file: *const u16,
        index: i32,
        large: *mut Handle,
        small: *mut Handle,
        count: u32,
    ) -> u32;
    fn SHGetFileInfoW(
        path: *const u16,
        attributes: u32,
        info: *mut ShFileInfo,
        info_size: u32,
        flags: u32,
    ) -> usize;
}

pub struct Icon {
    pub size: u32,
    pub rgba: Vec<u8>,
}

/// 取 exe 第 0 个图标，渲染成 `size` 像素方图 RGBA。
/// 三级回退：`PrivateExtractIconsW` → `ExtractIconExW` → `SHGetFileInfoW`（shell 关联图标）。
pub fn extract(path: &str, size: u32) -> Option<Icon> {
    let file: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut hicon: Handle = std::ptr::null_mut();
    let mut id: u32 = 0;

    // 1) 资源里直接取图标：目标尺寸 → 原始尺寸 → 256 → 32（不同 exe 的图标尺寸集合差异很大）
    for (cx, cy) in [(size, size), (0, 0), (256, 256), (32, 32)] {
        hicon = std::ptr::null_mut();
        // SAFETY: `file` 是以 NUL 结尾的宽字符串（`wide()` 产出，调用期间存活）；`hicon`/`id` 是栈上出参，`nicon=1` 保证最多写一个。
        let n = unsafe {
            PrivateExtractIconsW(
                file.as_ptr(),
                0,
                cx as i32,
                cy as i32,
                &mut hicon,
                &mut id,
                1,
                0,
            )
        };
        if n > 0 && !hicon.is_null() {
            break;
        }
    }

    // 2) 老接口兜底（部分自解压/加壳 exe 只有 ExtractIconEx 认）
    if hicon.is_null() {
        let mut large: Handle = std::ptr::null_mut();
        let mut small: Handle = std::ptr::null_mut();
        // SAFETY: `file` 同上；`large`/`small` 为本地出参，`1` 表示只要一个图标位。
        let n = unsafe { ExtractIconExW(file.as_ptr(), 0, &mut large, &mut small, 1) };
        if n > 0 {
            if !large.is_null() {
                hicon = large;
                if !small.is_null() {
                    // SAFETY: `small` 由 ExtractIconExW 返回且已判非空，从未挂到窗口，销毁一次不会重复释放。
                    unsafe { DestroyIcon(small) };
                }
            } else if !small.is_null() {
                hicon = small;
            }
        }
    }

    // 3) shell 兜底：拿文件关联图标（资源损坏时也能出一个可辨识的图标）
    if hicon.is_null() {
        let mut info = ShFileInfo::default();
        // SAFETY: `info` 是本地零初始化结构体，大小按 `size_of` 传入；`file` 为 NUL 结尾宽字符串。
        let ok = unsafe {
            SHGetFileInfoW(
                file.as_ptr(),
                0,
                &mut info,
                std::mem::size_of::<ShFileInfo>() as u32,
                SHGFI_ICON | SHGFI_LARGEICON,
            )
        };
        if ok != 0 && !info.icon.is_null() {
            hicon = info.icon;
        }
    }

    if hicon.is_null() {
        return None;
    }
    // SAFETY: `hicon` 已判非空，`render` 只读该图标、不改句柄本身。
    let out = unsafe { render(hicon, size) };
    // SAFETY: 该 HICON 由本函数独占创建，用完销毁一次；没有别的持有者。
    unsafe { DestroyIcon(hicon) };
    out
}

/// 诊断用：返回失败环节的描述（不参与绘制）
pub fn diagnose(path: &str, size: u32) -> String {
    let file: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut hicon: Handle = std::ptr::null_mut();
    let mut id: u32 = 0;
    // SAFETY: `file` 为 NUL 结尾宽字符串；`hicon`/`id` 是栈上出参，`nicon=1`。
    let n = unsafe {
        PrivateExtractIconsW(
            file.as_ptr(),
            0,
            size as i32,
            size as i32,
            &mut hicon,
            &mut id,
            1,
            0,
        )
    };
    if n == 0 || hicon.is_null() {
        return format!("PrivateExtractIconsW 未取到图标（n={n}）");
    }
    // SAFETY: `hicon` 已判非空，`render` 只读句柄。
    let res = unsafe { render(hicon, size) };
    // SAFETY: 同 `extract`：句柄本函数独占创建，用时一次、销毁一次。
    unsafe { DestroyIcon(hicon) };
    match res {
        Some(i) => format!("成功 {}x{}，{} 字节", i.size, i.size, i.rgba.len()),
        None => "render 失败（DrawIconEx / DIB 环节）".to_string(),
    }
}

// SAFETY: 调用方保证 `hicon` 是有效且未被销毁的 HICON、`size` 在 1..=256（Windows 图标尺寸上限）。
unsafe fn render(hicon: Handle, size: u32) -> Option<Icon> {
    // 2024 edition：unsafe fn 内部也需显式 unsafe 块，整个函数都是 FFI 调用，统一包一层
    // SAFETY: 前置条件见上面的函数级 SAFETY，这里只是把整段 FFI 调用包起来。
    unsafe {
        let hdc = CreateCompatibleDC(std::ptr::null_mut());
        if hdc.is_null() {
            return None;
        }
        let bmi = BitmapInfo {
            header: BitmapInfoHeader {
                size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                width: size as i32,
                height: -(size as i32), // 负值 = 自顶向下，省一次翻转
                planes: 1,
                bit_count: 32,
                compression: 0, // BI_RGB
                size_image: size * size * 4,
                x_ppm: 0,
                y_ppm: 0,
                clr_used: 0,
                clr_important: 0,
            },
            colors: [0],
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbmp = CreateDIBSection(
            hdc,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        if hbmp.is_null() || bits.is_null() {
            DeleteDC(hdc);
            return None;
        }

        let old = SelectObject(hdc, hbmp);
        let ok = DrawIconEx(
            hdc,
            0,
            0,
            hicon,
            size as i32,
            size as i32,
            0,
            std::ptr::null_mut(),
            DI_NORMAL,
        );
        SelectObject(hdc, old);

        let mut rgba = Vec::new();
        if ok != 0 {
            let px = (size * size) as usize;
            let src = std::slice::from_raw_parts(bits as *const u8, px * 4);
            rgba = vec![0u8; px * 4];
            let mut any_alpha = false;
            for i in 0..px {
                let (b, g, r, a) = (src[i * 4], src[i * 4 + 1], src[i * 4 + 2], src[i * 4 + 3]);
                if a != 0 {
                    any_alpha = true;
                }
                rgba[i * 4] = r;
                rgba[i * 4 + 1] = g;
                rgba[i * 4 + 2] = b;
                rgba[i * 4 + 3] = a;
            }
            // 老式 24bpp 图标不带 alpha 通道，DrawIconEx 结果全透明 → 按不透明处理
            if !any_alpha {
                for i in 0..px {
                    rgba[i * 4 + 3] = 255;
                }
            }
        }

        DeleteObject(hbmp);
        DeleteDC(hdc);

        if rgba.is_empty() {
            None
        } else {
            Some(Icon { size, rgba })
        }
    }
}

// ------------------------------------------------------------ 窗口图标（v1.40）

// 为什么不用 `ViewportBuilder::with_icon` 就完事：
// winit 只把小图当成"一张大图"交给 Windows，任务栏 / 标题栏要 16px 时由系统从 64px 缩，
// 边缘发虚；更麻烦的是不同 Windows 版本 / 主题下 winit 是否设了 `ICON_SMALL` 不一致，
// 一旦系统没拿到小图标，任务栏就可能退回"默认应用图标"。这里干脆自己按当前 DPI
// 生成 16px / 32px 两档真图标，三档 `WM_SETICON` 全设一遍，不再依赖外部实现。

const WM_SETICON: u32 = 0x0080;
const ICON_SMALL: usize = 0;
const ICON_BIG: usize = 1;
const ICON_SMALL2: usize = 2;
const GCLP_HICON: i32 = -14;
const GCLP_HICONSM: i32 = -34;

#[repr(C)]
struct IconInfo {
    f_icon: i32,
    x_hotspot: u32,
    y_hotspot: u32,
    hbm_mask: Handle,
    hbm_color: Handle,
}

#[link(name = "user32")]
// SAFETY: user32 官方导出（建图标 / 发窗口消息），签名照 windows.h。
unsafe extern "system" {
    fn CreateIconIndirect(info: *const IconInfo) -> Handle;
    fn SendMessageW(w: Handle, msg: u32, wp: usize, lp: isize) -> isize;
    fn SetClassLongPtrW(w: Handle, index: i32, value: isize) -> isize;
    fn EnumWindows(cb: Option<unsafe extern "system" fn(Handle, isize) -> i32>, l: isize) -> i32;
    fn GetWindowThreadProcessId(w: isize, pid: *mut u32) -> u32;
    fn IsWindowVisible(w: Handle) -> i32;
    fn GetWindowTextW(w: Handle, buf: *mut u16, n: i32) -> i32;
    fn GetClassNameW(w: Handle, buf: *mut u16, n: i32) -> i32;
    fn GetDpiForWindow(w: Handle) -> u32;
}

#[link(name = "gdi32")]
// SAFETY: gdi32 官方导出（CreateBitmap），签名照 windows.h。
unsafe extern "system" {
    fn CreateBitmap(w: i32, h: i32, planes: u32, bits: u32, data: *const c_void) -> Handle;
}

/// 自己造的 HICON 要活到窗口销毁，句柄存在这里（重设图标时再销毁上一批）
fn icon_cache() -> &'static std::sync::Mutex<Vec<isize>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<isize>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// RGBA 方图 → HICON（32bpp 颜色位图 + 1bpp AND 掩码，alpha=0 处标透明）
// SAFETY: 调用方保证 `rgba` 至少有 `px*px*4` 字节（函数内部另有长度校验，不足直接返回 None）。
unsafe fn to_hicon(px: i32, rgba: &[u8]) -> Option<Handle> {
    // SAFETY: 前置条件见上面的函数级 SAFETY（另有一道长度校验在下面）。
    unsafe {
        if px <= 0 || rgba.len() < (px * px * 4) as usize {
            return None;
        }
        let hdc = CreateCompatibleDC(std::ptr::null_mut());
        if hdc.is_null() {
            return None;
        }
        let bmi = BitmapInfo {
            header: BitmapInfoHeader {
                size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                width: px,
                height: -px, // 负值 = 自顶向下
                planes: 1,
                bit_count: 32,
                compression: 0,
                size_image: (px * px * 4) as u32,
                x_ppm: 0,
                y_ppm: 0,
                clr_used: 0,
                clr_important: 0,
            },
            colors: [0],
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbm = CreateDIBSection(
            hdc,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        if hbm.is_null() || bits.is_null() {
            DeleteDC(hdc);
            return None;
        }
        let n = (px * px) as usize;
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, n * 4);
        for i in 0..n {
            dst[i * 4] = rgba[i * 4 + 2]; // B
            dst[i * 4 + 1] = rgba[i * 4 + 1]; // G
            dst[i * 4 + 2] = rgba[i * 4]; // R
            dst[i * 4 + 3] = rgba[i * 4 + 3]; // A
        }

        // AND 掩码：1 = 透明。位图自下而上、每行 4 字节对齐
        let stride = (((px + 31) / 32) * 4) as usize;
        let mut mask = vec![0u8; stride * px as usize];
        for y in 0..px as usize {
            let row = (px as usize - 1 - y) * stride;
            for x in 0..px as usize {
                if rgba[(y * px as usize + x) * 4 + 3] == 0 {
                    mask[row + x / 8] |= 1 << (7 - (x % 8));
                }
            }
        }
        let hbm_mask = CreateBitmap(px, px, 1, 1, mask.as_ptr() as *const c_void);
        if hbm_mask.is_null() {
            DeleteObject(hbm);
            DeleteDC(hdc);
            return None;
        }

        let info = IconInfo {
            f_icon: 1,
            x_hotspot: 0,
            y_hotspot: 0,
            hbm_mask,
            hbm_color: hbm,
        };
        let hicon = CreateIconIndirect(&info);
        DeleteObject(hbm_mask);
        DeleteObject(hbm);
        DeleteDC(hdc);
        if hicon.is_null() { None } else { Some(hicon) }
    }
}

/// 找本进程的主窗口：winit 的窗口类 `Window Class`，可见且带标题。
/// 先按类名严格匹配，找不到再放宽（只要求可见 + 有标题，排除事件泵 / IME 窗口）。
fn own_main_window() -> Option<Handle> {
    let mut out: Option<Handle> = None;
    // SAFETY: 回调 `find_cb` 的 `l` 就是这里传出的 `&mut out`；EnumWindows 同步枚举，调用期间 `out` 一直存活。
    unsafe {
        EnumWindows(Some(find_cb), &mut out as *mut Option<Handle> as isize);
    }
    if out.is_none() {
        // SAFETY: 同上：`l` 是本地 `out` 的地址，同步枚举期间有效。
        unsafe {
            EnumWindows(
                Some(find_cb_loose),
                &mut out as *mut Option<Handle> as isize,
            );
        }
    }
    out
}

// SAFETY: `l` 是 EnumWindows 回传的、调用方给的 `*mut Option<Handle>`（见 `own_main_window`），只在本次枚举内被调用。
unsafe extern "system" fn find_cb(h: Handle, l: isize) -> i32 {
    // SAFETY: 转给 `match_own`，参数原样透传，前置条件在那边写。
    unsafe { match_own(h, l, true) }
}

// SAFETY: 同 `find_cb`：`l` 来自本进程的 `own_main_window`。
unsafe extern "system" fn find_cb_loose(h: Handle, l: isize) -> i32 {
    // SAFETY: 同 find_cb，只是宽松匹配。
    unsafe { match_own(h, l, false) }
}

// SAFETY: `l` 同 `find_cb`（本进程传出的 `*mut Option<Handle>`）；`h` 由系统给出，只读属性。
unsafe fn match_own(h: Handle, l: isize, strict: bool) -> i32 {
    // SAFETY: 前置条件见上面的函数级 SAFETY。
    unsafe {
        if IsWindowVisible(h) == 0 {
            return 1;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(h as isize, &mut pid);
        if pid != std::process::id() {
            return 1;
        }
        if strict {
            let mut cls = [0u16; 128];
            let n = GetClassNameW(h, cls.as_mut_ptr(), cls.len() as i32).max(0) as usize;
            if String::from_utf16_lossy(&cls[..n]) != "Window Class" {
                return 1;
            }
        }
        let mut title = [0u16; 512];
        if GetWindowTextW(h, title.as_mut_ptr(), title.len() as i32) <= 0 {
            return 1;
        }
        *(l as *mut Option<Handle>) = Some(h);
        0
    }
}

/// 给主窗口装上品牌图标：小图 / 大图都按当前 DPI 现生成（16·dpi/96、32·dpi/96），
/// `ICON_SMALL` / `ICON_SMALL2` / `ICON_BIG` 与窗口类的 `GCLP_HICON(CM)` 全部覆盖。
/// 成功时返回一句可写日志的描述；窗口还没建好 / GDI 失败时返回 `None`（下一帧再试）。
pub fn install_window_icon() -> Option<String> {
    let hwnd = own_main_window()?;
    // SAFETY: `hwnd` 是 `own_main_window` 枚举出的本进程窗口；`GetDpiForWindow` 只读该句柄。
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let dpi = if dpi == 0 { 96 } else { dpi };
    let small_px = ((16 * dpi).div_ceil(96)).clamp(16, 64) as i32;
    let big_px = ((32 * dpi).div_ceil(96)).clamp(32, 128) as i32;

    // SAFETY: `to_hicon` 只读切片，长度由 `app_icon(px)` 保证等于 `px*px*4`。
    let small = unsafe { to_hicon(small_px, &app_icon(small_px as usize).rgba) }?;
    // SAFETY: 同上：`big_px` 对应的切片长度同样由 `app_icon` 保证。
    let big = unsafe { to_hicon(big_px, &app_icon(big_px as usize).rgba) }?;
    // SAFETY: `hwnd` 是本进程主窗口；`small`/`big` 是刚创建的有效 HICON，交给窗口后由窗口负责销毁。
    unsafe {
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL, small as isize);
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL2, small as isize);
        SendMessageW(hwnd, WM_SETICON, ICON_BIG, big as isize);
        SetClassLongPtrW(hwnd, GCLP_HICON, big as isize);
        SetClassLongPtrW(hwnd, GCLP_HICONSM, small as isize);
    }

    let mut cache = icon_cache().lock().unwrap_or_else(|e| e.into_inner());
    for old in cache.drain(..) {
        // SAFETY: 缓存里都是本模块创建、尚未销毁的句柄（`make_hicon` 与本函数上一行推入的），弹出后立即销毁一次。
        unsafe { DestroyIcon(old as Handle) };
    }
    cache.push(small as isize);
    cache.push(big as isize);
    Some(format!(
        "DPI {dpi}，小图 {small_px}px / 大图 {big_px}px，ICON_SMALL+SMALL2+BIG 均已设置"
    ))
}

/// 现画一个 `px` 像素的品牌图标，返回 HICON 句柄（调用方负责 `DestroyIcon`）。
/// 给"exe 资源里取不到图标"的兜底路径用（托盘），保证不会退到系统默认图标。
pub fn make_hicon(px: usize) -> Option<isize> {
    let n = px.max(8) as i32;
    // SAFETY: `to_hicon` 只读切片，长度由 `app_icon(n)` 保证。
    unsafe { to_hicon(n, &app_icon(n as usize).rgba) }.map(|h| h as isize)
}

// ------------------------------------------------------------ 程序自身图标

/// 品牌色，与 `theme.rs` 的浅色 accent 同一个绿：`#1FBF5B`
pub const BRAND: (u8, u8, u8) = (0x1F, 0xBF, 0x5B);

/// 程序图标：绿色圆角方块 + 白色 U（与顶栏品牌角标同一套几何）。
///
/// 不引 PNG 解码器、不读外部文件：4×4 超采样直接算覆盖率，
/// 这样窗口图标（任务栏 / Alt-Tab）在任意 DPI 下都清晰，且 exe 体积不变。
/// 返回的尺寸给 winit 自己缩放，64 px 已足够（Windows 最大用到 48）。
pub fn app_icon(px: usize) -> eframe::egui::IconData {
    let n = px.max(8);
    let s = n as f32;
    let mut rgba = vec![0u8; n * n * 4];

    let corner = s * 0.29; // 与 brand_badge 的 7/24 一致
    let ux = s / 2.0;
    let uy = s * 0.50;
    let r_out = s * 0.30;
    let r_in = s * 0.19;

    // 4×4 子采样点
    const SUB: usize = 4;
    for y in 0..n {
        for x in 0..n {
            let mut bg = 0f32; // 绿色方块的覆盖率
            let mut fg = 0f32; // 白色 U 的覆盖率（只在方块内算）
            for sy in 0..SUB {
                for sx in 0..SUB {
                    let px_ = x as f32 + (sx as f32 + 0.5) / SUB as f32;
                    let py = y as f32 + (sy as f32 + 0.5) / SUB as f32;
                    if in_round_rect(px_, py, s, corner) {
                        bg += 1.0;
                        if in_u(px_, py, ux, uy, r_out, r_in) {
                            fg += 1.0;
                        }
                    }
                }
            }
            let total = (SUB * SUB) as f32;
            bg /= total;
            fg /= total;
            let i = (y * n + x) * 4;
            // 白覆盖在绿上：按 fg/bg 的比例混，alpha 只跟方块覆盖率走
            let mix = if bg > 0.0 { (fg / bg).min(1.0) } else { 0.0 };
            rgba[i] = lerp_u8(BRAND.0, 255, mix);
            rgba[i + 1] = lerp_u8(BRAND.1, 255, mix);
            rgba[i + 2] = lerp_u8(BRAND.2, 255, mix);
            rgba[i + 3] = (bg * 255.0).round() as u8;
        }
    }

    eframe::egui::IconData {
        rgba,
        width: n as u32,
        height: n as u32,
    }
}

fn lerp_u8(from: u8, to: u8, t: f32) -> u8 {
    (from as f32 + (to as f32 - from as f32) * t.clamp(0.0, 1.0)).round() as u8
}

fn in_round_rect(x: f32, y: f32, s: f32, r: f32) -> bool {
    if x < 0.0 || y < 0.0 || x > s || y > s {
        return false;
    }
    // 到"内缩 r 的矩形"的最近点距离 ≤ r，即圆角矩形内部
    let cx = x.clamp(r, s - r);
    let cy = y.clamp(r, s - r);
    (x - cx) * (x - cx) + (y - cy) * (y - cy) <= r * r + 1e-4
}

/// U 形笔画：下半环 + 两条竖边
fn in_u(x: f32, y: f32, ux: f32, uy: f32, r_out: f32, r_in: f32) -> bool {
    let dx = x - ux;
    let dy = y - uy;
    let d = (dx * dx + dy * dy).sqrt();
    if d <= r_out && d >= r_in && dy >= 0.0 {
        return true; // 下半环
    }
    let adx = dx.abs();
    adx <= r_out && adx >= r_in && dy <= 0.0 && dy >= -r_out // 竖边（止于 U 顶）
}
