//! 系统「打开文件」对话框（`GetOpenFileNameW`）。
//!
//! 只为一个按钮服务：新建包时挑一个 exe。刻意不引入 rfd / winapi crate，
//! 手写 60 行 FFI 换来的是 exe 体积不涨（NFR-02 体积敏感）。
//!
//! v1.52：同一个对话框要给"导入软件包清单（.json）"用，所以把参数抽成
//! `open_file(title, filter, def_ext, init_dir)`，剩下两个薄封装：`pick_exe` / `pick_json`。

#[cfg(windows)]
mod imp {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    #[repr(C)]
    struct OpenFileNameW {
        l_struct_size: u32,
        hwnd_owner: isize,
        h_instance: isize,
        lpstr_filter: *const u16,
        lpstr_custom_filter: *mut u16,
        n_max_cust_filter: u32,
        n_filter_index: u32,
        lpstr_file: *mut u16,
        n_max_file: u32,
        lpstr_file_title: *mut u16,
        n_max_file_title: u32,
        lpstr_initial_dir: *const u16,
        lpstr_title: *const u16,
        flags: u32,
        n_file_offset: u16,
        n_file_extension: u16,
        lpstr_def_ext: *const u16,
        l_cust_data: isize,
        lpfn_hook: isize,
        lp_template_name: *const u16,
        pv_reserved: *mut core::ffi::c_void,
        dw_reserved: u32,
        flags_ex: u32,
    }

    #[link(name = "comdlg32")]
    // SAFETY: comdlg32 官方导出，签名照 windows.h。
    unsafe extern "system" {
        fn GetOpenFileNameW(ofn: *mut OpenFileNameW) -> i32;
    }

    #[link(name = "ole32")]
    // SAFETY: ole32 官方导出（COM 初始化），签名照 windows.h。
    unsafe extern "system" {
        fn CoInitializeEx(reserved: *mut core::ffi::c_void, coinit: u32) -> i32;
    }

