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
