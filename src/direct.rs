//! FR-08.11 非 GitHub 来源：**官网固定直链 + 版本号手工维护**的简易更新模式。
//!
//! 为什么单开一个模块：这类来源没有 release API，也没有 tag，能拿到的只有
//! "一个固定 URL"和"用户自己在清单里写的版本号"。所以判断"要不要更新"只能靠两条：
//! 1. **版本号**：`package_source.version` 由用户手工维护，比本地高才提示更新；
//! 2. **上游指纹**：直链文件本身变了（`ETag` / `Last-Modified` + `Content-Length`），
//!    即使版本号没改也提示"上游有变化"——现实里最常见的漏改就是忘了维护版本号。
//!
//! 这里只做"探测 + 往更新计划里塞一条"，真正的下载替换仍在 `install::update_package`
//! （它的分组逻辑认得 `direct` 来源），不重复实现事务与回滚。

use crate::model::{Catalog, Package, cmp_version};
use crate::updater::{Kind, PkgChange, Plan, ProgAction, ProgChange};
use serde_json::json;
use std::cmp::Ordering;

/// 清单里的直链来源定义（`package_source`）
#[derive(Debug, Clone, Default)]
pub struct Direct {
    pub url: String,
    /// 手工维护的上游版本号；空表示"只靠指纹判断"
    pub version: String,
}

impl Direct {
    /// 直链必须是 http(s) 绝对地址，其它一律当配置错误
    pub fn is_valid(&self) -> bool {
        let u = self.url.trim();
        u.starts_with("http://") || u.starts_with("https://")
    }
}

fn s(v: &serde_json::Value, k: &str) -> String {
    v.get(k)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// 包的来源是不是直链模式（`package_source.type = "direct"`）
pub fn source_of(pkg: &Package) -> Option<Direct> {
    let ps = pkg.extra.get("package_source")?;
    if s(ps, "type") != "direct" {
        return None;
    }
    let d = Direct {
        url: s(ps, "url"),
        version: s(ps, "version"),
    };
    if d.is_valid() { Some(d) } else { None }
}

/// 一次探测拿到的上游指纹
#[derive(Debug, Clone, Default)]
pub struct Probe {
    pub etag: String,
    pub last_modified: String,
    pub len: u64,
}

impl Probe {
    /// 指纹串。**一律以文件大小为准**（v1.60 需求方明确要求：只看 size 变没变）。
    ///
    /// 为什么改成大小优先：不少 CDN 的 `ETag` 里带时间戳、`Last-Modified` 也跟着回源时间变，
    /// 这两个头会天天翻新——按它们判断，用户每次检查都会看到"上游已变化"，
    /// 真正该更新的包反而被噪音淹掉。大小是个稳的判据：内容换了，尺寸几乎必然不同。
    /// 只有服务器压根不给长度时，才退到 `ETag` / `Last-Modified` 兜底。
    pub fn fingerprint(&self) -> String {
        if self.len > 0 {
            return format!("len:{}", self.len);
        }
        let etag = self.etag.trim();
        if !etag.is_empty() {
            return format!("etag:{etag}");
        }
        let lm = self.last_modified.trim();
        if !lm.is_empty() {
            return format!("lm:{lm}");
        }
        String::new()
    }

    /// 给人看的短描述（状态栏 / 日志用）
    pub fn brief(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.etag.is_empty() {
            parts.push(format!("ETag {}", self.etag));
        }
        if !self.last_modified.is_empty() {
            parts.push(self.last_modified.clone());
        }
        if self.len > 0 {
            parts.push(format!("{:.2} MB", self.len as f64 / 1_048_576.0));
        }
        if parts.is_empty() {
            "（服务器没给可用的标识头）".to_string()
        } else {
            parts.join(" · ")
        }
    }
}

/// 直链返回的错误里带上主机名，用户一眼知道是哪个域名的问题
fn host_of(url: &str) -> String {
    url.split("://")
        .nth(1)
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or("")
        .to_string()
}

/// 只读响应头，不落地：直链动辄几 MB，检查更新阶段不该把整包拖下来。
///
/// v1.60：更新判定改成"只比大小"以后，长度就是关键信息；而不少 CDN / 对象存储
/// 对 `HEAD` 回 405，或者回 200 却不带 `Content-Length`。这种情况退化成
/// `Range: bytes=0-0` 取 `Content-Range` 里的总长度，最多只传 1 字节。
pub fn probe(url: &str, timeout_ms: u32) -> Result<Probe, String> {
    let mut p = match crate::net::head(url, &[("Accept", "*/*")], timeout_ms) {
        Ok(r) => {
            if !(200..300).contains(&r.status) && r.status != 304 {
                return Err(format!("直链返回 HTTP {}（{}）", r.status, host_of(url)));
            }
            Probe {
                etag: r.header("ETag").unwrap_or_default(),
                last_modified: r.header("Last-Modified").unwrap_or_default(),
                len: r
                    .header("Content-Length")
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(0),
            }
        }
        // HEAD 被网关拒（405 / 501 常见）不算失败，接着试 Range
        Err(e) => {
            crate::log::info(format!("直链 HEAD 失败（{e}），改用 Range 探测大小"));
            Probe::default()
        }
    };
    if p.len > 0 {
        return Ok(p);
    }
    let r = crate::net::get(
        url,
        &[("Accept", "*/*"), ("Range", "bytes=0-0")],
        timeout_ms,
    )?;
    if !(200..300).contains(&r.status) {
        return Err(format!("直链返回 HTTP {}（{}）", r.status, host_of(url)));
    }
    // 206 才有 Content-Range: bytes 0-0/1234567
    if let Some(total) = r
        .header("Content-Range")
        .and_then(|cr| cr.rsplit('/').next().map(|v| v.to_string()))
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        p.len = total;
    }
    if p.len == 0
        && let Some(len) = r
            .header("Content-Length")
            .and_then(|v| v.trim().parse::<u64>().ok())
    {
        p.len = len;
    }
    if p.etag.is_empty() {
        p.etag = r.header("ETag").unwrap_or_default();
    }
    if p.last_modified.is_empty() {
        p.last_modified = r.header("Last-Modified").unwrap_or_default();
    }
    Ok(p)
}

