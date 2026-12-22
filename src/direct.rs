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

/// 一次探测拿到的上游特征
///
/// v1.61：从"只看大小"升级为多因子。字段按**判据强度**排列，`fingerprint` 会把
/// 能拿到的都拼进去，`verdict` 从强到弱依次判定：
/// 版本号（重定向目标 / 附件名）→ 内容采样哈希 → 文件大小 → ETag / Last-Modified 兜底。
#[derive(Debug, Clone, Default)]
pub struct Probe {
    pub etag: String,
    pub last_modified: String,
    pub len: u64,
    /// v1.61：上游自己声明的版本号。来源是重定向后的地址或 `Content-Disposition`
    /// 里的文件名（`LANDrop-2.2.1-win.zip` → `2.2.1`）；都没有就空。
    pub version: String,
    /// v1.61：文件前 64 KB 的 SHA-256（hex 前 16 位）。拿不到 Range 时为空。
    pub head: String,
    /// v1.61：文件末 64 KB 的 SHA-256（hex 前 16 位）。zip 的中央目录在这里，
    /// 改了内容几乎必变；服务器不支持 Range 时为空。
    pub tail: String,
    /// v1.61：条件请求回了 `304 Not Modified`——上游明确说"你没变"，最强的"没更新"信号
    pub fresh: bool,
}

impl Probe {
    /// 指纹串：把能拿到的判据都拼进去，格式 `v2:len:<长度>:h:<首段>:t:<尾段>`。
    ///
    /// 为什么不再只写大小：大小相同但内容换了（重编译后字节数恰好一致）是真实存在的情形，
    /// 而 zip 的中央目录在文件尾部、PE 头在首部，这两段一变哈希必变，比大小敏感得多。
    /// 拿不到采样（服务器不给 Range）时那一段写 `-`，退化成"大小 + 另一半"。
    ///
    /// 大小完全没有（服务器连 Content-Length 都不给）才退到 ETag / Last-Modified。
    pub fn fingerprint(&self) -> String {
        if self.len > 0 {
            let h = if self.head.is_empty() {
                "-"
            } else {
                &self.head
            };
            let t = if self.tail.is_empty() {
                "-"
            } else {
                &self.tail
            };
            return format!("v2:len:{}:h:{h}:t:{t}", self.len);
        }
        let etag = self.etag.trim();
        if !etag.is_empty() {
            return format!("v2:etag:{etag}");
        }
        let lm = self.last_modified.trim();
        if !lm.is_empty() {
            return format!("v2:lm:{lm}");
        }
        String::new()
    }

    /// v1.61：新旧指纹能不能直接比。老清单里的 `len:` / `etag:` / `lm:`（v1.59 及以前）
    /// 只有大小、没有采样哈希，与新口径不可比——一律当"没有基线"，
    /// 只重记一次，不误报更新。
    pub fn comparable_fp(fp: &str) -> bool {
        fp.starts_with("v2:")
    }

    /// v1.61：本次探测与基线相比，有没有**确凿**的差异。
    ///
    /// 只比两边都拿得到的判据：长度不同必然变了；长度相同而首/尾哈希不同也变了。
    /// 某一段缺失（服务器这次不给 Range）就当"没证据"，宁可不报也不误报——
    /// 误报会让用户白白重下一次几十 MB 的包。
    pub fn differs(&self, base: &Probe) -> bool {
        if base.len > 0 && self.len > 0 && base.len != self.len {
            return true;
        }
        let h = !base.head.is_empty() && !self.head.is_empty() && base.head != self.head;
        let t = !base.tail.is_empty() && !self.tail.is_empty() && base.tail != self.tail;
        h || t
    }

