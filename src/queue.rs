//! v1.44 GitHub 导入队列落盘：把"还没开始"的排队项存成 `data/queue.json`。
//!
//! 和 [`crate::resume`] 的分工要说清楚，否则两套机制会互相打架：
//!
//! | | 存什么 | 文件 | 谁写 |
//! |---|---|---|---|
//! | `resume/` | **已经在下、但没下完**的那一条 | `data/resume/gh-*.json` | 起线程前写，出结论即删 |
//! | `queue.json` | **还没轮到**的若干条 | `data/queue.json` | 入队 / 出队时整体重写 |
//!
//! 也就是说"正在跑的那条"永远只在 `resume/` 里，队列文件里只有它后面的。
//! 两者同时存在是正常的：启动时先按 `resume/` 接着下，队列排在后面等它结束。
//!
//! 为什么用**一个文件装整个队列**（而不是一条一个文件）：队列是有序的，
//! 顺序就是用户点选的先后；一条一个文件就得额外存序号，还容易读到半截。
//! 队列只在界面线程里改，不存在多线程抢写，一个文件最省事。
//! 写入同样走"临时文件 + 改名"，半截 JSON 只会出现在 `.tmp` 上，读不到就当空队列。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 队列文件（相对 `<root>/data/`）
pub const FILE: &str = "queue.json";

/// 一条排队项。字段是重跑一次导入所需的最小信息，别的都能重查。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub repo: String,
    pub cat: String,
    /// v1.55：用户挑的那份资产；`None` = 沿用默认挑法（老队列文件读进来就是 None）
    #[serde(default)]
    pub asset: Option<String>,
    /// v1.55：包名后缀，多选时用「（安装版）」这类区分同名包
    #[serde(default)]
    pub suffix: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Body {
    schema_version: u32,
    items: Vec<Item>,
}

/// 队列文件路径：`<root>/data/queue.json`
pub fn path(root: &Path) -> PathBuf {
    root.join("data").join(FILE)
}

/// 整体重写队列。**空队列 = 删文件**，不留下 `{"items":[]}` 这种看着有事的空壳。
pub fn save(root: &Path, items: &[Item]) -> Result<(), String> {
    let p = path(root);
    if items.is_empty() {
        return match std::fs::remove_file(&p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("清空队列文件失败：{e}")),
        };
    }
    let body = serde_json::to_vec_pretty(&Body {
        schema_version: 1,
        items: items.to_vec(),
    })
    .map_err(|e| format!("序列化队列失败：{e}"))?;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("创建数据目录失败：{e}"))?;
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, body).map_err(|e| format!("写队列失败：{e}"))?;
    std::fs::rename(&tmp, &p).map_err(|e| format!("落队列文件失败：{e}"))
}

/// 读队列。文件不在 = 空队列（正常情况）；读坏了改名留证并当空队列，别让启动卡在这儿。
pub fn load(root: &Path) -> Vec<Item> {
    let p = path(root);
    let raw = match std::fs::read(&p) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            crate::log::warn(format!("读队列文件失败，按空队列处理：{e}"));
            return Vec::new();
        }
    };
    match serde_json::from_slice::<Body>(&raw) {
        Ok(b) => {
            let mut out: Vec<Item> = Vec::new();
            for it in b.items {
                // 同一个 repo + 同一个资产出现两次只留第一条：导入是按 repo 建包的，
                // 排两遍只会让第二条撞 ID。v1.55 起同一 repo 的不同资产算两条
                // （用户多选安装版 + 便携版是正常需求）。
                if it.repo.trim().is_empty()
                    || out.iter().any(|x| x.repo == it.repo && x.asset == it.asset)
                {
                    continue;
                }
                out.push(it);
            }
            out
        }
        Err(e) => {
            let bad = p.with_extension(format!("bad-{}.json", unix_now()));
            crate::log::warn(format!("队列文件无法解析，已留证为 {}：{e}", bad.display()));
            let _ = std::fs::rename(&p, &bad);
            Vec::new()
        }
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("udt-queue-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("建临时目录");
        d
    }

    fn items() -> Vec<Item> {
        vec![
            Item {
                repo: "Ray-lea/Argus".into(),
                cat: "cat_optimize".into(),
                asset: None,
                suffix: String::new(),
            },
            Item {
                repo: "qingjian-team/qingjian".into(),
                cat: "cat_office".into(),
                asset: Some("qingjian-portable.zip".into()),
                suffix: "（便携版）".into(),
            },
        ]
    }

    /// 顺序必须原样回来——队列的语义就是"先来后到"
    #[test]
    fn roundtrip_keeps_order() {
        let root = tmp_root("roundtrip");
        save(&root, &items()).expect("写队列");
        let got = load(&root);
        assert_eq!(got, items());
        // 空队列要把文件删掉，别留空壳
        save(&root, &[]).expect("清队列");
        assert!(!path(&root).exists());
        assert!(load(&root).is_empty());
    }

    /// 同一个 repo 排两次只留一条；空 repo 直接丢
    #[test]
    fn load_dedupes_and_drops_empty() {
        let root = tmp_root("dedupe");
        std::fs::create_dir_all(root.join("data")).unwrap();
        let raw = br#"{"schema_version":1,"items":[
            {"repo":"a/b","cat":"c1"},
            {"repo":"a/b","cat":"c2"},
            {"repo":"  ","cat":"c3"},
            {"repo":"d/e","cat":"c4"}
        ]}"#;
        std::fs::write(path(&root), raw).unwrap();
        let got = load(&root);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].repo, "a/b");
        assert_eq!(got[0].cat, "c1");
        assert_eq!(got[1].repo, "d/e");
    }

    /// v1.55：同一 repo 的不同资产要各留一条（用户多选安装版 + 便携版）
    #[test]
    fn same_repo_different_asset_kept() {
        let root = tmp_root("multi");
        std::fs::create_dir_all(root.join("data")).unwrap();
        let raw = r#"{"schema_version":1,"items":[
            {"repo":"a/b","cat":"c1","asset":"b-portable.zip","suffix":"（便携版）"},
            {"repo":"a/b","cat":"c1","asset":"b-setup.exe","suffix":"（安装版）"},
            {"repo":"a/b","cat":"c1","asset":"b-portable.zip","suffix":"（便携版）"}
        ]}"#;
        std::fs::write(path(&root), raw.as_bytes()).unwrap();
        let got = load(&root);
        assert_eq!(got.len(), 2, "同资产重复要去重，不同资产要留");
        assert_eq!(got[0].asset.as_deref(), Some("b-portable.zip"));
        assert_eq!(got[1].asset.as_deref(), Some("b-setup.exe"));
    }

    /// 坏文件不能让启动失败：当空队列，原文件改名留证
    #[test]
    fn corrupt_file_is_set_aside() {
        let root = tmp_root("corrupt");
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(path(&root), b"{ this is not json").unwrap();
        assert!(load(&root).is_empty());
        assert!(!path(&root).exists(), "坏文件应该被移走");
        let left: Vec<_> = std::fs::read_dir(root.join("data"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            left.iter().any(|n| n.starts_with("queue.bad-")),
            "应留一份 queue.bad-*.json，实际：{left:?}"
        );
    }
}
