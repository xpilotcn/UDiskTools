//! v1.39 断点续传记录：把"还没下完的活儿"落成 `data/resume/*.json`。
//!
//! 思路很简单——**记录在，任务就没结束**：
//! 起任务时先写一条，正常结束（成功 / 失败 / 用户取消）时删掉。
//! 程序被直接关掉（点叉、任务管理器、断电）时代码一行都没跑，记录自然还在，
//! 下次启动 [`crate::app`] 扫一遍就能把活儿接着干；
//! 磁盘上的半截文件由 `fetch` 用 `Range` 续写，所以"续传"是数据级的，不是重新下一遍。
//!
//! 一个任务一个文件（而不是塞进同一个大 JSON）：多个下载线程各写各的，
//! 不会互相覆盖，也不用给清单加锁。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 下载资产的"身份证"：断点续传时必须下**同一个 URL**，字节才是连续的。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetRef {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub size: u64,
}

impl AssetRef {
    pub fn of(a: &crate::fetch::Asset) -> AssetRef {
        AssetRef {
            name: a.name.clone(),
            url: a.url.clone(),
            size: a.size,
        }
    }

    pub fn to_asset(&self) -> crate::fetch::Asset {
        crate::fetch::Asset {
            name: self.name.clone(),
            url: self.url.clone(),
            size: self.size,
        }
    }
}

/// 三类"会下载大文件"的任务。字段都是**重跑一次所需的全部信息**——
/// 不依赖任何内存状态，否则进程一死就补不回来了。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum Task {
    /// GitHub 一键导入：只记 repo + 分类，续传时重查一次 release。
    /// 重查而不是存死 URL 的原因：资产链接是 302 短链，隔几小时就可能失效；
    /// 版本号变了下到的文件名也会变，自然就走"新包"，旧的半截文件由导入流程清掉。
    #[serde(rename = "gh-import")]
    GhImport {
        repo: String,
        cat: String,
        /// v1.55：用户挑定的资产名（`None` = 用默认挑法）
        #[serde(default)]
        asset: Option<String>,
        /// v1.55：包名后缀（多选时区分同名包）
        #[serde(default)]
        suffix: String,
    },
    /// 详情页"其他版本"下载：只下不装，URL 现成，直接存下来。
    #[serde(rename = "variant")]
    Variant {
        pkg_id: String,
        /// 资产名（进度窗口标题）
        name: String,
        /// 落地目录（**相对 root**，U 盘换盘符也能对上）
        dir: String,
        asset: AssetRef,
        /// 覆盖前挪走的旧版备份（相对 root）；失败时送回原位
        #[serde(default)]
        backup: Option<String>,
    },
    /// 应用更新（整包替换）：staging 里的半截文件天然可续，重跑该包即可。
    #[serde(rename = "update")]
    Update { pkg_id: String, name: String },
}

impl Task {
    /// 这条记录该落在哪个文件上。任务身份 = 文件名，所以 `clear` 不用再存路径。
    pub fn file_name(&self) -> String {
        match self {
            Task::GhImport { repo, asset, .. } => {
                let base = format!("gh-{}", safe(&repo.replace('/', "-")));
                match asset {
                    // v1.55：多选时同一 repo 有多个任务，文件名必须带资产区分
                    Some(a) => format!("{base}-{}.json", safe(&crate::model::slug(a))),
                    None => format!("{base}.json"),
                }
            }
            Task::Variant { pkg_id, .. } => format!("var-{}.json", safe(pkg_id)),
            Task::Update { pkg_id, .. } => format!("upd-{}.json", safe(pkg_id)),
        }
    }

    /// 给人看的短标签（日志 / 状态栏）
    pub fn label(&self) -> String {
        match self {
            Task::GhImport { repo, asset, .. } => match asset {
                Some(a) => format!("GitHub 导入 {repo}（{a}）"),
                None => format!("GitHub 导入 {repo}"),
            },
            Task::Variant { name, .. } => format!("版本下载 {name}"),
            Task::Update { name, .. } => format!("更新 {name}"),
        }
    }
}

/// 文件名安全化：包 id 已经过 slug，但别指望调用方，写盘前再兜一层。
fn safe(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if out.is_empty() {
        out.push_str("task");
    }
    out
}

/// 记录目录：`<root>/data/resume/`
pub fn dir(root: &Path) -> PathBuf {
    root.join("data").join("resume")
}