    /// 通用"打开文件"：`filter` 用 Win32 的 `描述\0通配\0…\0\0` 形式，
    /// `def_ext` 不带点（如 `"exe"` / `"json"`），`init_dir` 给个起始目录（None = 系统默认）。
    pub fn open_file(
        title: &str,
        filter: &str,
        def_ext: &str,
        init_dir: Option<&str>,
        init_file: Option<&str>,
    ) -> Option<PathBuf> {
        const OFN_READONLY: u32 = 0x0000_0001;
        const OFN_NOCHANGEDIR: u32 = 0x0000_0008;
        const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
        const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
        const OFN_EXPLORER: u32 = 0x0008_0000;

        // egui 主线程没做 COM 初始化时 explorer 风格对话框可能直接返回失败；
        // 幂等调用（重复返回 S_FALSE / RPC_E_CHANGED_MODE 都无所谓）
        // SAFETY: `CoInitializeEx` 可重复调用（第二次 S_FALSE / RPC_E_CHANGED_MODE 都无所谓），无指针参数。
        unsafe { CoInitializeEx(std::ptr::null_mut(), 0x2) };

        let mut buf = vec![0u16; 2048];
        // v1.93.1：预填初始文件名（仅文件名，如 geek.exe），配合 init_dir 让对话框
        // 直接定位到目标目录并在文件名框预填/选中该文件；buf 已全 0，复制后末尾 NUL 仍在。
        if let Some(f) = init_file {
            let name: Vec<u16> = f.encode_utf16().collect();
            if !name.is_empty() && name.len() < buf.len() {
                buf[..name.len()].copy_from_slice(&name);
            }
        }
        // 末尾双 NUL 由调用方给足（Win32 要求这个格式）
        let filter: Vec<u16> = filter.encode_utf16().collect();
        let title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let def_ext: Vec<u16> = def_ext.encode_utf16().chain(std::iter::once(0)).collect();
        // 起始目录必须是活到调用结束的缓冲，不能用临时的
        let init: Vec<u16> = init_dir
            .map(|d| d.encode_utf16().chain(std::iter::once(0)).collect())
            .unwrap_or_default();

        let mut ofn = OpenFileNameW {
            l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
            hwnd_owner: 0,
            h_instance: 0,
            lpstr_filter: filter.as_ptr(),
            lpstr_custom_filter: std::ptr::null_mut(),
            n_max_cust_filter: 0,
            n_filter_index: 1,
            lpstr_file: buf.as_mut_ptr(),
            n_max_file: buf.len() as u32,
            lpstr_file_title: std::ptr::null_mut(),
            n_max_file_title: 0,
            lpstr_initial_dir: if init.is_empty() {
                std::ptr::null()
            } else {
                init.as_ptr()
            },
            lpstr_title: title.as_ptr(),
            flags: OFN_EXPLORER
                | OFN_FILEMUSTEXIST
                | OFN_PATHMUSTEXIST
                | OFN_NOCHANGEDIR
                | OFN_READONLY,
            n_file_offset: 0,
            n_file_extension: 0,
            lpstr_def_ext: def_ext.as_ptr(),
            l_cust_data: 0,
            lpfn_hook: 0,
            lp_template_name: std::ptr::null(),
            pv_reserved: std::ptr::null_mut(),
            dw_reserved: 0,
            flags_ex: 0,
        };

        // SAFETY: `ofn` 是本地 `OPENFILENAMEW`，`lStructSize`/`lpstrFile`/`nMaxFile` 都已按结构体与缓冲区填好。
        let ok = unsafe { GetOpenFileNameW(&mut ofn) };
        if ok == 0 {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
        if len == 0 {
            return None;
        }
        Some(PathBuf::from(OsString::from_wide(&buf[..len])))
    }

    /// v1.93.1：挑 exe，可指定起始目录与预填文件名（编辑器「浏览…」据此定位到当前 exe 所在目录）。
    pub fn pick_exe_at(init_dir: Option<&str>, init_file: Option<&str>) -> Option<PathBuf> {
        open_file(
            "选择要加入软件包的程序",
            "可执行文件 (*.exe)\0*.exe\0所有文件 (*.*)\0*.*\0\0",
            "exe",
            init_dir,
            init_file,
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// 结构体布局必须和 Win32 的 OPENFILENAMEW 一致（x64 = 152 字节），
        /// 布局错了对话框会读写越界。
        #[test]
        fn layout_matches_win32() {
            assert_eq!(std::mem::size_of::<OpenFileNameW>(), 152);
        }
    }
}

/// `SHBrowseForFolderW` 的 `BROWSEINFOW`（x64 = 64 字节）
#[cfg(windows)]
#[repr(C)]
struct BrowseInfoW {
    hwnd_owner: isize,
    pidl_root: *const core::ffi::c_void,
    psz_display_name: *mut u16,
    lpsz_title: *const u16,
    ul_flags: u32,
    lpfn: isize,
    l_param: isize,
    i_image: i32,
}

/// 文件夹选择器（`SHBrowseForFolderW`）。v1.32 新增，给"跟另一块 U 盘对比"挑目录用。
#[cfg(windows)]
pub fn pick_dir(title: &str) -> Option<std::path::PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    #[link(name = "shell32")]
    // SAFETY: shell32 官方导出（选文件夹），签名照 windows.h。
    unsafe extern "system" {
        fn SHBrowseForFolderW(bi: *mut BrowseInfoW) -> *const core::ffi::c_void;
        fn SHGetPathFromIDListW(pidl: *const core::ffi::c_void, path: *mut u16) -> i32;
    }

    #[link(name = "ole32")]
    // SAFETY: ole32 官方导出，签名照 windows.h。
    unsafe extern "system" {
        fn CoInitializeEx(reserved: *mut core::ffi::c_void, coinit: u32) -> i32;
        fn CoTaskMemFree(p: *const core::ffi::c_void);
    }

    const BIF_RETURNONLYFSDIRS: u32 = 0x0000_0001;
    const BIF_EDITBOX: u32 = 0x0000_0010;
    const BIF_NEWDIALOGSTYLE: u32 = 0x0000_0040;

    // SAFETY: 同 `open_file`：`CoInitializeEx` 幂等，无指针参数。
    unsafe { CoInitializeEx(std::ptr::null_mut(), 0x2) };

    let mut shown = vec![0u16; 260];
    let t: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let mut bi = BrowseInfoW {
        hwnd_owner: 0,
        pidl_root: std::ptr::null(),
        psz_display_name: shown.as_mut_ptr(),
        lpsz_title: t.as_ptr(),
        ul_flags: BIF_RETURNONLYFSDIRS | BIF_EDITBOX | BIF_NEWDIALOGSTYLE,
        lpfn: 0,
        l_param: 0,
        i_image: 0,
    };
    // SAFETY: `bi` 是本地 `BROWSEINFOW`，`ulFlags`/`pszDisplayName` 与缓冲区都已填好。
    let pidl = unsafe { SHBrowseForFolderW(&mut bi) };
    if pidl.is_null() {
        return None;
    }
    let mut buf = vec![0u16; 1024];
    // SAFETY: `pidl` 由 `SHBrowseForFolderW` 返回且已判非空；`buf` 是本地 1024 长数组，长度按元素数传入。
    let ok = unsafe { SHGetPathFromIDListW(pidl, buf.as_mut_ptr()) };
    // SAFETY: `pidl` 由 COM 分配器给出，按约定只能用 `CoTaskMemFree` 释放一次。
    unsafe { CoTaskMemFree(pidl) };
    if ok == 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
    if len == 0 {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&buf[..len])))
}

#[cfg(not(windows))]
pub fn pick_dir(_title: &str) -> Option<std::path::PathBuf> {
    None
}

#[cfg(windows)]
pub use imp::pick_exe_at;

/// v1.52：挑一份软件包清单（`appsource.json` / `catalog.json` 这类 json）。
#[cfg(windows)]
pub fn pick_json(init_dir: Option<&str>) -> Option<std::path::PathBuf> {
    imp::open_file(
        "选择软件包清单（appsource.json）",
        "软件包清单 (*.json)\0*.json\0所有文件 (*.*)\0*.*\0\0",
        "json",
        init_dir,
        None,
    )
}

#[cfg(not(windows))]
pub fn pick_json(_init_dir: Option<&str>) -> Option<std::path::PathBuf> {
    None
}

#[cfg(not(windows))]
pub fn pick_exe_at(
    _init_dir: Option<&str>,
    _init_file: Option<&str>,
) -> Option<std::path::PathBuf> {
    None
}

#[cfg(all(windows, test))]
mod dir_tests {
    use super::*;

    /// BROWSEINFOW 在 x64 上是 64 字节（8+8+8+8+4+pad+8+8+4+pad），
    /// 布局错了 `SHBrowseForFolderW` 会读写越界。
    #[test]
    fn browseinfo_layout_matches_win32() {
        assert_eq!(std::mem::size_of::<BrowseInfoW>(), 64);
    }
}
