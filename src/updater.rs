//! 远程源与本地清单的比对（M3 T2）：算出"能更新 / 要新增 / 只在本地"三张单子。
//!
//! 只做比对与展示，不动磁盘；真正的下载与替换在 T3/T4。
//! 关键约束来自 5.7 / FR-08.18~08.20：
//! * 每个程序必须显式声明来源，更新只覆盖 `source.type = "github" | "url"` 的程序；
//! * `bundle` 程序随包更新（走整包替换）；
//! * `none`（孤本/手工导入）与外来 exe 一律保留，只在结果里标注；
//! * 本地版本比远程新时不回退（记 `LocalNewer`）。

use crate::model::{Catalog, Package, Program};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// 本地没有，源里有 → 可新增
    New,
    /// 两边都有，远程版本更高 → 可更新
    Update,
    /// 两边都有，版本相同
    Same,
    /// 两边都有，本地版本更高（不回退）
    LocalNewer,
    /// 只在本地（源里没有，或手工导入）
    LocalOnly,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::New => "可新增",
            Kind::Update => "可更新",
            Kind::Same => "已最新",
            Kind::LocalNewer => "本地更新",
            Kind::LocalOnly => "仅本地",
        }
    }
}

/// 单个程序在更新里的去向
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgAction {
    /// 随更新下载/替换（source 为 github / url）
    Covered,
    /// 随包替换（source 为 bundle）
    Bundle,
    /// 源里新增的程序
    Add,
    /// 无来源（孤本/手工），保留
    KeepNone,
    /// 本地有、源里没有，保留
    KeepForeign,
    /// 与源一致，无需动作
    Unchanged,
}