/// 上次记录在清单里的指纹（`extra.direct_probe.fp`）
pub fn saved_fp(pkg: &Package) -> Option<String> {
    pkg.extra
        .get("direct_probe")
        .and_then(|v| v.get("fp"))
        .and_then(|v| v.as_str())
        .map(|x| x.to_string())
        .filter(|x| !x.is_empty())
}

/// 把探测结果转成要写进清单的 JSON（`extra.direct_probe`）
pub fn probe_json(p: &Probe) -> serde_json::Value {
    json!({
        "fp": p.fingerprint(),
        "etag": p.etag,
        "last_modified": p.last_modified,
        "len": p.len,
        "at": crate::model::now_local_iso(),
    })
}

/// 把本次探测结果写回清单（成功后由 install / 调用方调用，避免"检查一次提示一次"）
pub fn save_probe(pkg: &mut Package, p: &Probe) {
    pkg.extra.insert("direct_probe".to_string(), probe_json(p));
}

/// 探测结果对"要不要更新"的结论
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// 版本号比本地高
    NewerVersion,
    /// 版本号没变，但上游文件内容变了
    Changed,
    /// 没变化
    Same,
    /// 服务器没给可用标识，只能靠版本号，而版本号没变
    Unknown,
}

/// 判断一个直链包要不要提示更新。
///
/// 只看两件事：`package_source.version` 是否高于本地、上游指纹是否与记录不同。
/// 都不成立就返回 `Same`，**不打扰用户**。
pub fn verdict(pkg: &Package, d: &Direct, p: &Probe) -> Verdict {
    let newer = !d.version.is_empty() && cmp_version(&d.version, &pkg.version) == Ordering::Greater;
    if newer {
        return Verdict::NewerVersion;
    }
    let now = p.fingerprint();
    if now.is_empty() {
        return Verdict::Unknown;
    }
    match saved_fp(pkg) {
        Some(old) if old == now => Verdict::Same,
        // 没有基线时不算"变化"：第一次检查只是把指纹记下来，否则每个新加的直链包
        // 第一次检查都会误报一次"可更新"
        None => Verdict::Unknown,
        // v1.60：判据从"ETag 优先"改成"大小优先"，老清单里存的 `etag:` / `lm:` 基线
        // 与新口径不可比——当它没有基线处理（只重记一次），免得升级后每个直链包报一次假更新
        Some(old) if !old.starts_with("len:") => Verdict::Unknown,
        _ => Verdict::Changed,
    }
}

/// 把直链包里的程序摊成"随包更新"的动作
fn programs_of(pkg: &Package) -> Vec<ProgChange> {
    pkg.programs
        .iter()
        .map(|p| ProgChange {
            name: p.name.clone(),
            exe: p.exe.clone(),
            action: ProgAction::Bundle, // 整包替换，与 bundle 语义一致
            source: "direct".to_string(),
        })
        .collect()
}

