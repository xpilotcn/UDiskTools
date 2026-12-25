//! 把 `assets/udisktools.ico` 编进 exe 资源段，让资源管理器里显示绿色 U。
//!
//! 不引 `winres` / `embed-resource` 之类的构建依赖：直接调 Windows SDK 自带的
//! `rc.exe` 把 .rc 编成 .res，再作为链接输入交给 MSVC 的 link.exe。
//! 找不到 rc.exe 时**只跳过 exe 文件图标**（窗口与任务栏图标由代码绘制，不受影响），
//! 编译照常成功——保证换台没装 SDK 的机器也能构建。

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=res/app.rc");
    println!("cargo:rerun-if-changed=assets/udisktools.ico");
    println!("cargo:rerun-if-env-changed=RC");

    // v1.87：把构建当天日期编进程序，顶栏「包数量」后面显示 `v1.87.0 · 2026-12-25`。
    // 每个版本都是当天构建当天发，构建日期即发布（Release）日期，不额外维护一份常量。
    println!("cargo:rustc-env=UDT_BUILD_DATE={}", today());

    let Some(rc) = find_rc() else {
        println!("cargo:warning=未找到 rc.exe（Windows SDK），跳过 exe 文件图标");
        return;
    };
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let res_file = out_dir.join("udisktools.res");
    let rc_path = Path::new("res/app.rc");

    let status = Command::new(&rc)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_file)
        .arg(rc_path)
        .current_dir(std::env::var("CARGO_MANIFEST_DIR").expect("MANIFEST_DIR"))
        .status();

    match status {
        Ok(st) if st.success() && res_file.is_file() => {
            println!("cargo:rustc-link-arg={}", res_file.display());
        }
        Ok(st) => println!("cargo:warning=rc.exe 失败（{st}），跳过 exe 文件图标"),
        Err(e) => println!("cargo:warning=调用 rc.exe 失败：{e}"),
    }
}

/// 找 rc.exe：`RC` 环境变量 → PATH → Windows SDK 各版本 x64 目录（取版本号最大的）
fn find_rc() -> Option<PathBuf> {
    if let Ok(v) = std::env::var("RC") {
        let p = PathBuf::from(v);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("rc.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    // 走到这里说明 PATH 里没有（cargo 环境通常不带 SDK）
    for base in [
        r"C:\Program Files (x86)\Windows Kits\10\bin",
        r"C:\Program Files\Windows Kits\10\bin",
    ] {
        let Ok(rd) = std::fs::read_dir(base) else {
            continue;
        };
        let mut versions: Vec<PathBuf> = rd
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        // 目录名是 10.0.26100.0，字典序最大的通常就是最新的
        versions.sort();
        for v in versions.iter().rev() {
            let p = v.join("x64").join("rc.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// 今天（本地时间按 UTC+8 近似）的 `YYYY-MM-DD`：不引 chrono，自己从 Unix 天数换算公历。
fn today() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // 构建机在 CST（UTC+8），直接偏移；只为界面显示，跨时区的误差可以接受
    let days = (secs + 8 * 3600).div_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Howard Hinnant 的 `civil_from_days`：Unix 天数 → (年, 月, 日)
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}