impl ProgAction {
    pub fn label(self) -> &'static str {
        match self {
            ProgAction::Covered => "可更新",
            ProgAction::Bundle => "随包更新",
            ProgAction::Add => "将新增",
            ProgAction::KeepNone => "保留（无来源）",
            ProgAction::KeepForeign => "保留（未纳管）",
            ProgAction::Unchanged => "不变",
        }
    }

    /// 是否会改动磁盘
    pub fn will_write(self) -> bool {
        matches!(
            self,
            ProgAction::Covered | ProgAction::Bundle | ProgAction::Add
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProgChange {
    pub name: String,
    pub exe: String,
    pub action: ProgAction,
    /// 来源类型（github / bundle / url / none / —）
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PkgChange {
    pub kind: Kind,
    pub id: String,
    pub name: String,
    pub local_version: String,
    pub remote_version: String,
    pub programs: Vec<ProgChange>,
}

impl PkgChange {
    pub fn write_count(&self) -> usize {
        self.programs
            .iter()
            .filter(|p| p.action.will_write())
            .count()
    }

    pub fn keep_count(&self) -> usize {
        self.programs
            .iter()
            .filter(|p| matches!(p.action, ProgAction::KeepNone | ProgAction::KeepForeign))
            .count()
    }
}

/// 一次比对的总账
#[derive(Debug, Clone, Default, Serialize)]
pub struct Plan {
    pub changes: Vec<PkgChange>,
    pub n_update: usize,
    pub n_new: usize,
    pub n_same: usize,
    pub n_local_newer: usize,
    pub n_local_only: usize,
    /// 需要下载/替换的程序总数
    pub n_program_writes: usize,
    /// 会被保留的（无来源 / 未纳管）程序总数
    pub n_program_keeps: usize,
}

impl Plan {
    pub fn summary(&self) -> String {
        format!(
            "可更新 {} / 可新增 {} / 已最新 {} / 仅本地 {}（涉及 {} 个程序，保留 {} 个）",
            self.n_update,
            self.n_new,
            self.n_same,
            self.n_local_only + self.n_local_newer,
            self.n_program_writes,
            self.n_program_keeps
        )
    }

    /// 是否有需要动手的变更
    pub fn has_work(&self) -> bool {
        self.n_update + self.n_new > 0
    }

    /// v1.94.0：`changes` 被 `retain` 过滤后，按剩余条目重算全部汇总计数，
    /// 避免 `summary()` / `has_work()` 仍按过滤前的数字显示。
    /// 口径与 `diff()` 增量累加保持一致：Update/New/Same/LocalNewer/LocalOnly
    /// 各计一次；程序写数计 Covered/Bundle，保留数计 KeepNone/KeepForeign。
    pub fn recount(&mut self) {
        let mut n_update = 0usize;
        let mut n_new = 0usize;
        let mut n_same = 0usize;
        let mut n_local_newer = 0usize;
        let mut n_local_only = 0usize;
        let mut n_writes = 0usize;
        let mut n_keeps = 0usize;
        for c in &self.changes {
            match c.kind {
                Kind::Update => n_update += 1,
                Kind::New => n_new += 1,
                Kind::Same => n_same += 1,
                Kind::LocalNewer => n_local_newer += 1,
                Kind::LocalOnly => n_local_only += 1,
            }
            for p in &c.programs {
                match p.action {
                    ProgAction::Covered | ProgAction::Bundle => n_writes += 1,
                    ProgAction::KeepNone | ProgAction::KeepForeign => n_keeps += 1,
                    ProgAction::Add | ProgAction::Unchanged => {}
                }
            }
        }
        self.n_update = n_update;
        self.n_new = n_new;
        self.n_same = n_same;
        self.n_local_newer = n_local_newer;
        self.n_local_only = n_local_only;
        self.n_program_writes = n_writes;
        self.n_program_keeps = n_keeps;
    }
}

fn src_type(p: &Program) -> String {
    p.extra
        .get("source")
        .and_then(|s| s.get("type"))
        .and_then(|t| t.as_str())
        .unwrap_or("none")
        .to_string()
}

fn find_prog<'a>(pkg: &'a Package, exe: &str) -> Option<&'a Program> {
    pkg.programs.iter().find(|p| {
        p.exe.eq_ignore_ascii_case(exe) || (!p.name.is_empty() && p.name.eq_ignore_ascii_case(exe))
    })
}

/// 比对：`local` 是本地清单，`remote` 是远程源
pub fn diff(local: &Catalog, remote: &Catalog) -> Plan {
    let mut plan = Plan::default();

    for rp in &remote.packages {
        let lp = local.packages.iter().find(|p| p.id == rp.id);
        let Some(lp) = lp else {
            // 源里有、本地没有 → 可新增，所有程序都算 Add
            let programs: Vec<ProgChange> = rp
                .programs
                .iter()
                .map(|p| ProgChange {
                    name: p.name.clone(),
                    exe: p.exe.clone(),
                    action: ProgAction::Add,
                    source: src_type(p),
                })
                .collect();
            plan.n_new += 1;
            plan.n_program_writes += programs.len();
            plan.changes.push(PkgChange {
                kind: Kind::New,
                id: rp.id.clone(),
                name: rp.name.clone(),
                local_version: String::new(),
                remote_version: rp.version.clone(),
                programs,
            });
            continue;
        };

        let ord = crate::model::cmp_version(&rp.version, &lp.version);
        let kind = match ord {
            std::cmp::Ordering::Greater => Kind::Update,
            std::cmp::Ordering::Equal => Kind::Same,
            std::cmp::Ordering::Less => Kind::LocalNewer,
        };
        let upgrading = matches!(kind, Kind::Update);

        // 程序级比对：以远程为准，逐个程序决定动作
        let mut programs: Vec<ProgChange> = Vec::new();
        for rprog in &rp.programs {
            let action = if !upgrading {
                ProgAction::Unchanged
            } else if find_prog(lp, &rprog.exe).is_none() {
                ProgAction::Add
            } else {
                match src_type(rprog).as_str() {
                    "bundle" => ProgAction::Bundle,
                    // 无来源的不该被更新覆盖（源里声明 none 也是一种显式声明）
                    "none" => ProgAction::KeepNone,
                    _ => ProgAction::Covered,
                }
            };
            programs.push(ProgChange {
                name: rprog.name.clone(),
                exe: rprog.exe.clone(),
                action,
                source: src_type(rprog),
            });
        }
        // 本地有、源里没有 → 保留（未纳管）
        for lprog in &lp.programs {
            let in_remote = rp
                .programs
                .iter()
                .any(|p| p.exe.eq_ignore_ascii_case(&lprog.exe));
            if !in_remote {
                programs.push(ProgChange {
                    name: lprog.name.clone(),
                    exe: lprog.exe.clone(),
                    action: ProgAction::KeepForeign,
                    source: src_type(lprog),
                });
            }
        }

        let writes = programs
            .iter()
            .filter(|p| matches!(p.action, ProgAction::Covered | ProgAction::Bundle))
            .count();
        let keeps = programs
            .iter()
            .filter(|p| matches!(p.action, ProgAction::KeepNone | ProgAction::KeepForeign))
            .count();

        match kind {
            Kind::Update => plan.n_update += 1,
            Kind::Same => plan.n_same += 1,
            Kind::LocalNewer => plan.n_local_newer += 1,
            _ => {}
        }
        plan.n_program_writes += writes;
        plan.n_program_keeps += keeps;
        plan.changes.push(PkgChange {
            kind,
            id: rp.id.clone(),
            name: rp.name.clone(),
            local_version: lp.version.clone(),
            remote_version: rp.version.clone(),
            programs,
        });
    }

    // 只在本地：源里没有的包（含手工拖入的）
    for lp in &local.packages {
        if remote.packages.iter().any(|r| r.id == lp.id) {
            continue;
        }
        let programs: Vec<ProgChange> = lp
            .programs
            .iter()
            .map(|p| ProgChange {
                name: p.name.clone(),
                exe: p.exe.clone(),
                action: ProgAction::KeepForeign,
                source: src_type(p),
            })
            .collect();
        plan.n_local_only += 1;
        plan.n_program_keeps += programs.len();
        plan.changes.push(PkgChange {
            kind: Kind::LocalOnly,
            id: lp.id.clone(),
            name: lp.name.clone(),
            local_version: lp.version.clone(),
            remote_version: String::new(),
            programs,
        });
    }

    // 展示顺序：可更新 → 可新增 → 仅本地 → 本地更新 → 已最新
    plan.changes.sort_by_key(|c| match c.kind {
        Kind::Update => 0,
        Kind::New => 1,
        Kind::LocalOnly => 2,
        Kind::LocalNewer => 3,
        Kind::Same => 4,
    });
    plan
}

/// v1.94.0：把用户勾选「停止升级」的包从比对计划中剔除——界面源同步与 CLI 共用同一口径。
///
/// 返回被跳过包的 `(id, name)`，调用方据此做汇总 / 提示；只要发生剔除就立即
/// `recount()`，保证 `summary()`、`has_work()` 与剩余 `changes` 完全一致。
/// 注意：本函数只过滤"计划/比对结果"，不碰本地清单，也不影响已在下载队列里的任务。
pub fn split_stopped_changes(plan: &mut Plan, packages: &[Package]) -> Vec<(String, String)> {
    let stopped: std::collections::HashSet<&str> = packages
        .iter()
        .filter(|p| p.stop_update())
        .map(|p| p.id.as_str())
        .collect();
    let mut removed: Vec<(String, String)> = Vec::new();
    plan.changes.retain(|c| {
        if stopped.contains(c.id.as_str()) {
            removed.push((c.id.clone(), c.name.clone()));
            false
        } else {
            true
        }
    });
    if !removed.is_empty() {
        plan.recount();
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg(id: &str, stop: bool) -> Package {
        let mut p = Package {
            id: id.to_string(),
            name: id.to_string(),
            ..Default::default()
        };
        if stop {
            p.extra
                .insert("stop_update".into(), serde_json::json!(true));
        }
        p
    }

    fn change(id: &str, kind: Kind, action: ProgAction) -> PkgChange {
        PkgChange {
            kind,
            id: id.to_string(),
            name: id.to_string(),
            local_version: "1.0.0".to_string(),
            remote_version: "2.0.0".to_string(),
            programs: vec![ProgChange {
                name: "p".to_string(),
                exe: "p.exe".to_string(),
                action,
                source: "github".to_string(),
            }],
        }
    }

    #[test]
    fn stop_update_defaults_false_and_reads_bool() {
        assert!(!pkg("a", false).stop_update());
        assert!(pkg("b", true).stop_update());
        // 非布尔值（误写成字符串）按 false 处理，不报错
        let mut p = pkg("c", false);
        p.extra
            .insert("stop_update".into(), serde_json::json!("yes"));
        assert!(!p.stop_update());
    }

    #[test]
    fn split_removes_stopped_and_recounts() {
        let packages = vec![pkg("keep", false), pkg("stop", true)];
        let mut plan = Plan::default();
        plan.changes
            .push(change("keep", Kind::Update, ProgAction::Covered));
        plan.changes
            .push(change("stop", Kind::Update, ProgAction::Covered));
        // 模拟 diff 填好的过滤前计数（2 个待更新 / 2 个写数程序）
        plan.n_update = 2;
        plan.n_program_writes = 2;

        let removed = split_stopped_changes(&mut plan, &packages);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].0, "stop");
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0].id, "keep");
        // 计数随剩余条目重算，summary / has_work 与之一致
        assert_eq!(plan.n_update, 1);
        assert_eq!(plan.n_program_writes, 1);
        assert!(plan.has_work());
        assert!(plan.summary().contains("可更新 1"));
    }

    #[test]
    fn split_without_stopped_keeps_plan_intact() {
        let packages = vec![pkg("a", false)];
        let mut plan = Plan::default();
        plan.changes
            .push(change("a", Kind::Same, ProgAction::Unchanged));
        plan.n_same = 1;

        let removed = split_stopped_changes(&mut plan, &packages);
        assert!(removed.is_empty());
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.n_same, 1);
        assert_eq!(plan.n_program_writes, 0);
    }
}
