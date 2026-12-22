//! v1.56 下载清单的选择记忆：把"上次给这个仓库勾了哪几个版本"存进 `data/picks.json`。
//!
//! 为什么要记：同一个项目第二次新建（换了分类、或者误删后重装）时，默认勾选是
//! 按说明文档猜的，猜的往往和用户上次的判断不一致——用户已经用一次勾选表达过
//! 意见了，下次就该沿用他的，而不是再猜一遍。
//!
//! 存的是 `repo → 资产文件名列表`，不存序号：版本号会变、资产会改名，
//! 序号是最不可靠的锚点，文件名至少能对上"同一个东西"。
//! 记忆只是**预勾选**，用户在清单里改了照样能改，所以存坏了最坏结果是
//! "回到按说明默认勾选"，不值得为它加一堆校验。
//!
//! 与 [`crate::queue`] 的关系：queue 记"还没下的"，resume 记"下到一半的"，
//! 这个文件记"用户上次怎么勾的"，三者互不重叠。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 记忆文件（相对 `<root>/data/`）
pub const FILE: &str = "picks.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Body {
    schema_version: u32,
    /// 仓库全名（`owner/name`，统一小写）→ 资产文件名
    picks: BTreeMap<String, Vec<String>>,
}

/// 记忆文件路径：`<root>/data/picks.json`
pub fn path(root: &Path) -> PathBuf {
    root.join("data").join(FILE)
}

/// 仓库名归一：GitHub 的 owner/repo 不区分大小写，两边写法不同会记成两条。
fn key(repo: &str) -> String {
    repo.trim().to_ascii_lowercase()
}

/// 读记忆。文件不在 = 没记过（正常）；读坏了改名留证并按空处理。
pub fn load(root: &Path) -> BTreeMap<String, Vec<String>> {
    let p = path(root);
    let raw = match std::fs::read(&p) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BTreeMap::new(),
        Err(e) => {
            crate::log::warn(format!("读选择记忆失败，按空处理：{e}"));
            return BTreeMap::new();
        }
    };
    match serde_json::from_slice::<Body>(&raw) {
        Ok(b) => b
            .picks
            .into_iter()
            .filter(|(k, v)| !k.trim().is_empty() && !v.is_empty())
            .collect(),
        Err(e) => {
            crate::log::warn(format!("选择记忆无法解析，已留证：{e}"));
            let bad = p.with_extension("bad.json");
            let _ = std::fs::rename(&p, &bad);
            BTreeMap::new()
        }
    }
}

/// 整体重写记忆（界面线程改完就存，量很小）。空表 = 删文件。
pub fn save(root: &Path, picks: &BTreeMap<String, Vec<String>>) -> Result<(), String> {
    let p = path(root);
    if picks.is_empty() {
        return match std::fs::remove_file(&p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("清空选择记忆失败：{e}")),
        };
    }
    let body = serde_json::to_vec_pretty(&Body {
        schema_version: 1,
        picks: picks.clone(),
    })
    .map_err(|e| format!("序列化选择记忆失败：{e}"))?;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("创建数据目录失败：{e}"))?;
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, body).map_err(|e| format!("写选择记忆失败：{e}"))?;
    std::fs::rename(&tmp, &p).map_err(|e| format!("落选择记忆失败：{e}"))
}

/// 记一次勾选（覆盖这个仓库的旧记忆）。空选择不记——用户取消时不该抹掉上次的判断。
pub fn remember(picks: &mut BTreeMap<String, Vec<String>>, repo: &str, assets: &[String]) -> bool {
    if assets.is_empty() {
        return false;
    }
    let mut v: Vec<String> = assets.to_vec();
    v.sort();
    v.dedup();
    picks.insert(key(repo), v);
    true
}

/// 这次预勾选是否来自记忆（界面上要分开说，别让用户以为是程序自己猜的）。
pub fn has_hit(picks: &BTreeMap<String, Vec<String>>, repo: &str, names: &[String]) -> bool {
    picks
        .get(&key(repo))
        .map(|m| names.iter().any(|n| m.iter().any(|x| x == n)))
        .unwrap_or(false)
}

/// 算出这次的预勾选状态：记得住且对得上就按记忆，否则只勾默认推荐那一个。
///
/// 对上 = 至少有一个记忆中的文件名出现在这次候选里（版本更新后文件名常带版本号，
/// 全量对上不现实）；一个都对不上就说明记忆过期了，退回按说明推荐。
pub fn initial_checks(
    picks: &BTreeMap<String, Vec<String>>,
    repo: &str,
    names: &[String],
    rec: usize,
) -> Vec<bool> {
    let mut out = vec![false; names.len()];
    if let Some(memo) = picks.get(&key(repo)) {
        let mut hit = false;
        for (i, n) in names.iter().enumerate() {
            if memo.iter().any(|m| m == n) {
                out[i] = true;
                hit = true;
            }
        }
        if hit {
            return out;
        }
    }
    if let Some(slot) = out.get_mut(rec) {
        *slot = true;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("udt-picks-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn roundtrip_and_empty_removes_file() {
        let root = tmp_root("round");
        let mut m = BTreeMap::new();
        assert!(remember(
            &mut m,
            "Ray-lea/Argus",
            &names(&["b.zip", "a.msi"])
        ));
        save(&root, &m).expect("写记忆");
        let got = load(&root);
        assert_eq!(
            got.get("ray-lea/argus"),
            Some(&names(&["a.msi", "b.zip"]).into_iter().collect()),
            "key 要归一成全小写，值要排序"
        );
        save(&root, &BTreeMap::new()).expect("清记忆");
        assert!(!path(&root).exists());
    }

    #[test]
    fn empty_selection_is_not_remembered() {
        let mut m = BTreeMap::new();
        assert!(!remember(&mut m, "a/b", &[]));
        assert!(m.is_empty());
    }

    #[test]
    fn remembered_names_win_over_recommendation() {
        let mut m = BTreeMap::new();
        remember(&mut m, "a/b", &names(&["x-portable.zip", "x-setup.exe"]));
        let cands = names(&["x-setup.exe", "x-portable.zip", "x.msi"]);
        let got = initial_checks(&m, "A/B", &cands, 2);
        assert_eq!(got, vec![true, true, false], "应沿用记忆，不勾推荐的 msi");
    }

    #[test]
    fn stale_memory_falls_back_to_recommendation() {
        let mut m = BTreeMap::new();
        remember(&mut m, "a/b", &names(&["old-1.0.zip"]));
        let cands = names(&["x-setup.exe", "x-portable.zip"]);
        let got = initial_checks(&m, "a/b", &cands, 0);
        assert_eq!(got, vec![true, false], "文件名全变了就退回默认推荐");
    }

    #[test]
    fn corrupt_file_is_set_aside() {
        let root = tmp_root("corrupt");
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(path(&root), b"{ nope").unwrap();
        assert!(load(&root).is_empty());
        assert!(!path(&root).exists());
        assert!(root.join("data").join("picks.bad.json").exists());
    }
}
