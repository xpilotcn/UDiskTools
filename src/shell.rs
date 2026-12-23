//! Windows shell 的四个动作，手写 FFI（零依赖，约 2 KB 体积）：
//! `open_path`（用关联程序打开）、`reveal`（资源管理器定位）、
//! `run_as_admin`（UAC 提权启动）、`open_url`（默认浏览器）。

#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    #[link(name = "shell32")]
    // SAFETY: shell32 官方导出（ShellExecuteW），签名照 windows.h。
    unsafe extern "system" {
        /// 返回 HINSTANCE：>32 视为成功，<=32 是错误码（见 SE_ERR_*）
        fn ShellExecuteW(
            hwnd: isize,
            op: *const u16,
            file: *const u16,
            params: *const u16,
            dir: *const u16,
            show: i32,
        ) -> isize;
    }

    const SW_SHOWNORMAL: i32 = 1;

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn call(op: &str, file: &Path, params: Option<&str>, dir: Option<&Path>) -> Result<(), String> {
        let op: Vec<u16> = wide(OsStr::new(op));
        let file_w: Vec<u16> = wide(file.as_os_str());
        let param_w: Option<Vec<u16>> = params.map(|p| wide(OsStr::new(p)));
        let dir_w: Option<Vec<u16>> = dir.map(|d| wide(d.as_os_str()));
        // SAFETY: 几个 `*_w` 都是 `wide()` 产出的 NUL 结尾宽字符串，在本调用期间存活；可空参数用 `map_or(null)` 给空指针。
        let ret = unsafe {
            ShellExecuteW(
                0,
                op.as_ptr(),
                file_w.as_ptr(),
                param_w.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
                dir_w.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
                SW_SHOWNORMAL,
            )
        };
        if ret > 32 {
            Ok(())
        } else {
            Err(shell_error(ret))
        }
    }

    /// ShellExecute 的错误码是矮小的 SE_ERR_*，逐个人话化
    fn shell_error(code: isize) -> String {
        let msg = match code {
            0 => "系统资源不足",
            2 => "文件不存在",
            3 => "路径不存在",
            5 => "拒绝访问",
            8 => "内存不足",
            26 => "共享冲突",
            27 => "文件关联不完整",
            28 => "DDE 超时",
            29 => "DDE 忙",
            30 => "DDE 失败",
            31 => "没有关联的程序",
            32 => "DLL 未找到",
            _ => "未知错误",
        };
        format!("{msg}（ShellExecute 错误码 {code}）")
    }

    /// 路径分隔符统一成 `\`。
    ///
    /// catalog 里的 `dir` 是 `apps/02-optimize/arke` 这种正斜杠写法，拼出来的路径会是
    /// `D:\...\UDiskTools\apps/02-optimize/arke\arke.exe`。文件系统与 ShellExecute 都能容忍混合斜杠，
    /// 但 `explorer.exe /select,...` 的命令行是 explorer 自己解析的：它看到 `/02-optimize` 这段
    /// 以 `/` 开头就当成另一个开关，整个 `/select` 参数作废、退回默认目录（桌面/文档）。
    /// 实测：带正斜杠必失败，全反斜杠带引号才稳定选中。
    fn native(path: &Path) -> PathBuf {
        PathBuf::from(path.to_string_lossy().replace('/', "\\"))
    }

    pub fn open_path(path: &Path) -> Result<(), String> {
        if !path.exists() {
            return Err(format!("文件不存在：{}", path.display()));
        }
        call("open", &native(path), None, None)
    }

    /// 在资源管理器里打开这个目录。
    ///
    /// 走 `ShellExecuteW("open", 目录)` 而不是 `CreateProcess("explorer.exe", 目录)`：
    /// 后者在"程序本身以管理员运行"时会启一个提权 explorer，而 Windows 的 shell 是单实例的，
    /// 新进程发现已有实例就把请求转过去、路径参数丢掉，用户看到的就是"只弹出一个桌面窗口"。
    /// ShellExecute 由 shell 自己接单，单实例协商与权限降级都由它处理。
    pub fn open_dir(path: &Path) -> Result<(), String> {
        if !path.is_dir() {
            return Err(format!("目录不存在：{}", path.display()));
        }
        call("open", &native(path), None, None)
    }

    pub fn open_url(url: &str) -> Result<(), String> {
        call("open", Path::new(url), None, None)
    }

    /// 在资源管理器里选中该文件：`explorer.exe /select,"绝对路径"`。
    /// 两个要点都别动：走 ShellExecute（理由见 `open_dir`）、路径带引号且分隔符已规范化
    /// （理由见 `native`）——缺一个就会退回默认目录。
    fn reveal_arg(path: &Path) -> String {
        format!("/select,\"{}\"", native(path).display())
    }

    pub fn reveal(path: &Path) -> Result<(), String> {
        if !path.exists() {
            return Err(format!("文件不存在：{}", path.display()));
        }
        let arg = reveal_arg(path);
        call("open", Path::new("explorer.exe"), Some(&arg), None)
    }

    /// UAC 提权启动。用户点"否"时返回的是错误码 5（拒绝访问），据此给人话提示。
    pub fn run_as_admin(exe: &Path, args: Option<&str>, dir: Option<&Path>) -> Result<(), String> {
        if !exe.exists() {
            return Err(format!("文件不存在：{}", exe.display()));
        }
        call("runas", exe, args, dir).map_err(|e| {
            if e.contains("错误码 5") {
                "提权被取消，或当前账号不是管理员".to_string()
            } else {
                format!("提权失败：{e}")
            }
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn native_folds_forward_slashes() {
            let p = Path::new(r"D:\root\apps/02-optimize/arke");
            assert_eq!(
                native(p).to_string_lossy(),
                r"D:\root\apps\02-optimize\arke"
            );
        }

        #[test]
        fn reveal_arg_quotes_and_normalizes() {
            // catalog 里 dir 是正斜杠写法，必须折叠成反斜杠，否则 explorer 把 `/02-optimize` 当开关
            let p = Path::new(r"D:\root\apps/02-optimize/arke\arke.exe");
            assert_eq!(
                reveal_arg(p),
                r#"/select,"D:\root\apps\02-optimize\arke\arke.exe""#
            );
        }
    }
}

#[cfg(windows)]
pub use imp::{open_dir, open_path, open_url, reveal, run_as_admin};

#[cfg(not(windows))]
mod imp_fallback {
    use std::path::Path;
    pub fn open_path(_p: &Path) -> Result<(), String> {
        Err("仅支持 Windows".into())
    }
    pub fn open_dir(_p: &Path) -> Result<(), String> {
        Err("仅支持 Windows".into())
    }
    pub fn open_url(_u: &str) -> Result<(), String> {
        Err("仅支持 Windows".into())
    }
    pub fn reveal(_p: &Path) -> Result<(), String> {
        Err("仅支持 Windows".into())
    }
    pub fn run_as_admin(_e: &Path, _a: Option<&str>, _d: Option<&Path>) -> Result<(), String> {
        Err("仅支持 Windows".into())
    }
}

#[cfg(not(windows))]
#[allow(unused_imports)]
pub use imp_fallback::*;
#[cfg(not(windows))]
pub use imp_fallback::{open_dir, open_path, open_url, reveal, run_as_admin};