    /// 给人看的短描述（状态栏 / 日志用）
    pub fn brief(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.version.is_empty() {
            parts.push(format!("上游 v{}", self.version));
        }
        if self.len > 0 {
            parts.push(format!("{:.2} MB", self.len as f64 / 1_048_576.0));
        }
        if !self.head.is_empty() || !self.tail.is_empty() {
            parts.push(format!(
                "采样 {}{}",
                if self.head.is_empty() { "-" } else { "首" },
                if self.tail.is_empty() { "-" } else { "尾" }
            ));
        }
        if self.fresh {
            parts.push("未修改（304）".to_string());
        }
        if !self.etag.is_empty() {
            parts.push(format!("ETag {}", self.etag));
        }
        if !self.last_modified.is_empty() {
            parts.push(self.last_modified.clone());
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

/// v1.61：采样窗口——首段与尾段各读 64 KB。
///
/// 为什么偏偏是首尾：zip 的中央目录（含每个条目的 CRC32 与长度）落在文件尾部，
/// PE 的 DOS/NT 头与节表落在首部，两段任一处内容变化都会改哈希，而整包往往几十 MB。
const SAMPLE: usize = 64 * 1024;

/// 取 SHA-256 的 hex 前 16 位当指纹（够撞不上，也够短到能塞进清单）
fn short_hash(bytes: &[u8]) -> String {
    let mut h = crate::hash::hex(&crate::hash::sha256(bytes));
    h.truncate(16);
    h
}

/// 从一段文本里挑版本号：`LANDrop-2.2.1-win.zip` → `2.2.1`。
///
/// 只认"至少两段、每段 ≤3 位纯数字"的形态，取最后一个——这样
/// `app-2.2.1-win-x64.zip`、`/download/v1.9.4/x.zip` 都能挑对，`x64` 这种不算。
fn pick_version(text: &str) -> String {
    let mut found = String::new();
    for token in text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
        .flat_map(|t| t.split(['_']))
    {
        let t = token.trim_start_matches('v');
        if !t.contains('.') {
            continue;
        }
        let seg: Vec<&str> = t.split('.').collect();
        if seg.len() >= 2
            && seg
                .iter()
                .all(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
            && seg[0].len() <= 3
        {
            found = t.to_string();
        }
    }
    found
}

/// 只读响应头，不落地：直链动辄几 MB，检查更新阶段不该把整包拖下来。
///
/// v1.61：从"只看大小"升级为多因子探测，顺序是
/// ① 版本号（重定向目标 / `Content-Disposition`）→ ② `ETag` 条件请求（304 = 没变）
/// → ③ 首尾各 64 KB 采样哈希 → ④ 文件大小。前三步失败才落到大小与 `Last-Modified`。
pub fn probe(url: &str, timeout_ms: u32) -> Result<Probe, String> {
    probe_with(url, timeout_ms, None)
}

/// 同 [`probe`]，但可以带上一次的结果做**条件请求**：服务器回 304 就直接判"没变"，
/// 连采样都省了。`base` 为 `None` 就是首次探测（只建立基线）。
pub fn probe_with(url: &str, timeout_ms: u32, base: Option<&Probe>) -> Result<Probe, String> {
    // ETag 只用于**证明没变**（304），不用于证明变了——CDN 的 ETag 常带时间戳，
    // 回源就翻新，拿它判"变了"会天天误报。
    let inm = base.map(|b| b.etag.clone()).unwrap_or_default();
    let ims = base.map(|b| b.last_modified.clone()).unwrap_or_default();
    let mut hdrs: Vec<(&str, &str)> = vec![("Accept", "*/*")];
    if !inm.is_empty() {
        hdrs.push(("If-None-Match", &inm));
    }
    if !ims.is_empty() {
        hdrs.push(("If-Modified-Since", &ims));
    }

    let mut p = match crate::net::head(url, &hdrs, timeout_ms) {
        Ok(r) => {
            // 304：上游明确说"没改过"，这是最强、最省的一条结论
            if r.status == 304 {
                let mut keep = base.cloned().unwrap_or_default();
                keep.fresh = true;
                return Ok(keep);
            }
            if !(200..300).contains(&r.status) {
                return Err(format!("直链返回 HTTP {}（{}）", r.status, host_of(url)));
            }
            let mut q = Probe {
                etag: r.header("ETag").unwrap_or_default(),
                last_modified: r.header("Last-Modified").unwrap_or_default(),
                len: r
                    .header("Content-Length")
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(0),
                ..Probe::default()
            };
            q.version = version_of(&r, url);
            q
        }
        // HEAD 被网关拒（405 / 501 常见）不算失败，接着试 Range
        Err(e) => {
            crate::log::info(format!("直链 HEAD 失败（{e}），改用 Range 探测"));
            Probe::default()
        }
    };

    // 头里没给长度（或 HEAD 整个失败）：`Range: bytes=0-0` 只传 1 字节换总长
    if p.len == 0 {
        let (st, hs, _) = crate::net::get_prefix(
            url,
            &[("Accept", "*/*"), ("Range", "bytes=0-0")],
            1,
            timeout_ms,
        )?;
        if !(200..300).contains(&st) {
            return Err(format!("直链返回 HTTP {}（{}）", st, host_of(url)));
        }
        let r = crate::net::Response {
            status: st,
            headers: hs,
            body: Vec::new(),
        };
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
        if p.version.is_empty() {
            p.version = version_of(&r, url);
        }
    }

    // 首尾采样：长度未知就没法定位尾部，直接算了（退化成只靠大小）
    if p.len > 0 {
        let (head, tail) = sample_ends(url, p.len, timeout_ms);
        p.head = head;
        p.tail = tail;
    }
    Ok(p)
}

/// 从响应头里挖版本号：优先重定向目标（`/latest.zip` → `/x-2.2.1.zip`），
/// 其次 `Content-Disposition` 里的文件名。都没有就空。
fn version_of(r: &crate::net::Response, url: &str) -> String {
    let mut v = String::new();
    if let Some(u) = r.header("X-UDT-Final-Url") {
        v = pick_version(&u);
    }
    if v.is_empty()
        && let Some(cd) = r.header("Content-Disposition")
    {
        // attachment; filename="LANDrop-2.2.1-win.zip"; filename*=UTF-8''...
        let name = cd
            .split("filename=")
            .nth(1)
            .map(|x| x.trim_start_matches('*').trim_matches('"').to_string())
            .unwrap_or_default();
        v = pick_version(&name);
    }
    if v.is_empty() {
        v = pick_version(url);
    }
    v
}

/// 读文件首段与尾段各 64 KB 算哈希。拿不到就说拿不到，绝不因为"服务器不给 Range"
/// 就把整包拖下来——`net::get_prefix` 读满窗口就断，最多浪费一个 64 KB 读块。
fn sample_ends(url: &str, len: u64, timeout_ms: u32) -> (String, String) {
    // 小文件一次读完，首尾就是同一个哈希（精确到整包内容，比采样还准）
    if len as usize <= SAMPLE * 2 {
        let limit = (len as usize).clamp(1, SAMPLE * 2);
        if let Ok((st, _hs, buf)) =
            crate::net::get_prefix(url, &[("Accept", "*/*")], limit, timeout_ms)
            && (200..300).contains(&st)
            && !buf.is_empty()
        {
            let h = short_hash(&buf);
            return (h.clone(), h);
        }
        return (String::new(), String::new());
    }

    let mut head = String::new();
    if let Ok((st, _hs, buf)) = crate::net::get_prefix(
        url,
        &[
            ("Accept", "*/*"),
            ("Range", &format!("bytes=0-{}", SAMPLE - 1)),
        ],
        SAMPLE,
        timeout_ms,
    ) && (200..300).contains(&st)
        && !buf.is_empty()
    {
        // 200 也认：那样读到的同样是文件开头
        head = short_hash(&buf);
    }

    let mut tail = String::new();
    if let Ok((st, _hs, buf)) = crate::net::get_prefix(
        url,
        &[("Accept", "*/*"), ("Range", &format!("bytes=-{SAMPLE}"))],
        SAMPLE,
        timeout_ms,
    ) && st == 206
        && !buf.is_empty()
    {
        // 只认 206：服务器忽略 Range 回 200 时，读到的会是开头而不是结尾，
        // 拿它当尾段哈希会得出错误指纹
        tail = short_hash(&buf);
    }
    (head, tail)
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

/// v1.61：把整份基线读回来（条件请求要用 ETag / Last-Modified，判定要用首尾哈希）。
///
/// 老清单只有 `fp/etag/last_modified/len` 四项，缺的字段按空处理——`comparable`
/// 会认出这是旧格式，不拿它做对比。
pub fn saved_probe(pkg: &Package) -> Option<Probe> {
    let v = pkg.extra.get("direct_probe")?;
    let p = Probe {
        etag: v
            .get("etag")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        last_modified: v
            .get("last_modified")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        len: v.get("len").and_then(|x| x.as_u64()).unwrap_or(0),
        head: v
            .get("head")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        tail: v
            .get("tail")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        version: v
            .get("version")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        fresh: false,
    };
    // 旧格式（只有 fp 没有 head/tail）也算"有基线"，由 comparable 决定能不能比
    if p.len == 0 && p.etag.is_empty() && p.last_modified.is_empty() {
        return None;
    }
    Some(p)
}

/// 把探测结果转成要写进清单的 JSON（`extra.direct_probe`）
pub fn probe_json(p: &Probe) -> serde_json::Value {
    json!({
        "fp": p.fingerprint(),
        "etag": p.etag,
        "last_modified": p.last_modified,
        "len": p.len,
        "version": p.version,
        "head": p.head,
        "tail": p.tail,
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

/// 判断一个直链包要不要提示更新（v1.61 多因子）。
///
/// 判定顺序，从强到弱：
/// 1. `package_source.version` 高于本地版本 → 有新版（用户维护的那份最权威）；
/// 2. 探测回 304 → 上游明确说没改，直接 `Same`；
/// 3. 上游地址/附件名里的版本号比记录的新 → 有新版；
/// 4. 内容采样哈希（首尾各 64 KB）与记录不同 → `Changed`；
/// 5. 采样拿不到才退到文件大小；
/// 6. 都没有 → `Unknown`（只记基线，不打扰用户）。
pub fn verdict(pkg: &Package, d: &Direct, p: &Probe) -> Verdict {
    let newer = !d.version.is_empty() && cmp_version(&d.version, &pkg.version) == Ordering::Greater;
    if newer {
        return Verdict::NewerVersion;
    }
    // `304 Not Modified`：最省钱也最硬的"没更新"
    if p.fresh {
        return Verdict::Same;
    }
    // 上游自己带版本号（重定向目标 / 附件名）且比记录的新
    if !p.version.is_empty() && cmp_version(&p.version, &d.version) == Ordering::Greater {
        return Verdict::NewerVersion;
    }

    let now = p.fingerprint();
    if now.is_empty() {
        return Verdict::Unknown;
    }
    let Some(old_fp) = saved_fp(pkg) else {
        // 没有基线时不算"变化"：第一次检查只是把指纹记下来，否则每个新加的直链包
        // 第一次检查都会误报一次"可更新"
        return Verdict::Unknown;
    };
    // v1.60 及更早写的是 `len:` / `etag:` / `lm:`，与新口径不可比——当它没有基线处理，
    // 只重记一次，免得升级后每个直链包报一次假更新
    if !Probe::comparable_fp(&old_fp) {
        return Verdict::Unknown;
    }
    match saved_probe(pkg) {
        Some(base) if base.differs(p) => Verdict::Changed,
        // 基线能读出来、但两边都没拿到可比字段（例如服务器连长度都不给）：
        // 说"没变"是猜测，说"变了"是误报，老实返回 Unknown
        Some(_) => Verdict::Same,
        None => Verdict::Unknown,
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

/// 往计划里补一条"可更新"，并撤掉 diff 先前给同一个包下的条目。
///
/// 同一个包不能既"仅本地"又"可更新"：源里没有它时 diff 会给一条 `LocalOnly`，
/// 直链探测出更新后必须把它顶掉，计数也同步扣回，否则摘要两栏会重复统计。
fn push_update(plan: &mut Plan, pkg: &Package, why: String) {
    if let Some(pos) = plan.changes.iter().position(|c| c.id == pkg.id) {
        let old = plan.changes.remove(pos);
        match old.kind {
            Kind::LocalOnly => {
                plan.n_local_only = plan.n_local_only.saturating_sub(1);
                plan.n_program_keeps = plan.n_program_keeps.saturating_sub(old.programs.len());
            }
            Kind::Same => plan.n_same = plan.n_same.saturating_sub(1),
            Kind::LocalNewer => plan.n_local_newer = plan.n_local_newer.saturating_sub(1),
            _ => {}
        }
    }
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
        // 订阅源里已经有这个包的"可更新/可新增"条目 → 以源为准，不重复。
        // 注意 `Kind::LocalOnly` 不能算"已有"：源里没有的本地包 diff 也会给它一条
        // "仅本地"，若在这里就 continue，用户从第三方地址加的包在源可用时
        // 永远轮不到直链探测，更新就再也不会被发现了（v1.61 修）。
        if plan
            .changes
            .iter()
            .any(|c| c.id == pkg.id && matches!(c.kind, Kind::Update | Kind::New))
        {
            continue;
        }
        // 带上次基线做条件请求：能 304 就一个请求收工，省掉采样
        let base = saved_probe(pkg);
        let p = match probe_with(&d.url, timeout_ms, base.as_ref()) {
            Ok(p) => p,
            Err(e) => {
                crate::log::warn(format!("直链探测「{}」失败：{e}", pkg.name));
                skipped += 1;
                continue;
            }
        };
        match verdict(pkg, &d, &p) {
            Verdict::Same => {
                // 304 说明基线仍然有效，顺手刷新一次时间戳，方便用户看到"刚查过"
                if p.fresh {
                    baselines.push((pkg.id.clone(), probe_json(&p)));
                }
            }
            Verdict::Unknown => {
                // 第一次见这个包，或服务器不给标识：只记基线，不提示
                baselines.push((pkg.id.clone(), probe_json(&p)));
                crate::log::info(format!("直链「{}」记录上游基线：{}", pkg.name, p.brief()));
            }
            Verdict::NewerVersion | Verdict::Changed => {
                let why = if verdict(pkg, &d, &p) == Verdict::NewerVersion {
                    if !p.version.is_empty()
                        && cmp_version(&p.version, &d.version) == Ordering::Greater
                    {
                        format!("上游新版本 {}", p.version)
                    } else {
                        format!("上游版本 {}", d.version)
                    }
                } else if p.len > 0 && p.len != base.as_ref().map(|b| b.len).unwrap_or(0) {
                    format!("上游文件已更换（{}）", p.brief())
                } else {
                    "上游文件已变化（内容采样不同、版本号未改）".to_string()
                };
                added += 1;
                push_update(plan, pkg, why);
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

    /// v1.61：按新口径写基线（完整字段，不是裸 fp 串）
    fn pkg_with_base(ps: serde_json::Value, base: Option<&Probe>) -> Package {
        let mut extra = crate::model::Extra::new();
        extra.insert("package_source".to_string(), ps);
        if let Some(b) = base {
            extra.insert("direct_probe".to_string(), probe_json(b));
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

    /// 一份"上次探测"的基线：4,866,336 字节，带首尾采样
    fn base_of() -> Probe {
        Probe {
            etag: "\"v1\"".into(),
            last_modified: String::new(),
            len: 4866336,
            head: "aaaaaaaaaaaaaaaa".into(),
            tail: "bbbbbbbbbbbbbbbb".into(),
            version: String::new(),
            fresh: false,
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
    fn fingerprint_carries_length_and_both_samples() {
        // 长度 + 首尾采样都进指纹
        assert_eq!(
            base_of().fingerprint(),
            "v2:len:4866336:h:aaaaaaaaaaaaaaaa:t:bbbbbbbbbbbbbbbb"
        );
        // 拿不到采样时那两段写 `-`，仍然只有长度可依
        let no_sample = Probe {
            len: 123,
            ..Probe::default()
        };
        assert_eq!(no_sample.fingerprint(), "v2:len:123:h:-:t:-");
        // 连长度都没有才退到 ETag / Last-Modified
        let etag_only = Probe {
            etag: "\"z\"".into(),
            ..Probe::default()
        };
        assert_eq!(etag_only.fingerprint(), "v2:etag:\"z\"");
        let lm_only = Probe {
            last_modified: "Tue, 22 Dec 2026 09:00:00 GMT".into(),
            ..Probe::default()
        };
        assert_eq!(lm_only.fingerprint(), "v2:lm:Tue, 22 Dec 2026 09:00:00 GMT");
        assert!(Probe::default().fingerprint().is_empty());

        // 旧格式基线不进比较口径
        assert!(!Probe::comparable_fp("len:4866336"));
        assert!(!Probe::comparable_fp("etag:\"old\""));
        assert!(Probe::comparable_fp("v2:len:1:h:-:t:-"));
    }

    #[test]
    fn same_size_different_content_still_counts_as_changed() {
        let d = Direct {
            url: "https://e.com/a.zip".into(),
            version: String::new(),
        };
        let p = pkg_with_base(ps_direct(&d.url, ""), Some(&base_of()));

        // 大小一模一样、尾部哈希变了（重编译后字节数恰好相同）→ 也要报出来
        let recompiled = Probe {
            tail: "cccccccccccccccc".into(),
            ..base_of()
        };
        assert_eq!(verdict(&p, &d, &recompiled), Verdict::Changed);

        // 大小一样、首尾都一样 → Same
        assert_eq!(verdict(&p, &d, &base_of()), Verdict::Same);

        // 服务器这次没给采样，只回了同样的长度 → 没证据，不误报
        let len_only = Probe {
            len: 4866336,
            ..Probe::default()
        };
        assert_eq!(verdict(&p, &d, &len_only), Verdict::Same);

        // 长度变了 → Changed
        let grown = Probe {
            len: 5000000,
            ..base_of()
        };
        assert_eq!(verdict(&p, &d, &grown), Verdict::Changed);
    }

    #[test]
    fn verdict_covers_all_cases() {
        let d = Direct {
            url: "https://e.com/a.zip".into(),
            version: "2.0.0".into(),
        };
        // ① 手工维护的版本更高 → NewerVersion（哪怕指纹一样）
        let p1 = pkg_with_base(ps_direct(&d.url, "2.0.0"), Some(&base_of()));
        assert_eq!(verdict(&p1, &d, &base_of()), Verdict::NewerVersion);

        // ② 上游自带版本号更高（如重定向到 x-2.1.0.zip）→ 也报 NewerVersion
        let d_old = Direct {
            version: "1.6.1.201".into(),
            ..d.clone()
        };
        let p2 = pkg_with_base(ps_direct(&d_old.url, &d_old.version), Some(&base_of()));
        let upstream_newer = Probe {
            version: "2.1.0".into(),
            ..base_of()
        };
        assert_eq!(verdict(&p2, &d_old, &upstream_newer), Verdict::NewerVersion);

        // ③ 条件请求回 304 → 一律 Same，连采样都不用看
        let p3 = pkg_with_base(ps_direct(&d_old.url, &d_old.version), Some(&base_of()));
        let not_modified = Probe {
            fresh: true,
            ..base_of()
        };
        assert_eq!(verdict(&p3, &d_old, &not_modified), Verdict::Same);

        // ④ 没有基线 → Unknown（第一次只记基线，不打扰用户）
        let p4 = pkg_with_base(ps_direct(&d_old.url, &d_old.version), None);
        assert_eq!(verdict(&p4, &d_old, &base_of()), Verdict::Unknown);

        // ⑤ v1.60 的旧基线（只有大小）不可比 → Unknown，只重记一次
        let p5 = pkg_with(ps_direct(&d_old.url, &d_old.version), Some("len:4866336"));
        assert_eq!(verdict(&p5, &d_old, &base_of()), Verdict::Unknown);

        // ⑥ 服务器什么都不给 → Unknown
        let blank = Probe::default();
        assert_eq!(verdict(&p3, &d_old, &blank), Verdict::Unknown);
    }

    #[test]
    fn pick_version_reads_filenames_and_redirect_targets() {
        assert_eq!(pick_version("LANDrop-2.2.1-win.zip"), "2.2.1");
        assert_eq!(pick_version("/download/v1.9.4/Arke.zip"), "1.9.4");
        // 末段不是数字（x64）时停下来，只取数字段
        assert_eq!(pick_version("app-3.1.0-win-x64.zip"), "3.1.0");
        // 没有版本号就返回空，别把 "x64" 当版本
        assert_eq!(pick_version("LANDrop-latest-win.zip"), "");
    }

    #[test]
    fn direct_update_supersedes_local_only_entry() {
        let mut pkg = pkg_with(ps_direct("https://e.com/a.zip", "1.6.1.201"), None);
        pkg.programs.push(crate::model::Program {
            id: "geek".into(),
            name: "Geek".into(),
            exe: "geek.exe".into(),
            default: true,
            run_as_admin: false,
            extra: Default::default(),
        });
        // diff 先给了一条"仅本地"（源里没有这个包时的常态）
        let mut plan = Plan {
            changes: vec![PkgChange {
                kind: Kind::LocalOnly,
                id: "geek".into(),
                name: "Geek".into(),
                local_version: "1.6.1.201".into(),
                remote_version: String::new(),
                programs: vec![ProgChange {
                    name: "Geek".into(),
                    exe: "geek.exe".into(),
                    action: ProgAction::KeepForeign,
                    source: "direct".into(),
                }],
            }],
            n_local_only: 1,
            n_program_keeps: 1,
            ..Default::default()
        };
        push_update(&mut plan, &pkg, "上游文件已更换".into());
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0].kind, Kind::Update);
        assert_eq!(plan.n_update, 1);
        // "仅本地"那栏的计数必须扣干净，不然摘要会重复统计
        assert_eq!(plan.n_local_only, 0);
        assert_eq!(plan.n_program_keeps, 0);
        assert_eq!(plan.n_program_writes, 1);
        assert_eq!(
            plan.summary(),
            "可更新 1 / 可新增 0 / 已最新 0 / 仅本地 0（涉及 1 个程序，保留 0 个）"
        );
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
