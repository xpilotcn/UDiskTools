//! 下载替换事务（M3 T4）：staging → 校验 → 备份 → 原子替换 → 回写清单。
//!
//! 管辖规则（5.7 / FR-08.18a 的落点）：
//! * `bundle` 程序只随包级上游整包替换；
//! * `github` 程序用自己声明的 repo 单独替换；
//! * `none` / 无来源 / 本地多出来的外来 exe **一律不动**，只在结果里列出"保留"。
//!
//! 事务顺序刻意做成"磁盘先、清单后"：所有文件替换成功后才写 `catalog.json`；
//! 任一文件操作失败就按逆序回滚到备份，清单保持旧版本。

use crate::fetch;
use crate::model::{self, Catalog};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutStat {
    /// 已替换到新版本
    Updated,
    /// 上游版本不比本地新
    AlreadyLatest,
}

impl OutStat {
    pub fn label(self) -> &'static str {
        match self {
            OutStat::Updated => "已更新",
            OutStat::AlreadyLatest => "已最新",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub name: String,
    pub from: String,
    pub to: String,
    pub status: OutStat,
    pub message: String,
    /// 被替换（或新装）的文件名
    pub replaced: Vec<String>,
    /// 按来源规则保留、未参与替换的程序
    pub kept: Vec<String>,
    pub backup: Option<PathBuf>,
}

/// 一组下载任务：同一个上游仓库的若干程序共用一次下载与解压
struct Group {
    label: String,
    repo: String,
    /// `Some(url)` = FR-08.11 直链来源，不查 release API，直接下这个地址
    url: Option<String>,
    include: String,
    excludes: Vec<String>,
    /// (清单里的程序下标, 目标文件名)
    targets: Vec<(usize, String)>,
}

fn s_of(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

/// 从直链 URL 取文件名（去掉 query / fragment）；取不到就退回 "download"
fn url_file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let name = path.rsplit('/').next().unwrap_or("").trim();
    if name.is_empty() {
        "download".to_string()
    } else {
        name.to_string()
    }
}

/// v1.75：资产名看起来像不像 Windows 包（只用来给报错补一句人话解释）
///
/// v1.84：后半个判据（`.exe` / `.msi`）交给 `payload::is_exe_or_msi`，
/// 不再在这儿另写一张后缀表——以前是 `n.contains(".exe")`，写成 `a.msi.txt` 也会中。
fn looks_windows(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["win", "windows", "x64", "amd64", "x86_64"]
        .iter()
        .any(|k| n.contains(k))
        || crate::payload::is_exe_or_msi(name)
}

fn excludes_of(v: &serde_json::Value) -> Vec<String> {
    v.get("asset_exclude")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn include_of(v: &serde_json::Value) -> String {
    let s = s_of(v, "asset_include");
    if s.trim().is_empty() {
        "*".to_string()
    } else {
        s
    }
}

fn prog_source_type(p: &model::Program) -> String {
    p.extra
        .get("source")
        .and_then(|s| s.get("type"))
        .and_then(|t| t.as_str())
        .unwrap_or("none")
        .to_string()
}

pub fn stamp() -> String {
    // 2026-12-20T23:08:08+08:00 → 20261220-230808
    let s = model::now_local_iso();
    let d = s.get(0..10).unwrap_or("0000-00-00").replace('-', "");
    let t = s.get(11..19).unwrap_or("00:00:00").replace(':', "");
    format!("{d}-{t}")
}

/// 更新一个包（按其程序来源分派）
///
/// `resume` = 这次是"接着上次没下完的活儿干"（v1.39 断点续传）：
/// staging 里的分片保留、失败也保留，`fetch` 用 Range 续写；成功照样清干净。
#[allow(clippy::too_many_arguments)]
pub fn update_package(
    root: &Path,
    catalog: &mut Catalog,
    pkg_id: &str,
    token: Option<&str>,
    force: bool,
    max_bytes: u64,
    mirrors: &[String],
    resume: bool,
    // v1.45：并发更新时这几样都要能传下去——停机开关（取消）、字节进度（下载中心），
    // 以及"清单由调用方在 UI 线程合并落盘"（`save=false`，避免两个线程抢 catalog.json）
    halt: crate::net::Halt<'_>,
    // v1.58：`progress(已下字节, 总字节)`。原来只报已下字节，调用方拿不到总量，
    // 下载中心里"全选更新"那几条就永远算不出百分比（进度条零长、百分比恒 0%）。
    // 总量未知（服务器没给 Content-Length）时第二项传 0。
    progress: &mut dyn FnMut(u64, u64),
    save: bool,
    // v1.47：更新成功后是否保留旧版本（`false` = 连本次备份一起删掉，只留新版本）
    keep_old: bool,
    report: &mut dyn FnMut(&str),
) -> Result<Outcome, String> {
    let Some(idx) = catalog.packages.iter().position(|p| p.id == pkg_id) else {
        return Err(format!("清单里没有「{pkg_id}」"));
    };
    let pkg_name = catalog.packages[idx].name.clone();
    let cur_version = catalog.packages[idx].version.clone();
    let rel_dir = catalog.packages[idx].dir.clone();
    // v1.87：apps 根可配置，统一走 paths::resolve
    let pkg_dir = if rel_dir.is_empty() {
        crate::paths::resolve(root, &format!("apps/{pkg_id}"))
    } else {
        crate::paths::resolve(root, &rel_dir)
    };
    if !pkg_dir.is_dir() {
        return Err(format!(
            "包目录不存在：{}（先在软件库里导入，或检查目录结构）",
            pkg_dir.display()
        ));
    }

    // ---- 收集任务
    let pkg_src = catalog.packages[idx]
        .extra
        .get("package_source")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let pkg_repo = s_of(&pkg_src, "repo");
    let mut groups: Vec<Group> = Vec::new();
    let mut kept: Vec<String> = Vec::new();

    // bundle 程序 → 包级上游一组
    let bundle_targets: Vec<(usize, String)> = catalog.packages[idx]
        .programs
        .iter()
        .enumerate()
        .filter(|(_, p)| prog_source_type(p) == "bundle")
        .map(|(i, p)| (i, p.exe.clone()))
        .collect();
    if !bundle_targets.is_empty() {
        if pkg_repo.split('/').count() == 2 {
            groups.push(Group {
                label: format!("包级 {pkg_repo}"),
                repo: pkg_repo.clone(),
                url: None,
                include: include_of(&pkg_src),
                excludes: excludes_of(&pkg_src),
                targets: bundle_targets,
            });
        } else {
            for (_, exe) in bundle_targets {
                kept.push(format!("{exe}（包级上游不可解析）"));
            }
        }
    }

    // github 程序 → 各自一组
    for (i, p) in catalog.packages[idx].programs.iter().enumerate() {
        if prog_source_type(p) != "github" {
            continue;
        }
        let src = p
            .extra
            .get("source")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let repo = s_of(&src, "repo");
        if repo.split('/').count() != 2 {
            kept.push(format!("{}（来源缺 repo）", p.exe));
            continue;
        }
        groups.push(Group {
            label: format!("{} ← {repo}", p.exe),
            repo,
            url: None,
            include: include_of(&src),
            excludes: excludes_of(&src),
            targets: vec![(i, p.exe.clone())],
        });
    }

    // FR-08.11 直链程序 → 各自一组（直链通常一个地址只对应一个包）
    for (i, p) in catalog.packages[idx].programs.iter().enumerate() {
        if prog_source_type(p) != "direct" {
            continue;
        }
        let src = p
            .extra
            .get("source")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        // 程序级 url 优先，缺了退到包级 package_source.url
        let mut url = s_of(&src, "url");
        if url.trim().is_empty() {
            url = s_of(&pkg_src, "url");
        }
        let url = url.trim().to_string();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            kept.push(format!("{}（直链缺 url 或不是 http(s)）", p.exe));
            continue;
        }
        groups.push(Group {
            label: format!("{} ← 直链", p.exe),
            repo: String::new(),
            url: Some(url),
            include: include_of(&src),
            excludes: excludes_of(&src),
            targets: vec![(i, p.exe.clone())],
        });
    }

    // none / 其它来源：明确保留
    for p in &catalog.packages[idx].programs {
        let t = prog_source_type(p);
        if t != "bundle" && t != "github" && t != "direct" {
            kept.push(format!("{}（来源 {t}，不参与替换）", p.exe));
        }
    }

    if groups.is_empty() {
        return Err(format!(
            "「{pkg_name}」没有可更新的来源：{}",
            if kept.is_empty() {
                "包内没有声明 github / bundle / direct 的程序".to_string()
            } else {
                kept.join("；")
            }
        ));
    }

    // ---- staging
    // v1.39：续传模式**不清** staging —— 里面 `{gi}-{dl_name}` 就是上次的半截文件，
    // 留着 `fetch` 才能带 Range 接着写；正常更新照旧清空重来。
    let staging = root.join("data").join("staging").join(pkg_id);
    if staging.exists() && !resume {
        let _ = std::fs::remove_dir_all(&staging);
    }
    std::fs::create_dir_all(&staging).map_err(|e| format!("创建 staging 失败：{e}"))?;

    let result = run_groups(
        root, catalog, idx, &pkg_dir, &staging, &groups, token, force, max_bytes, mirrors, halt,
        progress, report,
    );

    // 成功一定清；失败时只有续传模式留分片（错误信息已带出，下次启动接着下）
    if result.is_ok() || !resume {
        let _ = std::fs::remove_dir_all(&staging);
    } else {
        crate::log::warn(format!(
            "更新未完成，已保留分片供下次续传：{}",
            staging.display()
        ));
    }

    let (replaced, backup, new_version) = result?;

    if replaced.is_empty() {
        return Ok(Outcome {
            name: pkg_name,
            from: cur_version.clone(),
            to: cur_version,
            status: OutStat::AlreadyLatest,
            message: "上游没有比本地更新的文件，未做改动".to_string(),
            replaced,
            kept,
            backup: None,
        });
    }

    // ---- 回写清单（最后一步）
    {
        let pkg = &mut catalog.packages[idx];
        if !new_version.is_empty() {
            pkg.version = new_version.clone();
        }
        let size: u64 = pkg
            .programs
            .iter()
            .filter_map(|p| std::fs::metadata(pkg_dir.join(&p.exe)).ok())
            .map(|m| m.len())
            .sum();
        pkg.extra
            .insert("size_bytes".to_string(), serde_json::json!(size));
        pkg.extra.insert(
            "updated_at".to_string(),
            serde_json::json!(model::now_local_iso()),
        );
    }
    let to = catalog.packages[idx].version.clone();
    if save {
        catalog
            .save(root)
            .map_err(|e| format!("文件已替换但清单写入失败（下次启动会以磁盘为准）：{e}"))?;
    }

    prune_backups(
        &pkg_dir,
        catalog.packages[idx].extra.get("backup_keep"),
        keep_old,
    );

    // v1.47：不保留旧版时备份已被 prune 删掉，别再把一个已不存在的路径报回去
    let backup = if keep_old { backup } else { None };
    Ok(Outcome {
        name: pkg_name,
        from: cur_version,
        to,
        status: OutStat::Updated,
        message: format!("替换 {} 个文件", replaced.len()),
        replaced,
        kept,
        backup,
    })
}

type GroupResult = (Vec<String>, Option<PathBuf>, String);

#[allow(clippy::too_many_arguments)]
fn run_groups(
    _root: &Path,
    catalog: &mut Catalog,
    idx: usize,
    pkg_dir: &Path,
    staging: &Path,
    groups: &[Group],
    token: Option<&str>,
    force: bool,
    max_bytes: u64,
    mirrors: &[String],
    halt: crate::net::Halt<'_>,
    progress: &mut dyn FnMut(u64, u64),
    report: &mut dyn FnMut(&str),
) -> Result<GroupResult, String> {
    let mut replaced: Vec<String> = Vec::new();
    let mut kept_notes: Vec<String> = Vec::new();
    let mut backup_dir: Option<PathBuf> = None;
    // (目标文件, 备份文件)：rename 前登记，失败时逆序恢复
    let mut journal: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let mut best_version = String::new();

    for (gi, g) in groups.iter().enumerate() {
        // ---- 1) 解析上游：GitHub release（repo）或官网直链（url，FR-08.11）
        let mut probed: Option<crate::direct::Probe> = None;
        let (dl_url, dl_name, dl_size, remote_version, hint) = match &g.url {
            Some(url) => {
                report(&format!("探测直链 {url}"));
                let p = crate::direct::probe(url, 20_000)?;
                report(&format!("直链当前：{}", p.brief()));
                let name = url_file_name(url);
                let hint = catalog.packages[idx]
                    .extra
                    .get("package_source")
                    .and_then(|v| v.get("version"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                probed = Some(p.clone());
                (url.clone(), name, p.len, String::new(), hint)
            }
            None => {
                report(&format!("查询上游 {}", g.repo));
                let rel = fetch::latest(&g.repo, token, 20_000)?;
                report(&format!(
                    "{}：最新 {}{}",
                    g.repo,
                    rel.version,
                    if rel.page.is_empty() {
                        String::new()
                    } else {
                        format!("（{}）", rel.page)
                    }
                ));
                let Some(asset) = fetch::pick(&rel, &g.include, &g.excludes) else {
                    // v1.75：报错得让人一眼看懂——列出真实资产名，并区分
                    // "上游这版压根没发 Windows 包"（等上游）与"发了但对不上规则"（改规则）
                    let mut names: Vec<&str> =
                        rel.assets.iter().map(|a| a.name.as_str()).take(6).collect();
                    if rel.assets.len() > names.len() {
                        names.push("…");
                    }
                    let has_win = rel.assets.iter().any(|a| looks_windows(&a.name));
                    return Err(format!(
                        "{} 的 release {} 里没有匹配 `{}` 的资产：{}{}",
                        g.repo,
                        rel.tag,
                        g.include,
                        names.join(" / "),
                        if has_win {
                            "（有 Windows 包但规则对不上，在「编辑」里改资产规则后重试）"
                        } else {
                            "（这个版本没有 Windows 包，多半只发了手机端或源码，等上游补齐再更新）"
                        }
                    ));
                };
                (
                    asset.url.clone(),
                    asset.name.clone(),
                    asset.size,
                    rel.version.clone(),
                    String::new(),
                )
            }
        };

        // ---- 2) 版本闸门
        let local = catalog.packages[idx].version.clone();
        let newer = if g.url.is_some() {
            // 直链没有 tag：版本号靠清单里手工维护，另外允许"上游文件变了"触发
            let ver_newer = !hint.is_empty()
                && model::cmp_version(&hint, &local) == std::cmp::Ordering::Greater;
            let fp_changed = match (crate::direct::saved_fp(&catalog.packages[idx]), &probed) {
                (Some(old), Some(p)) => {
                    let now = p.fingerprint();
                    !now.is_empty() && old != now
                }
                _ => false,
            };
            force || ver_newer || fp_changed
        } else {
            force || model::cmp_version(&remote_version, &local) == std::cmp::Ordering::Greater
        };
        if !newer {
            kept_notes.push(format!(
                "{}（本地 {} 不旧于上游 {}）",
                g.label,
                local,
                if remote_version.is_empty() {
                    if hint.is_empty() {
                        "直链未变化"
                    } else {
                        &hint
                    }
                } else {
                    &remote_version
                }
            ));
            continue;
        }

        report(&format!("下载 {dl_name}"));
        if max_bytes > 0 && dl_size > max_bytes {
            return Err(format!(
                "{dl_name} 体积 {:.1} MB 超过设定的自动更新上限 {:.1} MB（在设置里调整或手动更新）",
                dl_size as f64 / 1048576.0,
                max_bytes as f64 / 1048576.0
            ));
        }
        let file = staging.join(format!("{gi}-{dl_name}"));
        // FR-08.14 ④ 空间校验：下载件 + 原件备份 + 解压副本三份都要落在数据目录所在盘，
        // 动手前先算总账，放不下就不动磁盘（避免下到一半才发现盘满，留下半截文件）
        if let Some(d) = crate::sysinfo::disk_of(pkg_dir) {
            let old: u64 = g
                .targets
                .iter()
                .filter_map(|(_, exe)| std::fs::metadata(pkg_dir.join(exe)).ok())
                .map(|m| m.len())
                .sum();
            let need = need_bytes(dl_size, old);
            let free = (d.free_gb * 1_073_741_824.0) as u64;
            if free < need {
                return Err(format!(
                    "{}：{} 盘剩余 {:.0} MB，本次替换约需 {:.0} MB（下载 {:.0} MB + 备份 {:.0} MB + 解压余量），空间不足，未改动任何文件",
                    dl_name,
                    d.letter,
                    free as f64 / 1048576.0,
                    need as f64 / 1048576.0,
                    dl_size as f64 / 1048576.0,
                    old as f64 / 1048576.0
                ));
            }
        }
        let asset = fetch::Asset {
            name: dl_name.clone(),
            url: dl_url.clone(),
            size: dl_size,
        };
        let got = fetch::download_progress(
            &asset,
            &file,
            token,
            max_bytes,
            300_000,
            mirrors,
            halt,
            &mut |n, _hint| progress(n, dl_size),
        );
        let got = match got {
            Ok(fetch::Downloaded::Done(n)) => n,
            // v1.45：暂停 / 取消 → 原样往上抛，由调用方决定怎么收尾（分片保留）
            Ok(fetch::Downloaded::Paused(_)) => {
                return Err(crate::fetch::PAUSED.to_string());
            }
            Err(e) => return Err(e),
        };
        if dl_size > 0 && got != dl_size {
            return Err(format!(
                "下载不完整：{dl_name} 期望 {dl_size} 字节，实收 {got}"
            ));
        }

        let work = staging.join(format!("x{gi}"));
        // v1.39：解包目录每次重来（里头可能还留着上次中断时的旧 exe，
        // `locate_exe` 会认错文件）；下载件才是续传对象，这里不动它。
        let _ = std::fs::remove_dir_all(&work);
        // 直链可能是单文件 exe，也可能还是压缩包：按内容判断，别一刀切去解压
        if crate::unpack::is_archive(&file) {
            report("解包");
            fetch::unpack(&file, &work)?;
        } else {
            std::fs::create_dir_all(&work).map_err(|e| format!("创建解包目录失败：{e}"))?;
            std::fs::copy(&file, work.join(&dl_name))
                .map_err(|e| format!("直链文件落地失败：{e}"))?;
        }

        for (prog_i, exe) in &g.targets {
            let _ = prog_i;
            let Some((src, exact)) = fetch::locate_exe(&work, exe) else {
                kept_notes.push(format!("{exe}（上游包里没找到同名 exe，保留原文件）"));
                continue;
            };
            if !exact {
                kept_notes.push(format!(
                    "{exe}（上游改名为 {}，按清单名落盘）",
                    src.file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default()
                ));
            }
            let target = pkg_dir.join(exe);
            let existed = target.exists();
            let bak = if existed {
                let bdir = match &backup_dir {
                    Some(d) => d.clone(),
                    None => {
                        let d = pkg_dir.join(".versions").join(stamp());
                        std::fs::create_dir_all(&d)
                            .map_err(|e| format!("创建备份目录失败：{e}"))?;
                        backup_dir = Some(d.clone());
                        d
                    }
                };
                // v1.68：`exe` 可能带子目录（`current/rustyfiles.exe`），
                // 备份目录里也要有对应层级，否则 copy 报「找不到指定的路径」。
                let b = bdir.join(exe);
                if let Some(par) = b.parent()
                    && let Err(e) = std::fs::create_dir_all(par)
                {
                    let _ = rollback(&journal);
                    return Err(format!("创建备份子目录失败：{e}"));
                }
                std::fs::copy(&target, &b).map_err(|e| {
                    let _ = rollback(&journal);
                    format!("备份 {exe} 失败：{e}")
                })?;
                Some(b)
            } else {
                None
            };

            let tmp = pkg_dir.join(format!("{exe}.udt-new"));
            // 新装到子目录（`current/xxx.exe`）时父目录可能还不存在
            if let Some(par) = tmp.parent()
                && let Err(e) = std::fs::create_dir_all(par)
            {
                let _ = rollback(&journal);
                return Err(format!("创建目标子目录失败：{e}"));
            }
            if let Err(e) = std::fs::copy(&src, &tmp) {
                let _ = rollback(&journal);
                return Err(format!("写入 {exe} 失败：{e}"));
            }
            journal.push((target.clone(), bak));
            if let Err(e) = std::fs::rename(&tmp, &target) {
                let _ = std::fs::remove_file(&tmp);
                let _ = rollback(&journal);
                return Err(format!("替换 {exe} 失败：{e}"));
            }
            replaced.push(exe.clone());
        }

        // 版本号：GitHub 用 release tag，直链用清单里手工维护的 version
        let cand = if g.url.is_some() {
            hint.clone()
        } else {
            remote_version.clone()
        };
        if !cand.is_empty()
            && model::cmp_version(&cand, &best_version) == std::cmp::Ordering::Greater
        {
            best_version = cand;
        }
        // 直链：把这次看到的指纹记进清单，否则下次检查又会当成"有变化"
        if let Some(p) = &probed {
            crate::direct::save_probe(&mut catalog.packages[idx], p);
        }
    }

    for note in kept_notes {
        if !replaced.iter().any(|r| note.starts_with(r.as_str())) {
            // 只记日志，不污染 replaced
            crate::log::info(format!("安装保留：{note}"));
        }
    }

    Ok((replaced, backup_dir, best_version))
}

/// 逆序把备份复制回目标；没有备份的（新装）直接删掉
fn rollback(journal: &[(PathBuf, Option<PathBuf>)]) -> std::io::Result<()> {
    for (target, bak) in journal.iter().rev() {
        match bak {
            Some(b) => {
                if b.exists() {
                    std::fs::copy(b, target)?;
                }
            }
            None => {
                let _ = std::fs::remove_file(target);
            }
        }
    }
    Ok(())
}

/// 用远程清单刷新本地包的元信息（名字/简介/来源定义/程序清单），但**不动**
/// 版本号、落盘路径与本地独有程序。
///
/// 这解决的是一类实际冲突：远程删了某个 exe，本地文件还在；
/// 直接整包覆盖会让那个 exe 变成"没有定义的孤儿文件"，所以这里按 exe 名合并。
pub fn merge_pkg_meta(local: &mut model::Package, remote: &model::Package) -> Vec<String> {
    local.name = remote.name.clone();
    local.category_id = remote.category_id.clone();
    local.description = remote.description.clone();
    local.tags = remote.tags.clone();
    if let Some(ps) = remote.extra.get("package_source") {
        local.extra.insert("package_source".to_string(), ps.clone());
    }
    for k in ["homepage", "license", "update_strategy", "backup_keep"] {
        if let Some(v) = remote.extra.get(k) {
            local.extra.insert(k.to_string(), v.clone());
        }
    }
    let mut added: Vec<String> = Vec::new();
    for rp in &remote.programs {
        match local
            .programs
            .iter_mut()
            .find(|p| p.exe.eq_ignore_ascii_case(&rp.exe))
        {
            Some(lp) => {
                lp.name = rp.name.clone();
                lp.id = rp.id.clone();
                lp.default = rp.default;
                lp.run_as_admin = rp.run_as_admin;
                if let Some(s) = rp.extra.get("source") {
                    lp.extra.insert("source".to_string(), s.clone());
                }
                for (k, v) in &rp.extra {
                    lp.extra.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            None => {
                local.programs.push(rp.clone());
                added.push(rp.exe.clone());
            }
        }
    }
    added
}

/// 清掉"远程清单里有、磁盘上却没有文件"的程序条目（仅限本次 merge 新追加的）。
/// 不做这步，整包更新后界面会出现点不开的幽灵条目。
pub fn drop_ghost_programs(
    catalog: &mut Catalog,
    root: &Path,
    pkg_id: &str,
    added: &[String],
) -> Vec<String> {
    let Some(pkg) = catalog.packages.iter_mut().find(|p| p.id == pkg_id) else {
        return Vec::new();
    };
    let dir = if pkg.dir.is_empty() {
        crate::paths::resolve(root, &format!("apps/{pkg_id}"))
    } else {
        crate::paths::resolve(root, &pkg.dir)
    };
    let mut dropped = Vec::new();
    pkg.programs.retain(|p| {
        let ghost =
            added.iter().any(|a| a.eq_ignore_ascii_case(&p.exe)) && !dir.join(&p.exe).exists();
        if ghost {
            dropped.push(p.exe.clone());
        }
        !ghost
    });
    dropped
}

/// 只保留最近 `keep` 份旧版本。
///
/// v1.47：`keep_old = false`（默认）时**一份都不留**——更新成功后把本次备份一起删掉，
/// 磁盘上只留新版本；`extra.backup_keep` 仍可在"保留"的前提下把份数抬高。
fn prune_backups(pkg_dir: &Path, keep: Option<&serde_json::Value>, keep_old: bool) {
    let n = if keep_old {
        keep.and_then(|v| v.as_u64()).unwrap_or(1).max(1) as usize
    } else {
        0
    };
    let dir = pkg_dir.join(".versions");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut subs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    subs.sort();
    subs.reverse();
    for old in subs.into_iter().skip(n) {
        let _ = std::fs::remove_dir_all(old);
    }
    // 空目录也清掉，别在包目录里留一个空的 `.versions`
    if std::fs::read_dir(&dir)
        .map(|mut d| d.next().is_none())
        .unwrap_or(false)
    {
        let _ = std::fs::remove_dir(&dir);
    }
}

/// 替换所需空间估算（FR-08.14 ④）：下载件 + 原件备份 + 解压后的副本，按 1.3 倍保守估。
fn need_bytes(asset_size: u64, old_size: u64) -> u64 {
    ((asset_size as f64 + old_size as f64) * 1.3) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_need_estimate() {
        // 1 MB 下载 + 1 MB 旧版 → 约 2.6 MB（含解压余量）
        assert_eq!(need_bytes(1 << 20, 1 << 20), (2.6 * 1048576.0) as u64);
        // 新装（无旧版）也要给下载件留位
        assert!(need_bytes(10 << 20, 0) > 10 << 20);
        // 都是 0 时不该算出正数（避免"0 字节需求"占位那种边界）
        assert_eq!(need_bytes(0, 0), 0);
    }

    /// v1.47：不保留旧版 → `.versions` 一份不留，空目录也清掉
    #[test]
    fn prune_backups_drops_all_when_keep_off() {
        let root = std::env::temp_dir().join(format!("udt-prune-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let v = root.join(".versions");
        std::fs::create_dir_all(v.join("20260101")).unwrap();
        std::fs::create_dir_all(v.join("20260102")).unwrap();
        prune_backups(&root, None, false);
        assert!(!v.exists(), "keep_old=false 应把 .versions 整个删掉");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// v1.47：保留旧版 → 只留最近 1 份（`backup_keep` 更大时按它）
    #[test]
    fn prune_backups_keeps_latest_when_keep_on() {
        let root = std::env::temp_dir().join(format!("udt-prune-on-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let v = root.join(".versions");
        for d in ["20260101", "20260102", "20260103"] {
            std::fs::create_dir_all(v.join(d)).unwrap();
        }
        prune_backups(&root, None, true);
        assert_eq!(std::fs::read_dir(&v).unwrap().count(), 1);
        assert!(v.join("20260103").is_dir(), "留下的应是最新那份");
        // backup_keep = 2 时留两份
        let keep2 = serde_json::json!(2);
        std::fs::create_dir_all(v.join("20260104")).unwrap();
        prune_backups(&root, Some(&keep2), true);
        assert_eq!(std::fs::read_dir(&v).unwrap().count(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// v1.75：报错里的"有没有 Windows 包"判断——决定给用户哪句提示
    #[test]
    fn looks_windows_recognizes_desktop_assets() {
        // 真·Windows 资产
        assert!(looks_windows("dsh-go-windows-x64-2.3.0-setup.exe"));
        assert!(looks_windows("App_1.2.3_x64.zip"));
        assert!(looks_windows("tool-amd64.msi"));
        // dsh-Go v2.3.2 那种只有手机端的 release：都判成"没有 Windows 包"
        assert!(!looks_windows("dsh-go-2.3.2-arm64.apk"));
        assert!(!looks_windows("dsh-go-2.3.2-from-2.3.0-arm64.dshdelta"));
        assert!(!looks_windows("SHA256SUMS"));
        assert!(!looks_windows("update.json"));
    }
}
