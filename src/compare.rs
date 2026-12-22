//! FR-09.4（C-10）：跟**另一块 U 盘**上的清单做目录对比。
//!
//! 场景：家里一台主力 U 盘、包里常带一块备份盘，两边各自装过东西，
//! 想在不覆盖的前提下知道"谁多了什么、谁新一点"。
//!
//! 本模块只做纯判断（两份 `Catalog` → 四个桶），读盘与界面在 `app` 里。

use crate::model::{Catalog, Package};

/// 从"另一块 U 盘的根目录"或"直接的 catalog.json"读清单。
///
/// 宽松一点：目录下 `data/catalog.json` 与 `catalog.json` 都认，
/// 用户拖进来的是 JSON 文件本身也认。返回值第二项是给人看的名称。
pub fn load_other(path: &std::path::Path) -> Result<(Catalog, String), String> {
    let p = path.to_path_buf();
    let file = if p.is_file() {
        p.clone()
    } else {
        let a = p.join("data").join("catalog.json");
        if a.exists() {
            a
        } else {
            let b = p.join("catalog.json");
            if b.exists() {
                b
            } else {
                return Err(format!(
                    "{} 下没有 data/catalog.json——确认选的是另一块 U 盘的根目录",
                    p.display()
                ));
            }
        }
    };
    let bytes = std::fs::read(&file).map_err(|e| format!("读 {} 失败：{e}", file.display()))?;
    // 记事本另存会带 BOM，serde_json 不认
    let bytes = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &bytes[3..]
    } else {
        &bytes[..]
    };
    let mut c: Catalog =
        serde_json::from_slice(bytes).map_err(|e| format!("{} 解析失败：{e}", file.display()))?;
    if c.categories.is_empty() {
        c.categories = crate::model::default_categories();
    }
    let label = p
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| file.display().to_string());
    Ok((c, label))
}

/// 对比结果里的一行：同一个包在两边的版本
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Row {
    pub id: String,
    pub name: String,
    /// 本地版本号（空 = 本地没有这个包）
    pub ver_local: String,
    /// 对方版本号（空 = 对方没有这个包）
    pub ver_remote: String,
    /// 本地分类显示名（仅"仅本地/本地较新"时有意义）
    pub cat: String,
}

/// 一次对比的四个桶
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Diff {
    /// 只有本地有
    pub local_only: Vec<Row>,
    /// 只有对方有
    pub remote_only: Vec<Row>,
    /// 两边都有，本地版本更新
    pub newer_local: Vec<Row>,
    /// 两边都有，对方版本更新
    pub newer_remote: Vec<Row>,
    /// 两边版本一致（只计数，不列行）
    pub same: usize,
}

impl Diff {
    /// 有差异的条目总数（不含"一致"）
    pub fn diff_count(&self) -> usize {
        self.local_only.len()
            + self.remote_only.len()
            + self.newer_local.len()
            + self.newer_remote.len()
    }

    pub fn is_clean(&self) -> bool {
        self.diff_count() == 0
    }

    /// 一行摘要，给状态栏与 CLI 用
    pub fn summary(&self) -> String {
        format!(
            "仅本地 {} / 仅对方 {} / 本地较新 {} / 对方较新 {}（一致 {}）",
            self.local_only.len(),
            self.remote_only.len(),
            self.newer_local.len(),
            self.newer_remote.len(),
            self.same
        )
    }
}

/// 匹配键：优先用 `id`（同一软件在两边导入后 slug 基本一致），
/// 没有 id 的退化成小写去空格的包名——手工录的条目常常 id 与 name 不同步。
fn key_of(p: &Package) -> String {
    let id = p.id.trim().to_ascii_lowercase();
    if !id.is_empty() {
        return format!("id:{id}");
    }
    format!("name:{}", p.name.trim().to_lowercase().replace(' ', ""))
}

fn cat_label(cat: &Catalog, cat_id: &str) -> String {
    cat.category(cat_id)
        .map(|c| c.name.clone())
        .unwrap_or_else(|| cat_id.to_string())
}

fn row_of(p: &Package, cat: &Catalog) -> Row {
    Row {
        id: p.id.clone(),
        name: p.name.clone(),
        ver_local: String::new(),
        ver_remote: String::new(),
        cat: cat_label(cat, &p.category_id),
    }
}

