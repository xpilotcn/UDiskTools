//! FR-11 日志与诊断：按天轮转、单文件 5 MB、保留 7 天；panic 落盘并弹窗。
//!
//! 设计取舍：
//! - 全部走一个 `Mutex<Option<State>>`，不做异步缓冲 —— 日志量很小（一次操作几行），
//!   同步 append 反而保证崩溃前最后几行一定在盘上。
//! - `--shot` / `--bench` 不写日志（截图与压测会反复跑，避免污染真实日志与夹具目录）。

use crate::model;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// FR-11.1：单文件上限 5 MB、保留 7 天
const MAX_BYTES: u64 = 5 * 1024 * 1024;
const KEEP_DAYS: u64 = 7;

struct State {
    dir: PathBuf,
    file: File,
    day: String,
    bytes: u64,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// `data/logs`
pub fn dir_of(root: &Path) -> PathBuf {
    root.join("data").join("logs")
}

/// 当前日志文件路径（设置面板展示 / 诊断包导出用）
pub fn current_path(root: &Path) -> PathBuf {
    dir_of(root).join(format!("udisktools-{}.log", today_stamp()))
}

fn today_stamp() -> String {
    // now_local_iso 形如 `2026-12-21T09:12:33+08:00`
    let iso = model::now_local_iso();
    iso.get(..10).unwrap_or("0000-00-00").replace('-', "")
}

/// 启动时调用一次。目录建不出来就静默降级为"不记日志"，不影响主流程。
pub fn init(root: &Path) {
    let dir = dir_of(root);
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    prune(&dir);
    let day = today_stamp();
    if let Some((file, bytes)) = open(&dir, &day) {
        *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(State {
            dir,
            file,
            day,
            bytes,
        });
    }
}

fn open(dir: &Path, day: &str) -> Option<(File, u64)> {
    let path = dir.join(format!("udisktools-{day}.log"));
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    Some((file, bytes))
}

/// 超期文件清理（按 mtime，不解析文件名，`.1` 轮转件一并算）
fn prune(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for e in rd.flatten() {
        let old = e
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_secs() > KEEP_DAYS * 86_400)
            .unwrap_or(false);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

pub fn write(level: &str, msg: &str) {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(st) = g.as_mut() else {
        return;
    };
    // 跨天先换文件，再写这一行
    let day = today_stamp();
    if day != st.day
        && let Some((f, n)) = open(&st.dir, &day)
    {
        st.file = f;
        st.bytes = n;
        st.day = day;
    }
    let line = format!(
        "{} [{}] {}\n",
        model::now_local_iso(),
        level,
        msg.replace(['\r', '\n'], " ⏎ ")
    );
    if st.file.write_all(line.as_bytes()).is_err() {
        return;
    }
    let _ = st.file.flush();
    st.bytes += line.len() as u64;
    // 单文件上限：留一代 .1，够回溯一次崩溃前后
    if st.bytes > MAX_BYTES {
        let name = format!("udisktools-{}.log", st.day);
        let _ = std::fs::rename(st.dir.join(&name), st.dir.join(format!("{name}.1")));
        if let Some((f, n)) = open(&st.dir, &st.day) {
            st.file = f;
            st.bytes = n;
        }
    }
}

pub fn info(msg: impl AsRef<str>) {
    write("INFO", msg.as_ref());
}

pub fn warn(msg: impl AsRef<str>) {
    write("WARN", msg.as_ref());
}

pub fn error(msg: impl AsRef<str>) {
    write("ERROR", msg.as_ref());
}

/// FR-11.3：未捕获异常写日志 + 弹窗（release 是 `panic=abort`，hook 仍会先执行）
pub fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "未知 panic".to_string());
        // v1.57：命令行输出接到"已经被上游关掉"的管道时（`| head`、`| Select-Object -First N`），
        // println! 会 panic「failed printing to stdout（os error 232）」。这不是程序出错，
        // 静默收工即可，别弹崩溃窗把后续自动化挡住。
        if msg.contains("failed printing to stdout") || msg.contains("failed printing to stderr") {
            write("INFO", "stdout 管道已关闭，命令行输出提前结束");
            std::process::exit(0);
        }
        write("PANIC", &format!("{msg} @ {loc}"));
        crash_dump(&format!("{msg}\n{loc}"));
        #[cfg(windows)]
        imp::msgbox(
            "UDiskTools 异常退出",
            &format!(
                "程序遇到未处理的错误：\n\n{msg}\n\n位置：{loc}\n\n详情已写入 data\\logs\\，可在设置里打开日志目录。"
            ),
        );
        prev(info);
    }));
}

/// 另存一份最小崩溃信息（日志目录本身写不进去时的兜底线索）
fn crash_dump(body: &str) {
    let dir = STATE
        .lock()
        .map(|g| g.as_ref().map(|s| s.dir.clone()))
        .unwrap_or_else(|e| e.into_inner().as_ref().map(|s| s.dir.clone()));
    let Some(dir) = dir else { return };
    let _ = std::fs::write(dir.join(format!("crash-{}.txt", today_stamp())), body);
}

#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "user32")]
    // SAFETY: user32 官方导出（MessageBox），签名照 windows.h。
    unsafe extern "system" {
        fn MessageBoxW(hwnd: isize, text: *const u16, caption: *const u16, ty: u32) -> i32;
    }

    const MB_OK: u32 = 0x0000_0000;
    const MB_ICONERROR: u32 = 0x0000_0010;
    const MB_SETFOREGROUND: u32 = 0x0001_0000;

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub fn msgbox(title: &str, text: &str) {
        let t = wide(text);
        let c = wide(title);
        // SAFETY: `t`/`c` 是 `wide()` 产出的 NUL 结尾宽字符串，调用期间存活。
        unsafe {
            MessageBoxW(
                0,
                t.as_ptr(),
                c.as_ptr(),
                MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
            );
        }
    }
}
