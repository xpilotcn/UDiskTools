//! v1.90：软件保存目录迁移的**断点状态**（`data/migrate.json`）与耗时估算。
//!
//! 为什么单独一个文件：迁移要拷几个 GB、几千个文件，用户中途关软件、断电、崩溃
//! 都不该让"旧目录已删、设置没改"这种半截状态出现。所以先落一份状态文件，
//! 阶段分两种：
//!
//! - [`Phase::Copying`]：正在把旧目录拷到新目录，**源目录完整**；
//!   崩了下次启动把这条记录摆给用户，选"继续"就再来一遍（覆盖同名文件，安全）。
//! - [`Phase::Cleaning`]：文件已全部拷完、设置已经指到新目录，只剩删旧目录；
//!   崩了下次启动接着删即可，数据在新目录里，不会丢。
//!
//! 估算口径：整目录拷贝的瓶颈一半在带宽、一半在"每个文件的大小开销"，
//! 所以按 `字节 / 带宽 + 文件数 × 单文件开销` 给一个区间，而不是拍一个数。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 迁移阶段
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Copying,
    Cleaning,
}

/// 一份未完成的迁移记录
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct State {
    /// 旧目录（绝对路径）
    pub from: String,
    /// 新目录（绝对路径）
    pub to: String,
    pub phase: Phase,
    /// 源目录总字节 / 总文件数（开始时量一次，量不到写 0）
    pub total: u64,
    pub files: u64,
    /// 已拷字节 / 已拷文件数（拷贝过程中每秒刷一次，只作参考）
    pub done: u64,
    pub files_done: u64,
    /// 开始时间（Unix 秒，字符串）
    pub started_at: String,
}

impl State {
    pub fn new(from: &Path, to: &Path) -> Self {
        Self {
            from: from.display().to_string(),
            to: to.display().to_string(),
            phase: Phase::Copying,
            total: 0,
            files: 0,
            done: 0,
            files_done: 0,
            started_at: now_secs().to_string(),
        }
    }
}

/// 秒级时间戳（迁移状态里只用来展示"从什么时候开始"，不做计算）
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn state_path(root: &Path) -> PathBuf {
    root.join("data").join("migrate.json")
}

pub fn save(root: &Path, st: &State) -> Result<(), String> {
    let p = state_path(root);
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败 {}：{e}", dir.display()))?;
    }
    let s = serde_json::to_string_pretty(st).map_err(|e| format!("序列化迁移状态失败：{e}"))?;
    std::fs::write(&p, s).map_err(|e| format!("写迁移状态失败 {}：{e}", p.display()))
}

pub fn load(root: &Path) -> Option<State> {
    let p = state_path(root);
    let s = std::fs::read_to_string(p).ok()?;
    serde_json::from_str::<State>(&s).ok()
}

pub fn clear(root: &Path) {
    let _ = std::fs::remove_file(state_path(root));
}

/// 迁移耗时估算区间（秒）：`(乐观, 保守)`
///
/// - 带宽按 150 MB/s ~ 40 MB/s 给（同盘 SSD ~ 机械盘 / USB2 移动盘）
/// - 单文件开销按 0.2 ms ~ 0.8 ms 给（小文件多的时候这一项会盖过带宽）
pub fn eta_range(bytes: u64, files: u64) -> (u64, u64) {
    let b = bytes as f64;
    let n = files as f64;
    let fast = b / 150_000_000.0 + n * 0.0002;
    let slow = b / 40_000_000.0 + n * 0.0008;
    let lo = fast.ceil().max(1.0) as u64;
    // 下限向上取整、上限也向上取整，小库时两个数会撞在一起（"1 秒 ~ 1 秒"很难看），
    // 至少留 1 秒的区间给用户看
    let hi = (slow.ceil() as u64).max(lo + 1);
    (lo, hi)
}

/// 秒数 → 人话（`>= 1 小时` 只报到分钟）
pub fn fmt_secs(s: u64) -> String {
    if s < 60 {
        format!("{s} 秒")
    } else if s < 3600 {
        format!("{} 分 {} 秒", s / 60, s % 60)
    } else {
        format!("{} 小时 {} 分", s / 3600, (s % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_roundtrip_and_clear() {
        let root = std::env::temp_dir().join("udt-v190-migrate");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut st = State::new(Path::new("D:/old"), Path::new("E:/new"));
        st.total = 1234;
        st.files = 7;
        st.phase = Phase::Cleaning;
        save(&root, &st).unwrap();
        let back = load(&root).expect("应当能读回来");
        assert_eq!(back.from, "D:/old");
        assert_eq!(back.to, "E:/new");
        assert_eq!(back.phase, Phase::Cleaning);
        assert_eq!(back.total, 1234);
        assert_eq!(back.files, 7);
        clear(&root);
        assert!(load(&root).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn eta_grows_with_size_and_file_count() {
        let (f1, s1) = eta_range(1_000_000_000, 10);
        let (f2, s2) = eta_range(2_000_000_000, 10);
        assert!(f2 > f1 && s2 > s1);
        // 同样大小但几千个文件：单文件开销要把区间拉开
        let (_, s3) = eta_range(1_000_000_000, 5000);
        assert!(s3 > s1 + 2);
        // 至少 1 秒，不会算出 0（0 在界面上像"已完成"）
        let (f4, _) = eta_range(0, 0);
        assert_eq!(f4, 1);
    }

    #[test]
    fn fmt_secs_switches_unit() {
        assert_eq!(fmt_secs(9), "9 秒");
        assert_eq!(fmt_secs(75), "1 分 15 秒");
        assert_eq!(fmt_secs(3700), "1 小时 1 分");
    }
}
