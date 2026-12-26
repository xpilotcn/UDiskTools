//! v1.87：软件包目录（apps 根）的**唯一来源**。
//!
//! 以前全仓把 `<数据目录>/apps` 硬编码了十来处，用户一旦要把软件放到别的盘
//! （U 盘放不下、想放机械盘），没有任何入口。现在：
//!
//! - 清单里的 `dir` 字段仍然是逻辑写法 `apps/<分类>/<包id>`（历史数据无需改写）；
//! - 真正的落盘位置由 [`apps_root`] 决定：默认 `<数据目录>/apps`，
//!   用户在设置里改过之后就指向新目录；
//! - 所有取绝对路径的地方都走 [`resolve`]，不再自己拼 `join("apps")`。
//!
//! 根路径是进程级单值：`App::new` 读完设置后 `set_root` 一次，
//! 运行期改目录迁移完成后再 `set_root` 覆盖（用 `RwLock` 而不是 `OnceLock`，因为要能改）。

use std::path::{Path, PathBuf};
use std::sync::RwLock;

static APPS_ROOT: RwLock<Option<PathBuf>> = RwLock::new(None);

/// 设定当前进程的 apps 根（读设置后 / 迁移完成后调用，重复调用以最后一次为准）
pub fn set_root(p: PathBuf) {
    if let Ok(mut g) = APPS_ROOT.write() {
        *g = Some(p);
    }
}

/// 设置里填的值 → 绝对路径。空串 = 默认 `<数据目录>/apps`
pub fn from_pref(data_root: &Path, pref: &str) -> PathBuf {
    let t = pref.trim();
    if t.is_empty() {
        data_root.join("apps")
    } else {
        PathBuf::from(t)
    }
}

/// 当前 apps 根（没有设定过就回退默认值，保证任何调用顺序下都有可用路径）
pub fn apps_root(data_root: &Path) -> PathBuf {
    match APPS_ROOT.read() {
        Ok(g) => g.clone().unwrap_or_else(|| data_root.join("apps")),
        Err(_) => data_root.join("apps"),
    }
}

/// 把清单里的逻辑路径落到真实位置。
///
/// - `apps/04-file/xxx` → `<apps 根>/04-file/xxx`（迁移后自然跟着走）
/// - `apps` 或空 → apps 根本身
/// - 其它写法（用户在编辑器里手填的相对子目录）→ 仍按数据目录解析，行为不变
pub fn resolve(data_root: &Path, logical: &str) -> PathBuf {
    let t = logical.trim().replace('\\', "/");
    let t = t.trim_matches('/');
    if t == "apps" || t.is_empty() {
        return apps_root(data_root);
    }
    match t.strip_prefix("apps/") {
        Some(rest) => apps_root(data_root).join(rest),
        None => data_root.join(t),
    }
}

/// 目录的 `(总字节, 文件数)`。
///
/// v1.90：迁移前要同时报"多大 / 多少个文件"——只有体积估不准耗时
/// （几千个小文件的单文件开销能盖过带宽）。一次遍历一起数，别走两遍。
/// （v1.87 的 `dir_bytes` 已被它取代。）
pub fn dir_stats(dir: &Path) -> (u64, u64) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            let (b, n) = dir_stats(&e.path());
            bytes += b;
            files += n;
        } else if ft.is_file() {
            bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
            files += 1;
        }
    }
    (bytes, files)
}

/// 递归拷贝整棵目录树，每拷完一个文件回调一次 `(相对路径, 该文件字节, 累计字节)`。
///
/// 只做"拷"，不删源——删源由调用方在整体成功后处理，避免拷到一半失败就把源弄丢。
pub fn copy_tree(
    from: &Path,
    to: &Path,
    mut on_file: impl FnMut(&str, u64, u64),
) -> Result<(), String> {
    let mut acc = 0u64;
    copy_inner(from, from, to, &mut acc, &mut on_file)
}

fn copy_inner(
    base: &Path,
    from: &Path,
    to: &Path,
    acc: &mut u64,
    on_file: &mut impl FnMut(&str, u64, u64),
) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| format!("建目录失败 {}：{e}", to.display()))?;
    let rd = std::fs::read_dir(from).map_err(|e| format!("读目录失败 {}：{e}", from.display()))?;
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name();
        let dst = to.join(&name);
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            copy_inner(base, &p, &dst, acc, on_file)?;
        } else if ft.is_file() {
            let n = std::fs::copy(&p, &dst)
                .map_err(|e| format!("拷贝失败 {}：{e}", p.display()))?;
            *acc += n;
            let rel = p
                .strip_prefix(base)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            on_file(&rel, n, *acc);
        }
    }
    Ok(())
}

/// 判断两个路径是否指向同一处（大小写、末尾斜杠、`..` 都不算差别）
pub fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        std::path::absolute(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_ascii_lowercase()
    };
    norm(a) == norm(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 注意：`set_root` 是进程级单值，测试里**不要**改它——
    // 其它用例（如 `rescan_pkg_sizes_*`）会并发读 `apps_root`，改了就是数据竞争。
    #[test]
    fn resolve_keeps_default_and_rebases_prefix() {
        let root = std::env::temp_dir().join("udt-v187-paths");
        // 默认情形：apps/ 前缀 → <root>/apps/…
        assert_eq!(
            resolve(&root, "apps/04-file/arke"),
            root.join("apps").join("04-file/arke")
        );
        // 反斜杠、首尾斜杠都要能认
        assert_eq!(
            resolve(&root, "/apps\\06-media\\mydouyin/"),
            root.join("apps").join("06-media/mydouyin")
        );
        // 非 apps/ 开头的旧写法仍按数据目录解析
        assert_eq!(resolve(&root, "misc/demo"), root.join("misc/demo"));
        // 空 / 纯 apps 就是 apps 根本身
        assert_eq!(resolve(&root, ""), root.join("apps"));
        assert_eq!(resolve(&root, "apps"), root.join("apps"));
    }

    #[test]
    fn from_pref_empty_is_default() {
        let root = Path::new("D:/udt");
        assert_eq!(from_pref(root, "  "), root.join("apps"));
        assert_eq!(from_pref(root, "E:/x"), PathBuf::from("E:/x"));
    }

    #[test]
    fn same_path_ignores_case_and_slash() {
        assert!(same_path(Path::new("D:/a/b"), Path::new("d:/a/b/")));
        assert!(!same_path(Path::new("D:/a/b"), Path::new("D:/a/c")));
    }
}