/// 写一条记录（先写临时文件再改名，避免半截 JSON 把下次启动卡住）
pub fn save(root: &Path, task: &Task) -> Result<(), String> {
    let d = dir(root);
    std::fs::create_dir_all(&d).map_err(|e| format!("创建续传目录失败：{e}"))?;
    let body = serde_json::to_vec_pretty(task).map_err(|e| format!("序列化续传记录失败：{e}"))?;
    let path = d.join(task.file_name());
    let tmp = d.join(format!("{}.tmp", task.file_name()));
    std::fs::write(&tmp, body).map_err(|e| format!("写续传记录失败：{e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("落续传记录失败：{e}"))
}

/// 删掉一条记录（任务有了明确结果：成功 / 失败 / 取消）
pub fn clear(root: &Path, task: &Task) {
    let _ = std::fs::remove_file(dir(root).join(task.file_name()));
}

/// 扫描未完成任务，**新的在前**（同名任务取最后写的那个）。
pub fn scan(root: &Path) -> Vec<Task> {
    let d = dir(root);
    let Ok(rd) = std::fs::read_dir(&d) else {
        return Vec::new();
    };
    let mut found: Vec<(std::time::SystemTime, Task)> = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().map(|x| x != "json").unwrap_or(true) {
            continue;
        }
        let Ok(raw) = std::fs::read(&p) else { continue };
        match serde_json::from_slice::<Task>(&raw) {
            Ok(t) => {
                let at = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                found.push((at, t));
            }
            Err(err) => {
                crate::log::warn(format!(
                    "续传记录无法解析，已忽略（{}）：{err}",
                    p.display()
                ));
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    found.sort_by_key(|a| std::cmp::Reverse(a.0));
    found.into_iter().map(|(_, t)| t).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("udt-resume-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("建临时目录");
        d
    }

    #[test]
    fn roundtrip_all_kinds() {
        let root = tmp_root("roundtrip");
        let gh = Task::GhImport {
            repo: "Ray-lea/Argus".into(),
            cat: "cat_optimize".into(),
            asset: None,
            suffix: String::new(),
        };
        let var = Task::Variant {
            pkg_id: "lightc".into(),
            name: "LightC_portable_x64_v2.19.4.zip".into(),
            dir: "apps/02-optimize/lightc_win".into(),
            asset: AssetRef {
                name: "LightC_portable_x64_v2.19.4.zip".into(),
                url: "https://example.com/a.zip".into(),
                size: 1234,
            },
            backup: Some("apps/02-optimize/lightc/.versions/x/LightC.zip".into()),
        };
        let upd = Task::Update {
            pkg_id: "arke".into(),
            name: "Arke".into(),
        };
        for t in [&gh, &var, &upd] {
            save(&root, t).expect("写记录");
        }
        let got = scan(&root);
        assert_eq!(got.len(), 3, "三条都要扫回来");
        assert!(
            got.iter()
                .any(|t| matches!(t, Task::GhImport { repo, .. } if repo == "Ray-lea/Argus"))
        );
        assert!(
            got.iter()
                .any(|t| matches!(t, Task::Update { pkg_id, .. } if pkg_id == "arke"))
        );
        match got
            .iter()
            .find(|t| matches!(t, Task::Variant { .. }))
            .expect("要有 variant")
        {
            Task::Variant {
                dir, backup, asset, ..
            } => {
                assert_eq!(dir, "apps/02-optimize/lightc_win");
                assert_eq!(asset.size, 1234);
                assert!(backup.is_some(), "备份路径要能带回来");
            }
            _ => unreachable!(),
        }

        clear(&root, &gh);
        let got = scan(&root);
        assert_eq!(got.len(), 2, "只该删掉指定的那条");
        assert!(!got.iter().any(|t| matches!(t, Task::GhImport { .. })));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// v1.55：同一 repo 选了多个资产，续传记录不能互相覆盖
    #[test]
    fn multi_asset_same_repo_kept_apart() {
        let root = tmp_root("multi-asset");
        for (a, s) in [
            ("b-portable.zip", "（便携版）"),
            ("b-setup.exe", "（安装版）"),
        ] {
            let t = Task::GhImport {
                repo: "a/b".into(),
                cat: "cat_other".into(),
                asset: Some(a.into()),
                suffix: s.into(),
            };
            save(&root, &t).expect("写记录");
        }
        let got = scan(&root);
        assert_eq!(got.len(), 2, "两个资产要各留一条记录");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn broken_record_is_dropped() {
        let root = tmp_root("broken");
        let d = dir(&root);
        std::fs::create_dir_all(&d).expect("建目录");
        std::fs::write(d.join("bad.json"), b"{not json").expect("写坏文件");
        assert!(scan(&root).is_empty(), "坏记录不该被当任务");
        assert!(
            !d.join("bad.json").exists(),
            "坏记录应被清掉，别每次都报一遍"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