/// 对比两份清单。`local` 是当前库，`other` 是另一块盘上读到的。
pub fn compare(local: &Catalog, other: &Catalog) -> Diff {
    let mut out = Diff::default();
    let mut map: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (i, p) in other.packages.iter().enumerate() {
        map.insert(key_of(p), i);
    }
    let mut used = vec![false; other.packages.len()];

    for p in &local.packages {
        let k = key_of(p);
        match map.get(&k).copied() {
            Some(j) => {
                used[j] = true;
                let o = &other.packages[j];
                let mut r = row_of(p, local);
                r.ver_local = p.version.clone();
                r.ver_remote = o.version.clone();
                // 版本号空着的时候不硬判"谁新"——宁可归到"仅本地"，也不撒谎
                if p.version.trim().is_empty() || o.version.trim().is_empty() {
                    out.same += 1;
                    continue;
                }
                match crate::model::cmp_version(&p.version, &o.version) {
                    std::cmp::Ordering::Greater => out.newer_local.push(r),
                    std::cmp::Ordering::Less => out.newer_remote.push(r),
                    std::cmp::Ordering::Equal => out.same += 1,
                }
            }
            None => {
                let mut r = row_of(p, local);
                r.ver_local = p.version.clone();
                out.local_only.push(r);
            }
        }
    }
    for (j, p) in other.packages.iter().enumerate() {
        if !used[j] {
            let mut r = row_of(p, other);
            r.ver_remote = p.version.clone();
            out.remote_only.push(r);
        }
    }

    let by_name = |a: &Row, b: &Row| a.name.to_lowercase().cmp(&b.name.to_lowercase());
    out.local_only.sort_by(by_name);
    out.remote_only.sort_by(by_name);
    out.newer_local.sort_by(by_name);
    out.newer_remote.sort_by(by_name);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Category, Package};

    fn pkg(id: &str, name: &str, ver: &str) -> Package {
        Package {
            id: id.to_string(),
            name: name.to_string(),
            category_id: "cat_optimize".to_string(),
            version: ver.to_string(),
            ..Default::default()
        }
    }

    fn cat(pkgs: Vec<Package>) -> Catalog {
        Catalog {
            categories: vec![Category {
                id: "cat_optimize".to_string(),
                name: "Windows 优化".to_string(),
                ..Default::default()
            }],
            packages: pkgs,
            ..Default::default()
        }
    }

    #[test]
    fn buckets_are_split_correctly() {
        let a = cat(vec![
            pkg("only_a", "OnlyA", "1.0"),
            pkg("both_new_local", "BothNL", "2.0"),
            pkg("both_new_remote", "BothNR", "1.0"),
            pkg("same", "Same", "3.1.4"),
        ]);
        let b = cat(vec![
            pkg("only_b", "OnlyB", "5.0"),
            pkg("both_new_local", "BothNL", "1.9"),
            pkg("both_new_remote", "BothNR", "1.10"),
            pkg("same", "Same", "3.1.4"),
        ]);
        let d = compare(&a, &b);
        assert_eq!(d.local_only.len(), 1);
        assert_eq!(d.local_only[0].id, "only_a");
        assert_eq!(d.remote_only.len(), 1);
        assert_eq!(d.remote_only[0].id, "only_b");
        assert_eq!(d.newer_local.len(), 1);
        assert_eq!(d.newer_local[0].id, "both_new_local");
        // 1.10 > 1.0：数值比较，不是字典序
        assert_eq!(d.newer_remote.len(), 1);
        assert_eq!(d.newer_remote[0].id, "both_new_remote");
        assert_eq!(d.same, 1);
        assert_eq!(d.diff_count(), 4);
        assert!(!d.is_clean());
    }

    #[test]
    fn category_name_is_resolved() {
        let a = cat(vec![pkg("x", "X", "1")]);
        let b = cat(vec![]);
        let d = compare(&a, &b);
        assert_eq!(d.local_only[0].cat, "Windows 优化");
    }

    #[test]
    fn empty_version_never_claims_newer() {
        let a = cat(vec![pkg("x", "X", "")]);
        let b = cat(vec![pkg("x", "X", "9.9")]);
        let d = compare(&a, &b);
        // 版本号缺失时归到"一致"，不冒充"对方较新"
        assert!(d.newer_remote.is_empty());
        assert_eq!(d.same, 1);
    }

    #[test]
    fn identical_catalogs_are_clean() {
        let a = cat(vec![pkg("x", "X", "1.2.3"), pkg("y", "Y", "0.1")]);
        let d = compare(&a, &a.clone());
        assert!(d.is_clean());
        assert_eq!(d.same, 2);
        assert!(d.summary().contains("仅本地 0"));
    }

    #[test]
    fn falls_back_to_name_when_id_missing() {
        let mut a = cat(vec![pkg("", "Same Name", "1.0")]);
        let mut b = cat(vec![pkg("", "same  name", "1.0")]);
        a.packages[0].id.clear();
        b.packages[0].id.clear();
        let d = compare(&a, &b);
        // 空格与大小写不该把同一个包拆成两条
        assert!(d.local_only.is_empty() && d.remote_only.is_empty());
        assert_eq!(d.same, 1);
    }
}