/// 检查更新时给计划补上直链包（订阅源里没有它们，`updater::diff` 天然覆盖不到）。
///
/// 返回 `(新增条目数, 待落盘的基线, 无法探测条数)`。基线由调用方写回清单：
/// 探测动作可能跑在后台线程，直接改清单会与 UI 的保存打架，所以只把结果带出去。
pub fn augment(
    plan: &mut Plan,
    local: &Catalog,
    timeout_ms: u32,
) -> (usize, Vec<(String, serde_json::Value)>, usize) {
    let mut added = 0usize;
    let mut baselines: Vec<(String, serde_json::Value)> = Vec::new();
    let mut skipped = 0usize;

    for pkg in &local.packages {
        let Some(d) = source_of(pkg) else { continue };
        // 订阅源里已经有这个包（diff 已产出条目），以源为准，不重复
        if plan.changes.iter().any(|c| c.id == pkg.id) {
            continue;
        }
        let p = match probe(&d.url, timeout_ms) {
            Ok(p) => p,
            Err(e) => {
                crate::log::warn(format!("直链探测「{}」失败：{e}", pkg.name));
                skipped += 1;
                continue;
            }
        };
        match verdict(pkg, &d, &p) {
            Verdict::Same => {}
            Verdict::Unknown => {
                // 第一次见这个包，或服务器不给标识：只记基线，不提示
                baselines.push((pkg.id.clone(), probe_json(&p)));
                crate::log::info(format!("直链「{}」记录上游基线：{}", pkg.name, p.brief()));
            }
            Verdict::NewerVersion | Verdict::Changed => {
                let why = if verdict(pkg, &d, &p) == Verdict::NewerVersion {
                    format!("上游版本 {}", d.version)
                } else {
                    "上游文件已变化（版本号未改）".to_string()
                };
                added += 1;
                plan.n_update += 1;
                plan.n_program_writes += pkg.programs.len();
                plan.changes.push(PkgChange {
                    kind: Kind::Update,
                    id: pkg.id.clone(),
                    name: pkg.name.clone(),
                    local_version: pkg.version.clone(),
                    remote_version: why,
                    programs: programs_of(pkg),
                });
            }
        }
    }

    if added > 0 {
        // 与 diff 的排序口径保持一致：可更新排最前
        plan.changes.sort_by_key(|c| match c.kind {
            Kind::Update => 0,
            Kind::New => 1,
            Kind::LocalOnly => 2,
            Kind::LocalNewer => 3,
            Kind::Same => 4,
        });
    }
    (added, baselines, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg_with(ps: serde_json::Value, extra_probe: Option<&str>) -> Package {
        let mut extra = crate::model::Extra::new();
        extra.insert("package_source".to_string(), ps);
        if let Some(fp) = extra_probe {
            extra.insert(
                "direct_probe".to_string(),
                json!({ "fp": fp, "at": "2026-12-21T18:00:00+08:00" }),
            );
        }
        Package {
            id: "geek".into(),
            name: "Geek Uninstaller".into(),
            version: "1.6.1.201".into(),
            extra,
            ..Default::default()
        }
    }

    fn ps_direct(url: &str, ver: &str) -> serde_json::Value {
        json!({ "type": "direct", "url": url, "version": ver })
    }

    fn probe_of(etag: &str) -> Probe {
        Probe {
            etag: etag.into(),
            last_modified: String::new(),
            len: 4866336,
        }
    }

    #[test]
    fn source_of_reads_direct_only() {
        let p = pkg_with(
            ps_direct("https://geekuninstaller.com/geek.zip", "1.6.1.201"),
            None,
        );
        let d = source_of(&p).expect("应识别为直链");
        assert_eq!(d.url, "https://geekuninstaller.com/geek.zip");
        assert_eq!(d.version, "1.6.1.201");
        assert!(d.is_valid());

        // github 来源不该被当成直链
        let g = pkg_with(json!({ "type": "github", "repo": "a/b" }), None);
        assert!(source_of(&g).is_none());

        // 直链为空 / 非 http 一律不认
        let bad = pkg_with(json!({ "type": "direct", "url": "ftp://x" }), None);
        assert!(source_of(&bad).is_none());
    }

    #[test]
    fn fingerprint_prefers_len_then_etag_then_lm() {
        // v1.60：大小优先——即使 ETag 天天变，尺寸不变就当没更新
        assert_eq!(probe_of("\"abc\"").fingerprint(), "len:4866336");
        let lm = Probe {
            etag: String::new(),
            last_modified: "Mon, 21 Dec 2026 10:00:00 GMT".into(),
            len: 123,
        };
        assert_eq!(lm.fingerprint(), "len:123");
        // 没有长度才退化到 ETag / Last-Modified
        let etag_only = Probe {
            etag: "\"z\"".into(),
            last_modified: String::new(),
            len: 0,
        };
        assert_eq!(etag_only.fingerprint(), "etag:\"z\"");
        let lm_only = Probe {
            etag: String::new(),
            last_modified: "Tue, 22 Dec 2026 09:00:00 GMT".into(),
            len: 0,
        };
        assert_eq!(lm_only.fingerprint(), "lm:Tue, 22 Dec 2026 09:00:00 GMT");
        let empty = Probe::default();
        assert!(empty.fingerprint().is_empty());
    }

    #[test]
    fn size_change_is_the_only_trigger() {
        let d = Direct {
            url: "https://e.com/a.zip".into(),
            version: String::new(),
        };
        let mut p = pkg_with(ps_direct(&d.url, ""), Some("len:4866336"));
        // 大小没变 → Same（哪怕 ETag 变了也别提示）
        let same_len_other_etag = Probe {
            etag: "\"new\"".into(),
            last_modified: "Mon, 01 Jan 2027 00:00:00 GMT".into(),
            len: 4866336,
        };
        assert_eq!(verdict(&p, &d, &same_len_other_etag), Verdict::Same);
        // 大小变了 → Changed
        let bigger = Probe {
            etag: "\"new\"".into(),
            last_modified: String::new(),
            len: 4900000,
        };
        assert_eq!(verdict(&p, &d, &bigger), Verdict::Changed);
        // 旧版的 etag 基线不与新口径混比：只重记基线，不报更新
        p = pkg_with(ps_direct(&d.url, ""), Some("etag:\"old\""));
        assert_eq!(verdict(&p, &d, &bigger), Verdict::Unknown);
    }

    #[test]
    fn verdict_covers_all_four_cases() {
        let d = Direct {
            url: "https://e.com/a.zip".into(),
            version: "2.0.0".into(),
        };
        // 版本更高 → NewerVersion（即便指纹一样）
        let p1 = pkg_with(ps_direct(&d.url, "2.0.0"), Some("len:4866336"));
        assert_eq!(verdict(&p1, &d, &probe_of("\"a\"")), Verdict::NewerVersion);

        // 版本相同、大小变了 → Changed
        let d2 = Direct {
            version: "1.6.1.201".into(),
            ..d.clone()
        };
        let p2 = pkg_with(ps_direct(&d2.url, &d2.version), Some("len:4866336"));
        let grown = Probe {
            len: 5000000,
            ..Probe::default()
        };
        assert_eq!(verdict(&p2, &d2, &grown), Verdict::Changed);

        // 版本相同、大小相同 → Same
        let p3 = pkg_with(ps_direct(&d2.url, &d2.version), Some("len:4866336"));
        assert_eq!(verdict(&p3, &d2, &probe_of("\"b\"")), Verdict::Same);

        // 没有基线 → Unknown（第一次只记基线）
        let p4 = pkg_with(ps_direct(&d2.url, &d2.version), None);
        assert_eq!(verdict(&p4, &d2, &probe_of("\"b\"")), Verdict::Unknown);

        // 服务器不给标识、版本也没变 → Unknown
        let blank = Probe::default();
        assert_eq!(verdict(&p3, &d2, &blank), Verdict::Unknown);
    }

    #[test]
    fn augment_skips_packages_already_in_plan() {
        let mut local = Catalog::empty_with_categories();
        let mut p = pkg_with(ps_direct("https://e.com/a.zip", "1.6.1.201"), None);
        p.programs.push(crate::model::Program {
            id: "geek".into(),
            name: "Geek".into(),
            exe: "geek.exe".into(),
            default: true,
            run_as_admin: false,
            extra: Default::default(),
        });
        local.packages.push(p);

        // 计划里已有同 id（订阅源覆盖到了）→ 直链分支不该再加一条
        let mut plan = Plan {
            changes: vec![PkgChange {
                kind: Kind::Update,
                id: "geek".into(),
                name: "Geek".into(),
                local_version: "1.0".into(),
                remote_version: "2.0".into(),
                programs: Vec::new(),
            }],
            n_update: 1,
            ..Default::default()
        };
        let (added, _, _) = augment(&mut plan, &local, 1);
        assert_eq!(added, 0);
        assert_eq!(plan.changes.len(), 1);
    }
}
