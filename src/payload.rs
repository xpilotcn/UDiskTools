//! v1.84：载荷（下载下来"点一下就能用/能装"的文件）判定与遍历的唯一出处。
//!
//! 以前这套判据散在四处、各差一点：
//! - `unpack::is_single_file_payload`（`.exe`/`.msi`，决定"不解压"）
//! - `app::is_launchable`（同上，换了个名字）
//! - `install::looks_windows`（自写一份后缀表，给报错补人话）
//! - `variants::form_of`（按名字认形态，决定落盘后怎么处理）
//!
//! 还外加三份各写一遍的 `collect_exes`，其中 `ghimport` 那份**只认 `.exe` 不认 `.msi`**
//! ——从 GitHub 导入 msi 项目时一个程序都找不到。现在统一到这里：
//! 后缀表只有一份，形态判定只有一份，遍历只有一份。

use std::path::{Path, PathBuf};

/// 落盘即用的单文件载荷后缀。**全项目唯一一份后缀表**，别再各写各的。
pub const EXE_MSI: [&str; 2] = [".exe", ".msi"];

/// 取文件名（同时认 `/` 与 `\`，因为资产名常带路径）
pub fn base_name(name: &str) -> &str {
    name.rsplit(['/', '\\']).next().unwrap_or(name)
}

/// 是不是"点一下就装/就能跑"的 Windows 载荷（`.exe` / `.msi`）
pub fn is_exe_or_msi(name: &str) -> bool {
    let l = base_name(name).to_ascii_lowercase();
    EXE_MSI.iter().any(|s| l.ends_with(s))
}

/// 资产的发布形态：决定落盘后要不要解压、要不要当程序登记。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 安装程序（`*-setup.exe`、`.msi`、名字带 installer）
    Installer,
    /// 便携版（名字带 portable / green / noinstall，通常是 zip）
    Portable,
    /// 单文件可执行（双击直接跑）
    Single,
    /// 各平台的系统安装包：`.dmg/.pkg/.apk/.aab/.deb/.rpm`
    Bundle,
    /// 压缩包（也可能是不认识的格式）
    Archive,
}

/// 只按名字认形态（不看体积）。
pub fn classify(name: &str) -> Kind {
    let n = name.to_ascii_lowercase();
    let installer = n.contains("setup")
        || n.contains("installer")
        || n.contains("-install.")
        || n.contains("_install.")
        || n.ends_with(".msi");
    if installer {
        return Kind::Installer;
    }
    if n.contains("portable") || n.contains("green") || n.contains("noinstall") {
        return Kind::Portable;
    }
    if n.ends_with(".dmg")
        || n.ends_with(".pkg")
        || n.ends_with(".apk")
        || n.ends_with(".aab")
        || n.ends_with(".deb")
        || n.ends_with(".rpm")
    {
        return Kind::Bundle;
    }
    if n.ends_with(".exe") || n.ends_with(".msi") || n.ends_with(".appimage") {
        return Kind::Single;
    }
    Kind::Archive
}

/// 带上体积再判：几百 KB 的 `setup.exe` 基本是在线引导器（自己不干活，联网再拖一个），
/// 放 U 盘上等于多一层依赖，所以降级成"当普通压缩包/文件存"。
pub fn classify_sized(name: &str, size: u64) -> Kind {
    match classify(name) {
        Kind::Installer if size > 0 && size < 300_000 => Kind::Archive,
        k => k,
    }
}

/// 递归列出 `dir` 下的 exe/msi（绝对路径，顺序由文件系统决定）。
///
/// - `max_depth`：往下几层（0 = 只看这一层）
/// - `skip_hidden`：跳过 `_` / `.` 开头的目录与文件（包目录里的 `_backup`、
///   `_变体`、`.cache` 之类，扫主程序时不该看）
///
/// 三处调用方以前各写一遍，`max_depth` 还都不一样（3/4/3），这里当参数留着，
/// 免得顺手改了别人的挑选范围。
pub fn collect(dir: &Path, max_depth: u32, skip_hidden: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk(dir, 0, max_depth, skip_hidden, &mut out);
    out
}

fn walk(dir: &Path, depth: u32, max_depth: u32, skip_hidden: bool, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if skip_hidden && (name.starts_with('_') || name.starts_with('.')) {
            continue;
        }
        let p = e.path();
        if p.is_dir() {
            if depth < max_depth {
                walk(&p, depth + 1, max_depth, skip_hidden, out);
            }
        } else if is_exe_or_msi(&name) {
            out.push(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exe_or_msi_only() {
        for ok in [
            "a.exe",
            "A.EXE",
            "Setup.MSI",
            r"dir\setup.msi",
            "x/y/app.exe",
        ] {
            assert!(is_exe_or_msi(ok), "{ok} 应算载荷");
        }
        for no in ["a.zip", "a.7z", "a.msi.txt", "msi", "a.msix", ""] {
            assert!(!is_exe_or_msi(no), "{no} 不该算载荷");
        }
    }

    #[test]
    fn classify_covers_forms() {
        assert_eq!(classify("App-1.2-setup.exe"), Kind::Installer);
        assert_eq!(classify("tool-amd64.msi"), Kind::Installer);
        assert_eq!(classify("App-portable.zip"), Kind::Portable);
        assert_eq!(classify("tool-green.7z"), Kind::Portable);
        assert_eq!(classify("rustyfiles.exe"), Kind::Single);
        assert_eq!(classify("app.AppImage"), Kind::Single);
        assert_eq!(classify("x.dmg"), Kind::Bundle);
        assert_eq!(classify("x.apk"), Kind::Bundle);
        assert_eq!(classify("x.deb"), Kind::Bundle);
        assert_eq!(classify("x.zip"), Kind::Archive);
    }

    /// 在线引导器（几百 KB 的 setup.exe）不当作安装程序
    #[test]
    fn tiny_setup_is_downgraded() {
        assert_eq!(classify_sized("app-setup.exe", 200_000), Kind::Archive);
        assert_eq!(classify_sized("app-setup.exe", 0), Kind::Installer);
        assert_eq!(classify_sized("app-setup.exe", 5_000_000), Kind::Installer);
    }

    #[test]
    fn collect_walks_and_skips_hidden() {
        let root = std::env::temp_dir().join("udt-v184-payload");
        let _ = std::fs::remove_dir_all(&root);
        let deep = root.join("bin");
        std::fs::create_dir_all(&deep).unwrap();
        let hidden = root.join("_backup");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(root.join("main.exe"), b"x").unwrap();
        std::fs::write(root.join("setup.msi"), b"x").unwrap();
        std::fs::write(root.join("readme.txt"), b"x").unwrap();
        std::fs::write(deep.join("tool.exe"), b"x").unwrap();
        std::fs::write(hidden.join("old.exe"), b"x").unwrap();

        let all = collect(&root, 4, true);
        let names: Vec<String> = all
            .iter()
            .map(|p| {
                p.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(names.len(), 3, "应只收到 3 个载荷：{names:?}");
        assert!(names.contains(&"main.exe".to_string()));
        assert!(names.contains(&"setup.msi".to_string()), "msi 也要收");
        assert!(names.contains(&"bin/tool.exe".to_string()));
        assert!(
            !names.iter().any(|n| n.contains("old.exe")),
            "隐藏目录应跳过"
        );

        // 不跳隐藏、深度 0：只剩根目录那两个
        let flat = collect(&root, 0, false);
        assert_eq!(flat.len(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }
}
