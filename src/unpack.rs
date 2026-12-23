//! FR-07.5：把 zip / 7z 压缩包解到临时目录，之后按"导入文件夹"那条路走。
//!
//! zip 走自带的 `zip` crate（已经是依赖，只为 deflate）；7z 没有纯 Rust 解码器，
//! 又不许新增依赖，所以调用系统/便携的 `7z.exe`——找不到就明确告诉用户放哪儿，
//! 不假装支持。

use std::path::{Path, PathBuf};
use std::process::Command;

/// 认得的压缩包后缀
pub fn is_archive(p: &Path) -> bool {
    matches!(
        p.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("zip") | Some("7z")
    )
}

/// 单文件载荷：本身就能"双击跑起来"的东西，落地后**既不该也不许**当压缩包解开。
///
/// `.exe` 是可执行程序；`.msi` 是 Windows Installer 安装包（内部虽是 CAB，
/// 但那是安装器自己的事，拿 zip 解只会得到一堆认不出的东西）。两者都靠
/// ShellExecute 打开，对用户就是"点一下就装/装完就能用"。
///
/// v1.84：以前只认 `.exe`，`.msi` 落到"当压缩包复制成临时名"的分支，
/// 接着找主程序必然找不到，报成「里没有找到 exe（解压后可能只有 dll/资源）」。
pub fn is_single_file_payload(name: &str) -> bool {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let lower = base.to_ascii_lowercase();
    lower.ends_with(".exe") || lower.ends_with(".msi")
}

/// 找 7z.exe：先看 U 盘自带的 `tools\7z.exe`（便携优先），再看 PATH，最后看安装目录。
pub fn find_7z(root: &Path) -> Option<PathBuf> {
    let local = [
        root.join("tools").join("7z.exe"),
        root.join("tools").join("7za.exe"),
        root.join("7z.exe"),
        root.join("7za.exe"),
    ];
    for p in local {
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(';') {
            if dir.trim().is_empty() {
                continue;
            }
            for name in ["7z.exe", "7za.exe"] {
                let p = Path::new(dir).join(name);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    for base in [
        r"C:\Program Files\7-Zip\7z.exe",
        r"C:\Program Files (x86)\7-Zip\7z.exe",
    ] {
        let p = PathBuf::from(base);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// 解 zip（`enclosed_name` 会挡掉 `..\` 这类穿越条目）
pub fn extract_zip(src: &Path, dst: &Path) -> Result<(), String> {
    let f = std::fs::File::open(src).map_err(|e| format!("打开压缩包失败：{e}"))?;
    let mut z = zip::ZipArchive::new(f).map_err(|e| format!("不是有效的 zip：{e}"))?;
    for i in 0..z.len() {
        let mut entry = z
            .by_index(i)
            .map_err(|e| format!("读取第 {} 项失败：{e}", i + 1))?;
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        let out = dst.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out).map_err(|e| format!("建目录失败：{e}"))?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("建目录失败：{e}"))?;
        }
        let mut w = std::fs::File::create(&out).map_err(|e| format!("写文件失败：{e}"))?;
        std::io::copy(&mut entry, &mut w).map_err(|e| format!("解压失败：{e}"))?;
    }
    Ok(())
}

/// 解 7z（需要外部 7z.exe）
pub fn extract_7z(exe: &Path, src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("建临时目录失败：{e}"))?;
    let out = Command::new(exe)
        .arg("x")
        .arg(src)
        .arg(format!("-o{}", dst.display()))
        .arg("-y")
        .arg("-bso0")
        .arg("-bsp0")
        .output()
        .map_err(|e| format!("调用 7z 失败：{e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim();
        return Err(format!(
            "7z 解压失败（{}）",
            if err.is_empty() {
                "退出码非 0"
            } else {
                err
            }
        ));
    }
    Ok(())
}

/// 解压后的"根"：包里若只有一个顶层目录（很常见），就用它，免得包名变成目录名。
pub fn archive_root(dst: &Path) -> PathBuf {
    let mut dirs = Vec::new();
    let mut files = 0usize;
    if let Ok(rd) = std::fs::read_dir(dst) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p);
            } else {
                files += 1;
            }
        }
    }
    if files == 0 && dirs.len() == 1 {
        dirs.remove(0)
    } else {
        dst.to_path_buf()
    }
}

/// 递归复制整棵目录（导入绿色软件时 dll / 资源都得跟着走）
pub fn copy_tree(src: &Path, dst: &Path) -> Result<u64, String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("建目录失败：{e}"))?;
    let mut bytes = 0u64;
    for e in std::fs::read_dir(src)
        .map_err(|e| format!("读目录失败：{e}"))?
        .flatten()
    {
        let from = e.path();
        let to = dst.join(e.file_name());
        // 符号链接一律跳过：U 盘上跟出去可能复制出无穷深
        let Ok(md) = std::fs::symlink_metadata(&from) else {
            continue;
        };
        if md.file_type().is_symlink() {
            continue;
        }
        if md.is_dir() {
            bytes += copy_tree(&from, &to)?;
        } else {
            std::fs::copy(&from, &to).map_err(|e| format!("复制 {} 失败：{e}", from.display()))?;
            bytes += md.len();
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_detect() {
        assert!(is_archive(Path::new("a.7z")));
        assert!(is_archive(Path::new("A.ZIP")));
        assert!(!is_archive(Path::new("a.exe")));
        assert!(!is_archive(Path::new("a.7z.txt")));
    }

    #[test]
    fn single_file_payload_detect() {
        // 安装/可执行文件：落地即用，不解压
        assert!(is_single_file_payload("a.exe"));
        assert!(is_single_file_payload("A.EXE"));
        assert!(is_single_file_payload(
            "artcraft-launcher-0.21.1-windows-x64.msi"
        ));
        assert!(is_single_file_payload("Setup.MSI"));
        assert!(is_single_file_payload(r"dir\setup.msi"));
        // 压缩包与其它东西照旧不支持
        assert!(!is_single_file_payload("a.zip"));
        assert!(!is_single_file_payload("a.7z"));
        assert!(!is_single_file_payload("a.msi.txt"));
        assert!(!is_single_file_payload("msi"));
    }

    #[test]
    fn copy_tree_keeps_nested_files() {
        let base = std::env::temp_dir().join(format!("udt-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        std::fs::create_dir_all(src.join("bin")).unwrap();
        std::fs::write(src.join("a.exe"), b"x").unwrap();
        std::fs::write(src.join("bin").join("b.dll"), b"yy").unwrap();
        let dst = base.join("dst");
        let n = copy_tree(&src, &dst).unwrap();
        assert_eq!(n, 3);
        assert!(dst.join("a.exe").is_file());
        assert!(dst.join("bin").join("b.dll").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn archive_root_collapses_single_dir() {
        let base = std::env::temp_dir().join(format!("udt-aroot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let one = base.join("one");
        std::fs::create_dir_all(one.join("LightC-2.20")).unwrap();
        assert_eq!(archive_root(&one), one.join("LightC-2.20"));
        let two = base.join("two");
        std::fs::create_dir_all(two.join("x")).unwrap();
        std::fs::create_dir_all(two.join("y")).unwrap();
        assert_eq!(archive_root(&two), two);
        let _ = std::fs::remove_dir_all(&base);
    }
}
