//! 上游资产获取（M3 T4）：GitHub Releases API → 资产匹配 → 下载 → 解压/定位目标 exe。
//!
//! 只做"拿到文件"，不碰 apps/ 目录；替换事务在 `install.rs`。
//! 源里给了 `repo` + `asset_include/exclude` 时走 API 查最新 release（FR-13.7 的回落路径）；
//! 默认源只有 repo，所以这条路径是主路径，一次 API 请求即可拿到版本与资产清单。

use crate::net::{self, Halt, Stop};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// v1.42：暂停时各层之间约定的哨兵文案。
///
/// 下载失败与"被用户暂停"在 UI 上要分开处理：前者清分片、销记录，后者**必须原样保留**
/// 才能续上。各层都用同一句字面量传，避免多造一层错误类型。
pub const PAUSED: &str = "下载已暂停";

/// v1.42：下载的结果——正常下完，或在中途被暂停（分片留着，`Range` 接着写）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Downloaded {
    Done(u64),
    Paused(u64),
}

/// GitHub API 基址。测试可用 `UDT_GITHUB_API` 指向本地 mock，避免打真实限流。
pub fn api_base() -> String {
    std::env::var("UDT_GITHUB_API")
        .ok()
        .map(|s| s.trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://api.github.com".to_string())
}

#[derive(Debug, Clone)]
pub struct Asset {
    pub name: String,
    /// 浏览器直链（github.com/…/releases/download/…），302 到 objects.githubusercontent.com
    pub url: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct Release {
    pub tag: String,
    /// tag 去掉前缀 v 之后的版本号
    pub version: String,
    pub page: String,
    /// release 正文（Markdown 原文），一键导入用来提炼简介
    pub body: String,
    pub assets: Vec<Asset>,
}

/// v1.43：仓库的公开热度（详情页那枚 ★）。目前只用 star，留着结构方便以后加 fork。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepoStat {
    pub stars: u64,
}

/// 查仓库本身的元信息（`GET /repos/{owner}/{name}`），取 `stargazers_count`。
///
/// 与 [`latest`] 走同一个 API 与同一套鉴权：匿名 60 次/小时，所以调用方必须缓存，
/// 别在每次重绘时都来一发。404 说明仓库改名 / 转私有 / 已删。
pub fn repo_stat(repo: &str, token: Option<&str>, timeout_ms: u32) -> Result<RepoStat, String> {
    let repo = repo.trim();
    if repo.split('/').count() != 2 {
        return Err(format!("仓库名格式应为 owner/name，实际是「{repo}」"));
    }
    let url = format!("{}/repos/{repo}", api_base());
    let mut headers: Vec<(&str, &str)> = vec![
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];
    let auth;
    if let Some(t) = token {
        auth = format!("Bearer {t}");
        headers.push(("Authorization", &auth));
    }
    let resp = get_api_json(&url, &headers, timeout_ms, token.is_none())?;
    match resp.status {
        200 => parse_repo_stat(&resp.body, repo),
        404 => Err(format!("{repo} 查不到（改名 / 转私有 / 已删除）")),
        403 => Err(format!("{repo} 查询被拒（HTTP 403，多为 API 限流）")),
        s => Err(format!("{repo} 查询失败：HTTP {s}")),
    }
}

fn parse_repo_stat(body: &[u8], repo: &str) -> Result<RepoStat, String> {
    let v: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("{repo} 仓库信息解析失败：{e}"))?;
    let stars = v
        .get("stargazers_count")
        .and_then(|x| x.as_u64())
        .ok_or_else(|| format!("{repo} 的仓库信息里没有 stargazers_count"))?;
    Ok(RepoStat { stars })
}

/// 查最新正式 release（不含 prerelease / draft）
pub fn latest(repo: &str, token: Option<&str>, timeout_ms: u32) -> Result<Release, String> {
    let repo = repo.trim();
    if repo.split('/').count() != 2 {
        return Err(format!("仓库名格式应为 owner/name，实际是「{repo}」"));
    }
    let url = format!("{}/repos/{repo}/releases/latest", api_base());
    let mut headers: Vec<(&str, &str)> = vec![
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];
    let auth;
    if let Some(t) = token {
        auth = format!("Bearer {t}");
        headers.push(("Authorization", &auth));
    }
    let resp = get_api_json(&url, &headers, timeout_ms, token.is_none())?;
    match resp.status {
        200 => parse_release(&resp.body, repo),
        404 => Err(format!("{repo} 没有发布 release（或仓库不存在/无权限）")),
        403 | 429 => Err(format!(
            "{repo} 查询被拒（HTTP {}，API 限流{}）",
            resp.status,
            rate_wait(&resp)
        )),
        s => Err(format!("{repo} 查询失败：HTTP {s}")),
    }
}

/// v1.67：查"最新版本号"的统一入口——先挑**不吃配额**的那条通道，另一条兜底。
///
/// - 配了 PAT：先 REST API（5000 次/小时够用，资产清单更完整），失败降级网页。
/// - 没配 PAT：先网页通道（零配额），失败再试一次 API。
///
/// 返回 `(版本, 通道)`，通道是 `"api"` / `"web"`，给诊断输出标明走的是哪条。
pub fn latest_tag_any(
    repo: &str,
    token: Option<&str>,
    timeout_ms: u32,
) -> Result<(String, &'static str), String> {
    if token.is_some() {
        match latest(repo, token, timeout_ms) {
            Ok(rel) => Ok((version_of(rel), "api")),
            Err(e) => latest_tag_web(repo, timeout_ms)
                .map(|t| (normalize_version(&t), "web"))
                .map_err(|e2| format!("{e}；网页通道也不行：{e2}")),
        }
    } else {
        match latest_tag_web(repo, timeout_ms) {
            Ok(t) => Ok((normalize_version(&t), "web")),
            Err(e) => latest(repo, token, timeout_ms)
                .map(|rel| (version_of(rel), "api"))
                .map_err(|e2| format!("{e}；API 也不行：{e2}")),
        }
    }
}

/// release 里用来比版本的串：tag 里没数字时退回 tag 本身。
fn version_of(rel: Release) -> String {
    if rel.version.is_empty() {
        rel.tag
    } else {
        rel.version
    }
}

/// 把 403/429 翻译成人话：究竟是**配额用完**，还是**请求太频繁被风控**。
///
/// GitHub 的 403 有两种来源，靠 `X-RateLimit-Remaining` 区分：
/// - 剩 0 → 真的把这小时额度用完了，只有等 `X-RateLimit-Reset`；
/// - 还剩很多 → 是 secondary rate limit（短时间并发太多），看 `Retry-After` 秒级重试即可。
///
/// 之前一律说"这一小时 60 次已用完"，而实测 remaining 还是 60，会把人带偏。
fn rate_wait(resp: &net::Response) -> String {
    let limit = resp
        .header("X-RateLimit-Limit")
        .unwrap_or_else(|| "60".to_string());
    let remaining = resp
        .header("X-RateLimit-Remaining")
        .and_then(|s| s.trim().parse::<u64>().ok());
    if let Some(r) = remaining
        && r > 0
    {
        let wait = resp
            .header("Retry-After")
            .and_then(|s| s.trim().parse::<u64>().ok());
        return match wait {
            Some(s) => {
                format!("：请求太频繁被临时拒绝（额度还剩 {r} 次），约 {s} 秒后再点一次检查")
            }
            None => format!("：请求太频繁被临时拒绝（额度还剩 {r} 次），稍后再试"),
        };
    }
    if let Some(wait) = resp
        .header("X-RateLimit-Reset")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|t| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            t.saturating_sub(now)
        })
        && wait > 0
    {
        return format!(
            "：这一小时 {limit} 次已用完，约 {} 分钟后恢复；配置 PAT 可提到 5000 次/小时",
            wait.div_ceil(60)
        );
    }
    format!("：每小时 {limit} 次已用完；配置 PAT 可提到 5000 次/小时")
}

/// v1.67：走 **github.com 网页** 取最新 release 的 tag——这条不吃 API 配额。
///
/// 匿名 REST API 只有 60 次/小时，一次软件库检查（12 个包）就能吃掉两成，
/// 点两下「重新检查」就见底，接着整面板全是「HTTP 403」。而
/// `https://github.com/{repo}/releases/latest` 会自动 302 到
/// `/releases/tag/<tag>`，重定向目标本身就是答案：**零 API 配额**，也够判断版本。
///
/// 只用于「查版本」这种轻量场景；真要用资产清单（下载 / 导入）仍走
/// [`latest`]，那边有 PAT 时配额足够。
pub fn latest_tag_web(repo: &str, timeout_ms: u32) -> Result<String, String> {
    let repo = repo.trim();
    if repo.split('/').count() != 2 {
        return Err(format!("仓库名格式应为 owner/name，实际是「{repo}」"));
    }
    let url = format!("https://github.com/{repo}/releases/latest");
    let headers: Vec<(&str, &str)> = vec![
        ("Accept", "text/html,application/xhtml+xml"),
        // 二次元：有的 CDN 对没有 Accept-Language 的请求给英文页，解析不影响，但保持一致更好
        ("Accept-Language", "en-US,en;q=0.9"),
    ];
    // v1.85：本机实测直连 github.com 是"能连上、收不到字节"，12 s 才超时；
    // 而镜像 fastgit.cc 1.8 s（gzip 后 0.8 s）就能把整页吐回来。
    // 所以这里改成"先镜像、后直连"，并且每路只给 6 秒预算，别让一个包占住 20 秒。
    let budget = timeout_ms.clamp(2_500, 6_000);
    let mut last = String::new();
    for cand in crate::ghchan::html_candidates(&url, &[]) {
        let host = crate::ghchan::host_of(&cand);
        match net::get_meta(&cand, &headers, budget) {
            Ok(r) if r.status == 200 => {
                // 直连时能拿到"落到哪个 tag 页"，那是最省事的答案；镜像不保留重定向信息，
                // 就退回正文解析（`<title>Release vX · owner/repo</title>` 或首条 `/releases/tag/`）
                let landed = r.header("X-UDT-Final-Url").unwrap_or_default();
                match tag_from_url(&landed).or_else(|| tag_from_body(&r.body)) {
                    Some(tag) => {
                        crate::ghchan::note(&cand, true);
                        crate::log::info(format!("ghchan: {repo} 网页通道命中 {host} → {tag}"));
                        return Ok(tag);
                    }
                    // 200 但不是 release 页（某些镜像对网页回自己的落地页）
                    None => {
                        crate::ghchan::note(&cand, false);
                        last = format!("{host} 返回的不是 release 页");
                    }
                }
            }
            Ok(r) if r.status == 404 => {
                crate::ghchan::note(&cand, true);
                return Err(format!("{repo} 没有发布 release（或仓库不存在/已转私有）"));
            }
            Ok(r) => {
                crate::ghchan::note(&cand, false);
                last = format!("{host} HTTP {}", r.status);
            }
            Err(e) => {
                crate::ghchan::note(&cand, false);
                last = format!("{host}：{e}");
            }
        }
    }
    Err(format!("{repo} 网页通道都不通（{last}）"))
}

/// v1.85：JSON 通道（`api.github.com`）的取数——匿名时挂镜像兜底。
///
/// 有 PAT 时**只走直连**：`Authorization` 一旦发到第三方代理就等于把凭据交出去。
/// 匿名时 API 镜像（`gh-proxy.com` 等）实测 0.6 s 且出口 IP 与直连不同，
/// 顺带还能绕开"这台机器的 60 次/小时用完"。
///
/// 返回 `Ok` 的只有三种状态：2xx、404、以及 403/429（限流也是明确答复，
/// 由调用方按 `X-RateLimit-*` 翻译成人话）。
fn get_api_json(
    url: &str,
    headers: &[(&str, &str)],
    timeout_ms: u32,
    allow_mirror: bool,
) -> Result<net::Response, String> {
    let budget = timeout_ms.clamp(2_500, 8_000);
    let mut last = String::new();
    let mut limited: Option<net::Response> = None;
    for cand in crate::ghchan::api_candidates(url, allow_mirror) {
        let host = crate::ghchan::host_of(&cand);
        match net::get_meta(&cand, headers, budget) {
            Ok(r) => match r.status {
                200..=299 | 404 => {
                    crate::ghchan::note(&cand, true);
                    crate::log::info(format!(
                        "ghchan: API 命中 {host} → HTTP {}（{} 字节）",
                        r.status,
                        r.body.len()
                    ));
                    return Ok(r);
                }
                403 | 429 => {
                    // 限流不算"这条路坏了"：换条出口 IP 也许还有额度
                    if limited.is_none() {
                        limited = Some(r);
                    }
                }
                s => {
                    crate::ghchan::note(&cand, false);
                    last = format!("{host} HTTP {s}");
                }
            },
            Err(e) => {
                crate::ghchan::note(&cand, false);
                last = format!("{host}：{e}");
            }
        }
    }
    if let Some(r) = limited {
        return Ok(r);
    }
    Err(format!("API 通道都不通（{last}）"))
}

/// 从 `…/releases/tag/<tag>` 里抠 tag（含 `%XX` 解码）。
fn tag_from_url(u: &str) -> Option<String> {
    const MARK: &str = "/releases/tag/";
    let i = u.find(MARK)?;
    let rest = &u[i + MARK.len()..];
    let tag = rest.split(['?', '#']).next().unwrap_or("").trim();
    let tag = pct_decode(tag);
    if tag.is_empty() || tag.contains('/') {
        None
    } else {
        Some(tag)
    }
}

/// 网页通道的兜底：`og:url` → 第一条像样的 `/releases/tag/<tag>` → `<title>Release …`。
///
/// v1.85 顺序调过：
/// - GitHub 的页面里有一条 JS 模板 `releases/tag/*name` 排在真实链接前面，先扫裸链接会拿到
///   `*name`（曾把 17 个包全判成这个）；
/// - `<title>` 里是 **release 名字**，不一定等于 tag（`Release 3000 v1.7.17` 的 tag 是 `v1.7.17`），
///   所以它只能兜底，且带空格的标题一律不认。
fn tag_from_body(body: &[u8]) -> Option<String> {
    let s = String::from_utf8_lossy(body);
    // 1) <meta property="og:url" content="/owner/repo/releases/tag/v1.2.3">
    for key in ["og:url\" content=\"", "og:url' content='"] {
        if let Some(i) = s.find(key) {
            let rest = &s[i + key.len()..];
            let end = rest.find(['"', '\'']).unwrap_or(rest.len());
            if let Some(tag) = tag_from_url(&rest[..end])
                && is_tag_like(&tag)
            {
                return Some(tag);
            }
        }
    }
    // 2) 第一条像样的 /releases/tag/<tag>
    const MARK: &str = "/releases/tag/";
    let mut at = 0usize;
    while let Some(rel) = s[at..].find(MARK) {
        let i = at + rel;
        let rest = &s[i + MARK.len()..];
        let end = rest
            .find(['"', '\'', '<', '>', ' ', '?', '#'])
            .unwrap_or(rest.len());
        let tag = pct_decode(&rest[..end]);
        if is_tag_like(&tag) {
            return Some(tag);
        }
        at = i + MARK.len();
    }
    // 3) <title>Release v1.2.3 · owner/repo · GitHub</title>
    if let Some(i) = s.find("<title>") {
        let i = i + "<title>".len();
        if let Some(len) = s[i..].find("</title>") {
            let title = s[i..i + len].trim();
            if let Some(t) = title.strip_prefix("Release ") {
                let t = t.split('·').next().unwrap_or("").trim();
                if is_tag_like(t) {
                    return Some(t.to_string());
                }
            }
        }
    }
    None
}

/// 像不像一个 tag：非空、不含路径分隔符与空白，且不是 `*name` / `{tag}` 这类模板占位符。
fn is_tag_like(t: &str) -> bool {
    let t = t.trim();
    !t.is_empty()
        && !t.contains('/')
        && !t.contains('*')
        && !t.contains('{')
        && !t.contains('}')
        && !t.contains('$')
        && !t.chars().any(char::is_whitespace)
        && !t.eq_ignore_ascii_case("tag")
}

/// `%E4%B8%AD` → 中文；非法的 `%` 原样留着。
fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hexv(b[i + 1]), hexv(b[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hexv(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn parse_release(body: &[u8], repo: &str) -> Result<Release, String> {
    let v: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("release JSON 解析失败：{e}"))?;
    let tag = v
        .get("tag_name")
        .and_then(|x| x.as_str())
        .ok_or_else(|| format!("{repo} 的 release 缺少 tag_name"))?
        .to_string();
    let page = v
        .get("html_url")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    // release 正文（Markdown）：一键导入用它提炼一句简介
    let body = v
        .get("body")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let version = normalize_version(&tag);
    let mut assets = Vec::new();
    if let Some(arr) = v.get("assets").and_then(|x| x.as_array()) {
        for a in arr {
            let name = a.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let url = a
                .get("browser_download_url")
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if name.is_empty() || url.is_empty() {
                continue;
            }
            assets.push(Asset {
                name: name.to_string(),
                url: url.to_string(),
                size: a.get("size").and_then(|x| x.as_u64()).unwrap_or(0),
            });
        }
    }
    if assets.is_empty() {
        return Err(format!("{repo} 的 release {tag} 没有任何可下载资产"));
    }
    Ok(Release {
        tag,
        version,
        page,
        body,
        assets,
    })
}

/// 从 tag 里抠出可比较的版本号。
///
/// 上游命名五花八门：`v0.12.3`、`jq-1.8.2`、`release-2024.01.15`、`nightly`。
/// 规则：从第一个数字开始截取，只要剩下的都是数字和点就直接用；
/// 带后缀（`1.8.2-rc1`）就原样保留整段，交给 `cmp_version` 按段比较。
/// 没有数字的 tag（如 `nightly`）原样返回，表示"非语义化版本"。
pub fn normalize_version(tag: &str) -> String {
    let t = tag.trim();
    let Some(pos) = t.find(|c: char| c.is_ascii_digit()) else {
        return t.to_string();
    };
    let cand = &t[pos..];
    let pure = cand.chars().all(|c| c.is_ascii_digit() || c == '.') && cand.contains('.');
    if pure {
        return cand.trim_end_matches('.').to_string();
    }
    cand.to_string()
}

/// 简化通配：`*` 任意串、`?` 单字符，大小写不敏感
pub fn wild_match(pat: &str, s: &str) -> bool {
    let p = pat.to_ascii_lowercase();
    let t = s.to_ascii_lowercase();
    let pb = p.as_bytes();
    let tb = t.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < tb.len() {
        if pi < pb.len() && (pb[pi] == b'?' || pb[pi] == tb[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pb.len() && pb[pi] == b'*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(sp) = star {
            pi = sp + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < pb.len() && pb[pi] == b'*' {
        pi += 1;
    }
    pi == pb.len()
}

/// 名字切 token（小写，非字母数字当分隔符），并丢掉纯版本片段。
///
/// `Tools3000-v1.7.13-win-x64-portable.zip` → `[tools3000, win, x64, portable, zip]`
/// —— 与 `-v1.7.14-` 那一版得到同一组 token，于是"只改版本号"的上游也能对上。
fn name_tokens(s: &str) -> Vec<String> {
    s.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .filter(|t| !is_version_token(t))
        .map(|t| t.to_string())
        .collect()
}

/// `0`、`31`、`v1`、`2024` 这类纯版本片段；`x64`、`amd64`、`tools3000` 不算
fn is_version_token(t: &str) -> bool {
    let core = t.strip_prefix('v').unwrap_or(t);
    !core.is_empty() && core.chars().all(|c| c.is_ascii_digit())
}

/// 按 include / exclude 挑资产；多个命中时取体积最大的（通常是完整包）。
///
/// v1.46：先按通配精确匹配；一个都不中时再按"去掉版本号后的 token 重合度"兜底——
/// 上游发新版时把文件名里的版本号一起改了（`setup-0.3.31` → `setup-0.3.32`），
/// 以前会直接报"没有匹配的资产"，明明东西就在列表里。
pub fn pick<'a>(rel: &'a Release, include: &str, excludes: &[String]) -> Option<&'a Asset> {
    let inc = if include.trim().is_empty() {
        "*"
    } else {
        include
    };
    let alive = |a: &&Asset| !excludes.iter().any(|e| wild_match(e, &a.name));
    let mut hits: Vec<&Asset> = rel
        .assets
        .iter()
        .filter(|a| wild_match(inc, &a.name))
        .filter(alive)
        .collect();
    hits.sort_by_key(|a| std::cmp::Reverse(a.size));
    if let Some(a) = hits.first().copied() {
        return Some(a);
    }

    // ---- 兜底：忽略版本号，看 token 重合度
    let inc_tokens = name_tokens(inc);
    if inc_tokens.is_empty() || inc.contains('*') || inc.contains('?') {
        return None;
    }
    let head = &inc_tokens[0];
    let mut best: Option<(f32, usize, &Asset)> = None;
    for a in rel.assets.iter().filter(alive) {
        let at = name_tokens(&a.name);
        // 产品名（首个 token）必须命中，否则容易误配到别的项目产物
        if !at.iter().any(|t| t == head) {
            continue;
        }
        let hit = inc_tokens.iter().filter(|t| at.contains(t)).count();
        let score = hit as f32 / inc_tokens.len() as f32;
        if score < 0.7 {
            continue;
        }
        // 多出来的 token 越少说明签名越接近（避免挑到带 debug/符号表的变体）
        let extra = at.len().saturating_sub(hit);
        let better = match best {
            None => true,
            Some((bs, be, ba)) => {
                score > bs || (score == bs && (extra < be || (extra == be && a.size > ba.size)))
            }
        };
        if better {
            best = Some((score, extra, a));
        }
    }
    best.map(|(_, _, a)| a)
}

/// 下载候选列表（FR-08.4）：`(url, 是否为镜像)`，**最后一项永远是原始地址**。
///
/// 只有公开 GitHub 资产才前插镜像：`api.github.com` 的资产要带 Token，
/// 交给第三方代理等于把凭据送人，所以一律直连。
fn download_candidates(url: &str, mirrors: &[String]) -> Vec<(String, bool)> {
    let api_asset = url.contains("api.github.com");
    let gh_asset = url.contains("github.com") || url.contains("githubusercontent.com");
    let mut out: Vec<(String, bool)> = Vec::new();
    if gh_asset && !api_asset {
        // 用户清单在前（他自己加的镜像最可能快），内置镜像在后兜底。
        // 上限 10 个：全挂时最坏耗时 ≈ 10 × 12 s。
        // v1.62：原来上限 8——用户清单里攒了几条旧镜像（比如早已失效的 ghfast.top）时，
        // 会把内置里最快的 fastgit.cc 挤出去，于是"配了镜像反而更慢"。放宽到 10 就够了。
        for m in mirrors
            .iter()
            .map(|m| m.as_str())
            .chain(BUILTIN_MIRRORS.iter().copied())
            .take(10)
        {
            let m = m.trim();
            if m.is_empty() {
                continue;
            }
            let u = if m.contains("{url}") {
                m.replace("{url}", url)
            } else {
                // 没有占位符就当纯前缀用（`https://host/` + 原 URL）
                format!("{}/{}", m.trim_end_matches('/'), url)
            };
            if out.iter().any(|(x, _)| *x == u) {
                continue;
            }
            out.push((u, true));
        }
    }
    out.push((url.to_string(), false));
    out
}

/// 内置镜像（除设置里可编辑的那份之外，永远参与候选）。
///
/// 设置里只有两条默认值，且老用户的 `data/settings.json` 早已把当时的默认值写死——
/// 光改默认值救不了存量配置。这里做成"代码内置恒定集合"，与用户清单合并去重，
/// 于是换台电脑、别人拷走这份 exe 也能直接吃满镜像；用户想只用某几条，
/// 把设置里的列表清空即可（内置这组仍会兜底，见 `download_candidates`）。
///
/// v1.62：按本机实测（2026-12-23 凌晨，Release 资产下载）重排——
/// fastgit.cc 613 KB/s 最快放第一；直连 GitHub 只有 32 KB/s 且 20 s 超时，
/// 所以"先试镜像、最后才回落原地址"这个次序是对的。
/// `ghfast.top` 已彻底失效（DNS 解析失败）、`ghproxy.net` 只剩 11 KB/s，两个都剔掉，
/// 免得每次下载先白等两轮超时。
pub const BUILTIN_MIRRORS: &[&str] = &[
    "https://fastgit.cc/{url}",
    "https://github.ednovas.xyz/{url}",
    "https://xsadwsd.kdns.fr/{url}",
    "https://gh-proxy.org/{url}",
    "https://tvv.tw/{url}",
    "https://gh-proxy.com/{url}",
    "https://ghproxy.cc/{url}",
    "https://gh.llkk.cc/{url}",
];

/// 下载资产到 `dest`（流式落盘）。`max_bytes` 防呆（默认 512 MB）。
///
/// FR-08.4 镜像加速：公开 GitHub 资产先按 `mirrors` 模板依次尝试（国内直连 GitHub
/// 常超时），任何一个成功即返回；全部失败再回落原始地址。带凭据的 `api.github.com`
/// 资产与其它域名不做镜像——前者会把 token 送给第三方代理，后者本来也不需要加速。
///
/// v1.45：安装流程改用 [`download_progress`]（要字节进度与停机开关），这里保留成
/// "不需要进度"的便捷封装，供后续调用点/调试使用。
#[allow(dead_code)]
pub fn download(
    asset: &Asset,
    dest: &Path,
    token: Option<&str>,
    max_bytes: u64,
    timeout_ms: u32,
    mirrors: &[String],
) -> Result<u64, String> {
    match download_progress(
        asset,
        dest,
        token,
        max_bytes,
        timeout_ms,
        mirrors,
        Halt::none(),
        &mut |_, _| {},
    )? {
        Downloaded::Done(n) => Ok(n),
        // 没传停机开关就不该被暂停；真碰上了按失败处理（分片留着，下次续传）
        Downloaded::Paused(_) => Err(PAUSED.to_string()),
    }
}

/// 同 [`download`]，额外回报**已下载字节数**与**当前候选的说明**（"镜像 ghfast.top" / "原始地址"）。
///
/// `progress(bytes, hint)` 在下载线程上被高频调用，调用方只该写原子量。
///
/// v1.39 断点续传：`dest` 上已有分片就带 `Range` 接着写（返回值是文件总长），
/// 于是"上次被关掉的任务"只要重跑同一个下载就能续上。分片只在**全部候选都失败**时
/// 才删——中途换个镜像继续写不算失败。
///
/// v1.42：`halt` 里带着暂停 / 取消开关，被喊停时返回 `Downloaded::Paused`（分片保留）。
/// v1.45：速度看门狗——采样窗口（秒）、"算慢"的阈值（B/s）、一条任务最多自动换源几次。
///
/// v1.65 判据换成"跟自己比"：不再用一条固定的 120 KB/s  Absolute 线，
/// 而是看这一路有没有相对自己的起步速度明显掉下来。
///
/// 为什么改：固定阈值两头都不对——本来就只有 60 KB/s 的镜像会被反复判"慢"，
/// 每次白等 10 秒去试下一个（常常还是 60 KB/s），一条 100 MB 的包能把候选链跑空；
/// 反过来一路从 600 KB/s 掉到 200 KB/s（已经明显不对）却不触发。
///
/// 窗口从 10 秒缩到 5 秒：判据是相对的，误判风险小，就不用再等那么久才敢下结论。
const SPEED_WINDOW: f64 = 5.0;
/// 本窗口速度低于基线的这个比例 → 认为这路衰减了，换源。
const DECAY_RATIO: f64 = 0.2;
/// 绝对兜底（B/s）：基线本身就低到这个程度，说明这路没救，直接换。
const HARD_FLOOR: f64 = 20.0 * 1024.0;
const MAX_SWITCH: usize = 3;

/// 一路候选上的测速窗口：每隔 `SPEED_WINDOW` 秒算一次这段的平均速度。
struct SpeedGuard {
    at: Instant,
    bytes: u64,
    /// 后面还有候选可换吗（最后一路就别折腾了）
    has_next: bool,
    /// 这路的基线速度（B/s）。首块赛跑赢家直接用赛跑实测值（见 `download_progress`），
    /// 其余情况留空，由第一个完整窗口自己算出来。
    base: Option<f64>,
    /// v1.92 D：最近一个完整采样窗口的瞬时速度（B/s），供失败文案展示；未出窗口为 0。
    last_bps: f64,
}

impl SpeedGuard {
    /// 到窗口就给个判决：true = 该换源了
    fn verdict(&mut self, now: u64) -> bool {
        let dt = self.at.elapsed().as_secs_f64();
        // 没有下一个候选就不折腾：最后一路再慢也只能接着下
        if !self.has_next {
            return false;
        }
        if now <= self.bytes {
            // 这窗口压根没动：卡死的交给读取超时，别在这儿抢裁决
            if dt >= SPEED_WINDOW {
                self.at = Instant::now();
                self.bytes = now;
            }
            return false;
        }
        if dt < SPEED_WINDOW {
            return false;
        }
        let inst = (now - self.bytes) as f64 / dt;
        self.last_bps = inst;
        self.at = Instant::now();
        self.bytes = now;
        match self.base {
            // 第一个完整窗口：这就是这路的基线，除了"低到没法看"之外不据此判死
            None => {
                self.base = Some(inst.max(1.0));
                inst < HARD_FLOOR
            }
            // 之后每个窗口跟基线比。地板取 `HARD_FLOOR` 的一半，免得基线很小时
            // 相对阈值低到几乎不可能触发（5 KB/s 的 20% 是 1 KB/s，等于不判）
            Some(b) => inst < (b * DECAY_RATIO).max(HARD_FLOOR * 0.5),
        }
    }
}

// ---- v1.63：下载前并行测速择优 ----------------------------------------------
/// 同时探测的镜像条数上限。4 条足够——候选链里本来就"最快的那条遥遥领先"，
/// 再往下探只是多花流量。
const PROBE_MAX: usize = 4;
/// 单条探测超时（含 DNS、连接、TLS 握手、首字节）。超了就当这路不通。
const PROBE_MS: u32 = 2_500;
/// 整轮测速的总预算：到点就收网，没回来的按"未定"垫后（仍留在候选链上兜底）。
///
/// 不设总预算的话，最慢那条会把等待拖满自己的超时——实测 8 条里 4 条不通，
/// 光等它们就 4.3 s，比"顺序试"还亏。要的是"排雷 + 粗排"，不是精确赛马。
const PROBE_BUDGET_MS: u64 = 1_600;
/// 小于这个体积就不测：32 KB 样本对几百 KB 的包占比太高，测速本身成了主要开销。
const PROBE_MIN_BYTES: u64 = 2 * 1024 * 1024;

/// 镜像主机测速缓存：`host → 60 秒内的速度（B/s，0 = 不通）`。
///
/// 批量更新时十几个包连着下，每个包都重测同一批镜像纯属浪费，更要紧的是
/// 会把公益镜像的 CF Worker 惹到限速——实测连着测三轮，第一轮排第一的镜像
/// 第三轮就全变"不通"了。按 host 缓存后，一批里只有第一个包真测。
static SPEED_CACHE: std::sync::Mutex<Vec<(String, Instant, f64)>> =
    std::sync::Mutex::new(Vec::new());
const SPEED_TTL_SECS: u64 = 60;

fn cache_get(host: &str) -> Option<f64> {
    let mut g = SPEED_CACHE.lock().ok()?;
    g.retain(|(_, at, _)| at.elapsed().as_secs() < SPEED_TTL_SECS);
    g.iter().find(|(h, _, _)| h == host).map(|(_, _, b)| *b)
}

fn cache_put(host: &str, bps: f64) {
    if let Ok(mut g) = SPEED_CACHE.lock() {
        g.retain(|(h, _, _)| h != host);
        g.push((host.to_string(), Instant::now(), bps));
    }
}

/// 下载前并行测速：返回与 `cands` **前 N 条一一对应**的探测结果（`None` = 不通或在预算内没回来）。
///
/// 只探镜像：原始地址永远排在最后兜底，探它等于白等一次直连超时。
/// 少于 2 条镜像没有比较意义，直接返回空表（调用方据此跳过重排）。
fn probe_candidates(
    cands: &[(String, bool)],
    headers: &[(&str, &str)],
    halt: Halt<'_>,
) -> Vec<Option<net::Probe>> {
    let n = cands
        .iter()
        .take_while(|(_, mirrored)| *mirrored)
        .count()
        .min(PROBE_MAX);
    if n < 2 || halt.stop().is_some() {
        return Vec::new();
    }
    let mut out: Vec<Option<net::Probe>> = vec![None; n];
    // 先吃缓存：同一批下载里第二个包开始就不用再探了
    let mut todo: Vec<usize> = Vec::new();
    let hosts: Vec<String> = (0..n).map(|i| short_host(&cands[i].0, true)).collect();
    for (i, host) in hosts.iter().enumerate() {
        match cache_get(host) {
            Some(b) if b > 0.0 => {
                // 反推一个等效 Probe：bytes == bps、ms == 1000，速度值保持不变
                out[i] = Some(net::Probe {
                    ms: 1000,
                    bytes: b.max(1.0) as u64,
                })
            }
            Some(_) => {} // 缓存里记的是"不通"，保持 None
            None => todo.push(i),
        }
    }
    if todo.is_empty() {
        return out;
    }

    // 线程要 'static，把 url / 头都拷成 owned 再发出去
    let hs: std::sync::Arc<Vec<(String, String)>> = std::sync::Arc::new(
        headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    );
    let shared: std::sync::Arc<std::sync::Mutex<Vec<Option<net::Probe>>>> =
        std::sync::Arc::new(std::sync::Mutex::new(out.clone()));
    let done = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let want = todo.len();

    // 每路一个线程、各自一个 WinHTTP 会话：并行才叫"择优"，串行测速等于把
    // 最慢那条的等待时间也付一遍。线程不 join——预算一到就收网，剩下的自然跑完退出。
    for i in todo {
        let hs = hs.clone();
        let shared = shared.clone();
        let done = done.clone();
        let u = cands[i].0.clone();
        let host = hosts[i].clone();
        std::thread::spawn(move || {
            let h: Vec<(&str, &str)> = hs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            let r = net::probe(&u, &h, PROBE_MS).ok();
            cache_put(&host, r.as_ref().map(|p| p.bps()).unwrap_or(0.0));
            if let Ok(mut list) = shared.lock() {
                list[i] = r;
            }
            done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
    }

    let t0 = Instant::now();
    while done.load(std::sync::atomic::Ordering::Relaxed) < want
        && t0.elapsed().as_millis() < PROBE_BUDGET_MS as u128
    {
        if halt.stop().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    shared.lock().map(|g| g.clone()).unwrap_or(out)
}

/// 按实测速度重排候选链：快的在前，探不通的按原序垫后，原始地址仍收尾。
fn rank_by_probe(cands: Vec<(String, bool)>, probes: &[Option<net::Probe>]) -> Vec<(String, bool)> {
    let n = probes.len().min(cands.len());
    if n == 0 {
        return cands;
    }
    let mut it = cands.into_iter();
    let head: Vec<(String, bool)> = it.by_ref().take(n).collect();
    let tail: Vec<(String, bool)> = it.collect();
    let mut fast: Vec<(f64, (String, bool))> = Vec::new();
    let mut dead: Vec<(String, bool)> = Vec::new();
    for (i, c) in head.into_iter().enumerate() {
        match probes.get(i).and_then(|p| p.as_ref()) {
            Some(p) => fast.push((p.bps(), c)),
            None => dead.push(c),
        }
    }
    // sort_by 是稳定排序：速度相同就保持原来的先后
    fast.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut out: Vec<(String, bool)> = fast.into_iter().map(|(_, c)| c).collect();
    out.extend(dead);
    out.extend(tail);
    out
}

/// v1.63 调试用：对一个 GitHub 资产 URL 生成候选链、并行测速，返回**重排后**的排名。
///
/// 给 `--probe-mirrors` 用：用户想知道"此刻哪条镜像最快"，比翻日志直观。
pub struct ProbeRow {
    pub url: String,
    /// 实测速度（B/s）；只有 `state == "ok"` 时才有值
    pub bps: Option<f64>,
    pub ms: u32,
    /// `ok` = 探通了且有速度；`down` = 报了错或在预算内没回来；`untested` = 压根没测（兜底顺位）
    pub state: &'static str,
}

pub fn probe_report(url: &str, mirrors: &[String]) -> Vec<ProbeRow> {
    let cands = download_candidates(url, mirrors);
    let headers: [(&str, &str); 1] = [("Accept", "application/octet-stream")];
    let probes = probe_candidates(&cands, &headers, Halt::none());
    let ranked = rank_by_probe(cands.clone(), &probes);
    ranked
        .into_iter()
        .map(|(u, _)| {
            let at = cands.iter().position(|(x, _)| *x == u);
            let (state, bps, ms) = match at.and_then(|i| probes.get(i)) {
                Some(Some(p)) => ("ok", Some(p.bps()), p.ms),
                Some(None) => ("down", None, 0),
                None => ("untested", None, 0),
            };
            ProbeRow {
                url: u,
                bps,
                ms,
                state,
            }
        })
        .collect()
}

// ---- v1.64：首块赛跑 --------------------------------------------------------
/// 同时赛跑的股数。测速已经把最好的排前面，两路足够拉开差距，三路只是多花流量。
const RACE_LANES: usize = 2;
/// 首块大小：凑够这么多才算"这一路是真的下得动"，而不是慢慢挤牙膏。
const RACE_BYTES: u64 = 256 * 1024;
/// 赛跑总预算：到点还没人凑够，就取已落盘最多的那路接着下。
const RACE_BUDGET_MS: u64 = 3_000;
/// 小于这个体积不赛跑：16 MB 以下多半十几秒就下完，多一层赛跑（最坏 3 s）
/// 反而扎眼；大包才摊得开这点开销。
const RACE_MIN_BYTES: u64 = 16 * 1024 * 1024;

/// 没有明确赢家时挑哪一路：取已落盘最多的；全是 0 就放弃。
fn pick_lane(sizes: &[u64], winner: isize) -> Option<usize> {
    if winner >= 0
        && let Some(&n) = sizes.get(winner as usize)
        && n > 0
    {
        return Some(winner as usize);
    }
    let mut best: Option<(usize, u64)> = None;
    for (i, &n) in sizes.iter().enumerate() {
        if n > 0 && best.is_none_or(|(_, m)| n > m) {
            best = Some((i, n));
        }
    }
    best.map(|(i, _)| i)
}

/// v1.64 首块赛跑：前两路候选同时下首批 [`RACE_BYTES`]，谁先凑够谁接着下。
///
/// 为什么还要这一步——测速只读 32 KB，测的是"握手 + 首字节"；有些镜像握手飞快、
/// 真下起来却挤牙膏（限速、拥塞）。赛跑用"真的写进 256 KB 磁盘"当判据，
/// 把这种情况挑出来。赢家的临时文件直接改名成 `dest`，主流程按已有长度续传。
///
/// 返回 `Some((赢家索引, 已落盘字节, 赢家耗时毫秒))`；`None` = 没跑成（取消、
/// 两路都没写出东西）。耗时是给看门狗当基线用的：赛跑实测出来的速度比
/// "第一个 5 秒窗口的平均值"更准，还能省掉一个窗口的等待。
#[allow(clippy::too_many_arguments)]
fn race_first_block(
    cands: &[(String, bool)],
    headers: &[(&str, &str)],
    dest: &Path,
    max_bytes: u64,
    timeout_ms: u32,
    halt: Halt<'_>,
    progress: &mut dyn FnMut(u64, &str),
) -> Option<(usize, u64, u64)> {
    let lanes = cands.len().min(RACE_LANES);
    if lanes < 2 {
        return None;
    }
    let dir = dest.parent()?.to_path_buf();
    // 临时文件放 dest 同目录：最后 rename 不跨卷，才可能是一次原子改名
    let base = dest
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());
    let tmps: Vec<PathBuf> = (0..lanes)
        .map(|i| dir.join(format!(".race{i}-{base}")))
        .collect();
    for t in &tmps {
        let _ = std::fs::remove_file(t);
    }
    let stop_all = std::sync::atomic::AtomicBool::new(false);
    let winner = std::sync::atomic::AtomicIsize::new(-1);
    // 赢家凑够 256 KB 的时刻（相对赛跑起点的毫秒数），给看门狗当基线
    let won_ms = std::sync::atomic::AtomicU64::new(0);
    let t_start = Instant::now();
    let cleanup = |skip: Option<usize>| {
        for (i, t) in tmps.iter().enumerate() {
            if Some(i) != skip {
                let _ = std::fs::remove_file(t);
            }
        }
    };

    std::thread::scope(|s| {
        for i in 0..lanes {
            let url = cands[i].0.as_str();
            let mirrored = cands[i].1;
            let tmp = tmps[i].clone();
            let stop_all = &stop_all;
            let winner = &winner;
            let won_ms = &won_ms;
            // 镜像超时照样压到 12 s（跟主循环一致）
            let tmo = if mirrored {
                timeout_ms.min(12_000)
            } else {
                timeout_ms
            };
            s.spawn(move || {
                let mut cb = |n: u64| {
                    if n >= RACE_BYTES
                        && winner
                            .compare_exchange(
                                -1,
                                i as isize,
                                std::sync::atomic::Ordering::SeqCst,
                                std::sync::atomic::Ordering::SeqCst,
                            )
                            .is_ok()
                    {
                        // 抢到了：记下时刻（给看门狗当基线），并让所有股在下一个读块前停手
                        won_ms.store(
                            t_start.elapsed().as_millis().max(1) as u64,
                            std::sync::atomic::Ordering::SeqCst,
                        );
                        stop_all.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                };
                let _ = net::get_to_file_progress_from(
                    url,
                    headers,
                    &tmp,
                    max_bytes,
                    tmo,
                    halt.with_switch(stop_all),
                    0,
                    &mut cb,
                );
            });
        }
        // 主线程：`progress` 是 `&mut`，只能在这一条线程上喂进度，所以这里轮询
        // 各股临时文件的大小，把最大值报上去（用户看到的是"越跑越多"，不是死等）
        loop {
            let got = tmps
                .iter()
                .map(|t| std::fs::metadata(t).map(|m| m.len()).unwrap_or(0))
                .max()
                .unwrap_or(0);
            progress(got, "首块赛跑，抢最快的那条…");
            if winner.load(std::sync::atomic::Ordering::SeqCst) >= 0
                || halt.stop().is_some()
                || t_start.elapsed().as_millis() >= RACE_BUDGET_MS as u128
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        stop_all.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    // scope 退出 = 所有股都已收手，这时动这些文件才安全

    if halt.stop().is_some() {
        cleanup(None);
        return None;
    }
    let sizes: Vec<u64> = tmps
        .iter()
        .map(|t| std::fs::metadata(t).map(|m| m.len()).unwrap_or(0))
        .collect();
    let pick = pick_lane(&sizes, winner.load(std::sync::atomic::Ordering::SeqCst))?;
    let got = sizes[pick];
    // 赢家的分片变成正式分片
    let _ = std::fs::remove_file(dest);
    if std::fs::rename(&tmps[pick], dest).is_err() {
        // 改名失败（被占用等）：退化成复制，再删临时件
        if std::fs::copy(&tmps[pick], dest).is_err() {
            cleanup(None);
            return None;
        }
        let _ = std::fs::remove_file(&tmps[pick]);
    }
    cleanup(Some(pick));
    // 赢家没凑够 256 KB（预算到期收网）时，耗时就是整个预算，写清楚免得基线偏高
    let ms = match won_ms.load(std::sync::atomic::Ordering::SeqCst) {
        0 => t_start.elapsed().as_millis().max(1) as u64,
        n => n,
    };
    Some((pick, got, ms))
}

// ---- v1.65：4 路 Range 分片 -------------------------------------------------
/// 同时开几条连接。4 条是折中：公益镜像对并发很敏感，再多容易 429。
const SEGS: usize = 4;
/// 剩余体积小于这个数就不分片：每条连接都要重新握手一次，摊不开。
const SEG_MIN_REMAIN: u64 = 8 * 1024 * 1024;
/// 每段至少这么大，不够就少分几条。
const SEG_MIN_CHUNK: u64 = 2 * 1024 * 1024;
/// 总进度这么久一点没动，就判卡死、退回单连接。
const SEG_IDLE_MS: u64 = 20_000;
/// v1.92 C：单候选第三方直链的激进分片门槛——几 MB 的小工具包也开多路。
const DIRECT_SEG_MIN_REMAIN: u64 = 1024 * 1024;
const DIRECT_SEG_MIN_CHUNK: u64 = 256 * 1024;
/// v1.92 D：单候选直链低速/断连后，同一条 URL 最多自动断点重连几次（低速与断连共享预算）。
const DIRECT_SAME_RETRY: usize = 1;

/// 分片参数档：GitHub/多候选镜像链与第三方直链的并发敏感度不同。
#[derive(Clone, Copy)]
struct SegProfile {
    /// 剩余体积低于此值不分片：每条连接都要重新握手一次，摊不开。
    min_remain: u64,
    /// 每段至少这么大，不够就少分几条。
    min_chunk: u64,
    /// 最多并发连接数。
    lanes: usize,
}

impl SegProfile {
    /// 公益镜像链：镜像对并发敏感，沿用 v1.65 保守门槛（≥8 MB、每段≥2 MB、4 路）。
    const GITHUB: SegProfile = SegProfile {
        min_remain: SEG_MIN_REMAIN,
        min_chunk: SEG_MIN_CHUNK,
        lanes: SEGS,
    };
    /// 第三方直链：单连接常被国际出口限速，本机实测 4 路 Range 可把 4.6 MB 的
    /// geek.zip 从约 11 KB/s 拉到约 80 KB/s；门槛下调到 ≥1 MB、每段≥256 KB。
    const DIRECT: SegProfile = SegProfile {
        min_remain: DIRECT_SEG_MIN_REMAIN,
        min_chunk: DIRECT_SEG_MIN_CHUNK,
        lanes: SEGS,
    };
}

/// 按候选形态选分片档：只有「单条且非镜像」的第三方直链用激进档，其余维持保守档。
fn seg_profile_for(cands: &[(String, bool)]) -> SegProfile {
    if cands.len() == 1 && !cands[0].1 {
        SegProfile::DIRECT
    } else {
        SegProfile::GITHUB
    }
}

/// 分片下载的三种结局。
enum SegOutcome {
    /// 每段都齐了，`dest` 已是完整文件
    Done(u64),
    /// 不支持分段 / 某段坏了 / 卡死 → 上层退回单连接
    Fallback,
    /// 用户暂停或取消
    Stopped(Stop),
}

/// v1.65 四路 Range 分片：对**同一条**候选开 `lanes` 条连接，各取一段写进
/// `.seg{k}-<文件名>`，全部齐了再按序拼到 `dest` 后面。
///
/// 只用同一条 URL——多条镜像同时下同一份文件，最后拼起来对不上号时无法判定
/// 谁的字节是错的。锁死一条，出问题就是"这条不行"，回退很干净。
///
/// `have` 是 `dest` 上已有的字节（首块赛跑赢来的那 256 KB），分片只覆盖它之后的部分，
/// 所以拼完不需要重下开头。
#[allow(clippy::too_many_arguments)]
fn segmented(
    cand: &(String, bool),
    headers: &[(&str, &str)],
    dest: &Path,
    have: u64,
    size: u64,
    timeout_ms: u32,
    halt: Halt<'_>,
    progress: &mut dyn FnMut(u64, &str),
    prof: SegProfile,
) -> SegOutcome {
    let remain = size.saturating_sub(have);
    if remain < prof.min_remain {
        return SegOutcome::Fallback;
    }
    let lanes = prof.lanes.min((remain / prof.min_chunk) as usize);
    if lanes < 2 {
        return SegOutcome::Fallback;
    }
    let Some(dir) = dest.parent() else {
        return SegOutcome::Fallback;
    };
    let fname = dest
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());
    // 段边界：[have, size) 等分，最后一段吃掉除不尽的余数
    let chunk = remain / lanes as u64;
    let mut ranges: Vec<(u64, u64)> = Vec::with_capacity(lanes);
    for k in 0..lanes {
        let a = have + chunk * k as u64;
        let b = if k + 1 == lanes {
            size
        } else {
            have + chunk * (k + 1) as u64
        };
        ranges.push((a, b - 1));
    }
    let tmps: Vec<PathBuf> = (0..lanes)
        .map(|k| dir.join(format!(".seg{k}-{fname}")))
        .collect();
    let wipe = || {
        for t in &tmps {
            let _ = std::fs::remove_file(t);
        }
    };
    wipe();

    let stop = std::sync::atomic::AtomicBool::new(false);
    let done = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<Result<u64, String>>>> =
        (0..lanes).map(|_| std::sync::Mutex::new(None)).collect();
    let tmo = if cand.1 {
        timeout_ms.min(12_000)
    } else {
        timeout_ms
    };

    std::thread::scope(|s| {
        for k in 0..lanes {
            let url = cand.0.as_str();
            let (a, b) = ranges[k];
            let tmp = tmps[k].clone();
            let stop = &stop;
            let done = &done;
            let slot = &slots[k];
            s.spawn(move || {
                let r = net::get_range_to_file(
                    url,
                    headers,
                    &tmp,
                    a,
                    b,
                    tmo,
                    halt.with_switch(stop),
                    &mut |_| {},
                );
                // 一段出事就让别的段也停手，别白烧流量
                if r.is_err() {
                    stop.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                if let Ok(mut g) = slot.lock() {
                    *g = Some(r);
                }
                done.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            });
        }
        // `progress` 是 `&mut`，只能主线程喂，所以在这儿轮询各段文件大小求和
        let mut last = have;
        let mut last_at = Instant::now();
        loop {
            let got: u64 = have
                + tmps
                    .iter()
                    .map(|t| std::fs::metadata(t).map(|m| m.len()).unwrap_or(0))
                    .sum::<u64>();
            progress(got, "分片加速下载中…");
            if done.load(std::sync::atomic::Ordering::SeqCst) >= lanes || halt.stop().is_some() {
                break;
            }
            if got > last {
                last = got;
                last_at = Instant::now();
            } else if last_at.elapsed().as_millis() >= SEG_IDLE_MS as u128 {
                // 一点没动：别耗着，让上层回退单连接
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    // scope 退出 = 所有段都收手了，这时动这些文件才安全

    if let Some(st) = halt.stop() {
        wipe();
        return SegOutcome::Stopped(st);
    }
    // 每段都得齐、字节数还得跟段长一个不差：差一个字节拼出来就是坏文件
    for k in 0..lanes {
        let want = ranges[k].1 - ranges[k].0 + 1;
        let ok = match slots[k].lock().map(|g| g.clone()) {
            Ok(Some(Ok(n))) => n == want,
            _ => false,
        };
        if !ok {
            wipe();
            return SegOutcome::Fallback;
        }
    }
    // 拼接：dest 已有 have 字节，按序追加，最后把长度钉死成 size
    // v1.92 修复：从零开始分片时 dest 可能还不存在——单候选直链不经过首块赛跑，不会
    // 像 GitHub 多候选那样预写前 256 KB。这里必须 create，否则 4 段全部下完后拼接打不开
    // 成品、整体回退单连接重下，分片加速对全新下载完全失效（have>0 时文件已存在，追加即可）。
    let mut out = match std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        // 必须保留 dest 已有字节（have>0 的续传/赛跑预写），拼接时 seek End 追加各段。
        .truncate(false)
        .open(dest)
    {
        Ok(f) => f,
        Err(_) => {
            wipe();
            return SegOutcome::Fallback;
        }
    };
    let joined = (|| -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        out.seek(SeekFrom::End(0))?;
        for t in &tmps {
            let mut src = std::fs::File::open(t)?;
            std::io::copy(&mut src, &mut out)?;
        }
        out.set_len(size)?;
        out.flush()
    })();
    wipe();
    match joined {
        Ok(()) => SegOutcome::Done(size),
        Err(e) => {
            // 拼到一半失败：把 dest 截回赛跑留下的那截，否则主循环会从一个
            // "看着像进度、其实错位"的长度续传，拼出来的文件是坏的
            let _ = out.set_len(have);
            crate::log::info(format!("分片拼接失败（{e}），回退单连接续传"));
            SegOutcome::Fallback
        }
    }
}

// 与 net 层同理：这些参数共同描述"这一次下载"，平铺比打包更好读。
#[allow(clippy::too_many_arguments)]
pub fn download_progress(
    asset: &Asset,
    dest: &Path,
    token: Option<&str>,
    max_bytes: u64,
    timeout_ms: u32,
    mirrors: &[String],
    halt: Halt<'_>,
    progress: &mut dyn FnMut(u64, &str),
) -> Result<Downloaded, String> {
    let mut headers: Vec<(&str, &str)> = vec![("Accept", "application/octet-stream")];
    let auth;
    // 只有走 api.github.com 的资产才带凭据；browser_download_url 是公开直链，带 token 会被拒
    if let Some(t) = token
        && asset.url.contains("api.github.com")
    {
        auth = format!("Bearer {t}");
        headers.push(("Authorization", &auth));
    }

    // 磁盘上已有多少（断点续传的起点）。体积已知且已经够长 → 直接当"下完了"，
    // 这样"文件写完、解压前被杀"的情况重跑时不会再下一次。
    let mut have = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    if asset.size > 0 && have >= asset.size {
        if have == asset.size {
            progress(have, "已下载完整，跳过");
            return Ok(Downloaded::Done(have));
        }
        // 比目标还长：分片不可信（被别的文件顶替过），从 0 重来
        let _ = std::fs::remove_file(dest);
        have = 0;
    }

    // 候选顺序：镜像（仅公开 GitHub 资产）→ 原始地址兜底
    let mut cands = download_candidates(&asset.url, mirrors);
    // v1.63：下载前并行测速，按实测速度重排——比"按配置顺序硬试 + 8 秒看门狗"快得多。
    // 门槛：至少 2 条镜像（没比较意义就不折腾），且包不太小（64 KB 样本占比要合理）。
    if cands.iter().filter(|(_, m)| *m).count() >= 2
        && (asset.size == 0 || asset.size >= PROBE_MIN_BYTES)
    {
        progress(have, "正在测速，挑最快的镜像…");
        let probes = probe_candidates(&cands, &headers, halt);
        if !probes.is_empty() {
            let brief: Vec<String> = probes
                .iter()
                .enumerate()
                .map(|(i, p)| match p {
                    Some(p) => format!(
                        "{} {:.0} KB/s",
                        short_host(&cands[i].0, true),
                        p.bps() / 1024.0
                    ),
                    None => format!("{} 不通", short_host(&cands[i].0, true)),
                })
                .collect();
            crate::log::info(format!(
                "下载前测速（{}）：{}",
                asset.name,
                brief.join(" · ")
            ));
            cands = rank_by_probe(cands, &probes);
        }
        // 测速期间用户可能已经点了暂停 / 取消
        if let Some(s) = halt.stop() {
            return stop_outcome(dest, s, progress);
        }
    }
    let total = cands.len();
    // v1.92 C/D：单条且非镜像 = 第三方直链（网络孤版）。它没有镜像可换：
    // 分片用激进档，低速/断连时走同 URL 一次重连 + 人话错误。
    let single_direct = total == 1 && !cands[0].1;

    let mut start = have;
    // 赛跑实测出来的速度（B/s），给主循环第一路当看门狗基线
    let mut lead_bps: Option<f64> = None;
    // v1.64：首块赛跑——只有"从零开始"才有意义（已有分片的直接按测速顺序续传，
    // 再赛跑等于把已下的那截丢掉重下）。门槛：至少 2 路、包不小于 16 MB。
    if have == 0
        && cands.len() >= 2
        && (asset.size == 0 || asset.size >= RACE_MIN_BYTES)
        && let Some((idx, got, ms)) = race_first_block(
            &cands, &headers, dest, max_bytes, timeout_ms, halt, progress,
        )
    {
        if let Some(s) = halt.stop() {
            return stop_outcome(dest, s, progress);
        }
        lead_bps = Some(got as f64 * 1000.0 / ms.max(1) as f64);
        crate::log::info(format!(
            "首块赛跑（{}）：{} 抢到（已落盘 {:.0} KB，{:.0} KB/s），由它继续",
            asset.name,
            short_host(&cands[idx].0, cands[idx].1),
            got as f64 / 1024.0,
            lead_bps.unwrap_or(0.0) / 1024.0
        ));
        // 赢家挪到第一位；其余保持原序，原始地址仍在最后
        let w = cands.remove(idx);
        cands.insert(0, w);
        start = got;
    }
    let mut errs: Vec<String> = Vec::new();
    // v1.65：四路 Range 分片。赛跑已经把最快的镜像排到了第一位，就用它开 4 条连接
    // 同时下——单连接被镜像限速到 60 KB/s 时，这才是唯一能真的把带宽吃满的办法。
    // 失败/不支持（回退单连接）时 `segmented` 已把 `dest` 截回 `start`，续传不会错位。
    if asset.size > 0 && (asset.size as f64) < max_bytes as f64 && !cands.is_empty() {
        let prof = seg_profile_for(&cands);
        match segmented(
            &cands[0], &headers, dest, start, asset.size, timeout_ms, halt, progress, prof,
        ) {
            SegOutcome::Done(n) => {
                crate::log::info(format!(
                    "四路分片下载完成：{}（{:.1} MB）",
                    asset.name,
                    n as f64 / 1048576.0
                ));
                return Ok(Downloaded::Done(n));
            }
            SegOutcome::Stopped(s) => return stop_outcome(dest, s, progress),
            SegOutcome::Fallback => {
                // 分片没成：以磁盘实际长度为准继续单连接
                start = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    // v1.45：速度看门狗。同一路连续 `SPEED_WINDOW` 秒都跑不到 `SLOW_BPS`，
    // 就让下载层停手（`Stop::Switch`）、保留分片，换下一个候选带 Range 接着下。
    // 只在"还有别的候选"时切，且一条任务最多切 `MAX_SWITCH` 次，免得来回横跳。
    let switch = std::sync::atomic::AtomicBool::new(false);
    let mut switches = 0usize;
    // v1.92 D：单候选直链没有镜像可换，低速/断连时允许同一条 URL 带 Range 自动重连
    // 一次（低速与断连共享这一个预算，避免无限重连）。
    let mut same_retries = 0usize;
    let mut last_reason = String::new();
    let mut last_bps = 0.0f64;
    let mut i = 0usize;
    while i < cands.len() {
        let (url, mirrored) = cands[i].clone();
        switch.store(false, std::sync::atomic::Ordering::Relaxed);
        // 换候选之前也看一眼：用户可能在上一段里已经点了暂停
        if let Some(s) = halt.stop() {
            return stop_outcome(dest, s, progress);
        }
        let tag = if mirrored { "镜像 " } else { "" };
        let hint = short_host(&url, mirrored);
        // 有分片时把"续传"写进提示，用户能看出来不是从 0 开始
        let hint = if start > 0 {
            format!("续传 {:.1} MB · {hint}", start as f64 / 1048576.0)
        } else {
            hint
        };
        // 镜像超时压到 12 s：卡住的镜像要尽快让位给下一个候选
        let tmo = if mirrored {
            timeout_ms.min(12_000)
        } else {
            timeout_ms
        };
        let has_next = i + 1 < total && switches < MAX_SWITCH;
        // 单候选直链把"还能同 URL 重连"也视作可中止当前连接的条件，让看门狗放行判决
        let can_same = single_direct && same_retries < DIRECT_SAME_RETRY;
        let guard_has_next = has_next || can_same;
        // 第一路手里有赛跑实测速度就直接当基线，省掉一个窗口的观察期
        let base = if i == 0 { lead_bps } else { None };
        let speed_cell = std::cell::Cell::new(0.0f64);
        let mut guard = SpeedGuard {
            at: Instant::now(),
            bytes: start,
            has_next: guard_has_next,
            base,
            last_bps: 0.0,
        };
        let mut cb = |n: u64| {
            if guard.has_next && guard.verdict(n) {
                switch.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            speed_cell.set(guard.last_bps);
            progress(n, hint.as_str());
        };
        let r = net::get_to_file_progress_from(
            &url,
            &headers,
            dest,
            max_bytes,
            tmo,
            halt.with_switch(&switch),
            start,
            &mut cb,
        );
        let switched = switch.load(std::sync::atomic::Ordering::Relaxed);
        let measured_bps = speed_cell.get();
        if measured_bps > 0.0 {
            last_bps = measured_bps;
        }
        match r {
            // v1.45：太慢被看门狗喊停——分片留着，下一个候选接着写
            _ if switched => {
                start = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
                if has_next {
                    switches += 1;
                    errs.push(format!("{tag}速度过慢已换源"));
                    crate::log::info(format!(
                        "镜像太慢，自动切换下一个候选：{url}（已下 {:.1} MB，第 {switches} 次切换）",
                        start as f64 / 1048576.0
                    ));
                    i += 1;
                } else if can_same {
                    // v1.92 D：第三方直链没有下一个候选，同地址断点重连一次
                    same_retries += 1;
                    last_reason = "速度过慢或连接停滞".to_string();
                    crate::log::info(format!(
                        "直链速度过慢，自动断点重连（第 {same_retries}/{DIRECT_SAME_RETRY} 次）：{url}（已下 {:.1} MB，约 {:.0} KB/s）",
                        start as f64 / 1048576.0,
                        measured_bps / 1024.0
                    ));
                    progress(start, "网络较慢，正在重新连接并断点续传…");
                    // 不推进 i：同一候选再来一次
                    continue;
                } else {
                    // 理论不可达：has_next 与 can_same 都为 false 时看门狗不会置 switch。
                    // 保守按普通失败推进，避免死循环。
                    errs.push(format!("{tag}速度过慢"));
                    i += 1;
                }
            }
            // v1.42：被暂停 / 取消——分片保留，别再拿下一个候选去覆盖它
            Ok(d) if d.stopped() => {
                return stop_outcome(dest, d.stop.unwrap_or(Stop::Pause), progress);
            }
            Ok(d) if (200..=299).contains(&d.status) => {
                if d.resumed {
                    crate::log::info(format!(
                        "断点续传完成：{}（服务端 206，文件共 {:.1} MB）",
                        asset.name,
                        d.bytes as f64 / 1048576.0
                    ));
                }
                if switches > 0 {
                    crate::log::info(format!(
                        "下载完成：{}（中途换源 {switches} 次，最终 {:.1} MB）",
                        asset.name,
                        d.bytes as f64 / 1048576.0
                    ));
                }
                return Ok(Downloaded::Done(d.bytes));
            }
            Ok(d) => {
                // 明确的 HTTP 错误（404/403/…）：响应体不是资产，分片也没意义；
                // 同一地址重试无意义，不做同 URL 重连。
                let code = d.status;
                let _ = std::fs::remove_file(dest);
                start = 0;
                last_reason = format!("HTTP {code}");
                errs.push(format!("{tag}HTTP {code}"));
                i += 1;
            }
            Err(e) => {
                // v1.62：用户点了取消 / 暂停时，读循环可能因为"接收超时 1.5 s"先返回一个
                // 错误——这属于"该停下了"，不是"这一路不通"，**不能**再去试下一个镜像
                // （否则点了取消还会接着连下一个源，看起来像没生效）。
                if let Some(s) = halt.stop() {
                    return stop_outcome(dest, s, progress);
                }
                // 超时 / 断连：保留已写下的分片，下一个候选（或下次启动）接着写
                start = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
                if can_same {
                    // v1.92 D：第三方直链传输中断（如 WinHTTP 12002 超时），同 URL 断点重连一次
                    same_retries += 1;
                    last_reason = e.clone();
                    crate::log::info(format!(
                        "直链连接中断（{e}），自动断点重连（第 {same_retries}/{DIRECT_SAME_RETRY} 次）：{url}（已下 {:.1} MB）",
                        start as f64 / 1048576.0
                    ));
                    progress(start, "连接中断，正在断点重连…");
                    // 不推进 i：同一候选再来一次
                    continue;
                }
                errs.push(format!("{tag}{e}"));
                last_reason = e;
                i += 1;
            }
        }
    }
    // 全军覆没：分片留着只会变成"看着像完整包"的垃圾，删掉（下次从头下）
    let _ = std::fs::remove_file(dest);
    if single_direct {
        let url = cands.last().map(|(u, _)| u.as_str()).unwrap_or("");
        return Err(direct_failure_message(
            url,
            &last_reason,
            last_bps,
            same_retries > 0,
        ));
    }
    Err(format!("下载失败：{}", errs.join("；")))
}

/// 停机（暂停 / 取消）后的统一收尾：**两种都不删分片**，取消由调用方自己删。
fn stop_outcome(
    dest: &Path,
    stop: Stop,
    progress: &mut dyn FnMut(u64, &str),
) -> Result<Downloaded, String> {
    let got = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    match stop {
        // 换源不该走到这里（`download_progress` 自己会接着换候选）；
        // 真漏出来就当成"这一路放弃"，交给上层按失败处理
        Stop::Switch => Err("已换源".to_string()),
        Stop::Pause => {
            progress(got, "已暂停");
            crate::log::info(format!(
                "下载已暂停：{}（已下 {:.1} MB，分片保留）",
                dest.display(),
                got as f64 / 1048576.0
            ));
            Ok(Downloaded::Paused(got))
        }
        Stop::Cancel => Err("已取消".to_string()),
    }
}

/// 候选 URL 的短标签（给进度条看："镜像 ghfast.top" / "原始地址"）
fn short_host(url: &str, mirrored: bool) -> String {
    if !mirrored {
        return "原始地址".to_string();
    }
    let rest = url.split("://").nth(1).unwrap_or(url);
    let host = rest.split('/').next().unwrap_or(rest);
    format!("镜像 {host}")
}

/// v1.92 D：从 URL 取主机名（去掉协议、路径与可能的 userinfo），供直链失败文案使用。
fn host_of_url(url: &str) -> String {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or(rest);
    authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .to_string()
}

/// v1.92 D：第三方直链（单候选）彻底失败时的人话错误。
///
/// 传输类失败（超时/断连/低速）给出代理与手动下载建议；明确的 HTTP 状态码错误
/// （404/403 等）重试同地址无意义，提示地址本身可能失效或需要浏览器访问。
fn direct_failure_message(url: &str, reason: &str, bps: f64, retried: bool) -> String {
    let host = host_of_url(url);
    let host = if host.is_empty() {
        "该站点"
    } else {
        host.as_str()
    };
    if let Some(code) = reason
        .strip_prefix("HTTP ")
        .and_then(|c| c.trim().parse::<u16>().ok())
    {
        return format!(
            "下载失败：{host} 返回 HTTP {code}，这个下载地址可能已失效、需要浏览器访问或有防盗链，请核对链接后重试"
        );
    }
    let speed = if bps > 0.0 {
        format!("（近期速度约 {:.0} KB/s）", bps / 1024.0)
    } else {
        String::new()
    };
    let retry_note = if retried {
        "已自动断点重连 1 次仍未恢复；"
    } else {
        ""
    };
    format!(
        "下载失败：{host} 连接缓慢或中断{speed}，{retry_note}通常是当前网络到该站点较慢或被限流。建议开启系统代理后重试，或用浏览器/下载工具手动下载该文件，再通过「从本地文件新建」导入。原始错误：{reason}"
    )
}

/// 把下载到的东西摊到 `work` 目录：zip 解压，其它（单 exe）直接复制
pub fn unpack(archive: &Path, work: &Path) -> Result<(), String> {
    std::fs::create_dir_all(work).map_err(|e| format!("创建解压目录失败：{e}"))?;
    let is_zip = archive
        .extension()
        .map(|e| e.eq_ignore_ascii_case("zip"))
        .unwrap_or(false);
    if !is_zip {
        let name = archive
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "payload.bin".to_string());
        let dest = work.join(&name);
        std::fs::copy(archive, &dest).map_err(|e| format!("复制载荷失败：{e}"))?;
        return Ok(());
    }

    let f = std::fs::File::open(archive).map_err(|e| format!("打开 zip 失败：{e}"))?;
    let mut zip = zip::ZipArchive::new(f).map_err(|e| format!("解析 zip 失败：{e}"))?;
    for i in 0..zip.len() {
        let mut entry = zip
            .by_index(i)
            .map_err(|e| format!("读取 zip 第 {i} 项失败：{e}"))?;
        // enclosed_name 会挡掉 ../ 与绝对路径（zip slip）
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        let out = work.join(&rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out).map_err(|e| format!("创建目录失败：{e}"))?;
            continue;
        }
        if let Some(dir) = out.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("创建目录失败：{e}"))?;
        }
        let mut w = std::fs::File::create(&out).map_err(|e| format!("写入失败 {out:?}：{e}"))?;
        std::io::copy(&mut entry, &mut w).map_err(|e| format!("解压写入失败：{e}"))?;
    }
    Ok(())
}

/// 在解压结果里找目标 exe（限深 3 层）。
///
/// 返回 `(路径, 是否名字精确匹配)`。匹配优先级：
/// 1. **相对路径完全一致**——清单里写 `current/rustyfiles.exe`，包里也有 `current/rustyfiles.exe`；
/// 2. 文件名一致（忽略目录）；
/// 3. 文件名一致但有多处 → 取**体积最大**的；
/// 4. 整个包里只有一个 exe → 认它并按清单名落盘。
///
/// v1.68 修复：以前只做第 2 步（拿 `file_name()` 去比**整串** `current/rustyfiles.exe`）
/// 和第 4 步。清单里带子目录的 exe 永远匹配不上，而 Velopack 这类包根部还有一个
/// 707 KB 的启动器同名 exe，`all.len() == 1` 也不成立 → 返回 None → 每个文件都
/// "上游包里没找到同名 exe，保留原文件" → 什么都没替换却报"更新完成"，
/// 下次检查照旧提示有新版（RustyFiles 1.3.2 反复更新不动的直接原因）。
pub fn locate_exe(work: &Path, exe_name: &str) -> Option<(PathBuf, bool)> {
    // v1.84：遍历统一走 `payload::collect`——`.exe` / `.msi` 用同一份后缀表，
    // 不再每个模块各写一遍（`ghimport` 那份以前只认 `.exe`，msi 项目导入后找不到程序）
    let mut all: Vec<PathBuf> = crate::payload::collect(work, 3, false);
    let want = exe_name.replace('\\', "/");
    let want_base = want.rsplit('/').next().unwrap_or(&want).to_string();

    // 1) 相对路径完全一致：最可信
    for p in &all {
        if let Ok(rel) = p.strip_prefix(work)
            && rel
                .to_string_lossy()
                .replace('\\', "/")
                .eq_ignore_ascii_case(&want)
        {
            return Some((p.clone(), true));
        }
    }

    // 2/3) 只比文件名；多处同名时取最大的那个（真身 vs 启动器）
    let hit = {
        let mut same: Vec<&PathBuf> = all
            .iter()
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().eq_ignore_ascii_case(&want_base))
                    .unwrap_or(false)
            })
            .collect();
        if same.is_empty() {
            None
        } else {
            same.sort_by_key(|p| {
                std::cmp::Reverse(std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
            });
            Some(same[0].clone())
        }
    };
    if let Some(p) = hit {
        return Some((p, true));
    }

    if all.len() == 1 {
        return Some((all.remove(0), false));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v1.67：网页通道从重定向目标里抠 tag（这是绕开匿名 API 配额的关键路径）
    #[test]
    fn tag_from_url_reads_release_tag() {
        assert_eq!(
            tag_from_url("https://github.com/Ray-lea/Argus/releases/tag/v0.9.2").as_deref(),
            Some("v0.9.2")
        );
        // 带查询串 / 锚点
        assert_eq!(
            tag_from_url("https://github.com/o/r/releases/tag/v1.0.0?foo=1#readme").as_deref(),
            Some("v1.0.0")
        );
        // tag 里的 %XX 解码（`+` 在 tag 里是合法字符，不能被当成空格）
        assert_eq!(
            tag_from_url("https://github.com/o/r/releases/tag/v1.0.0-beta%2B1").as_deref(),
            Some("v1.0.0-beta+1")
        );
        // 不是 release 页
        assert_eq!(tag_from_url("https://github.com/o/r/releases"), None);
        assert_eq!(tag_from_url("https://github.com/o/r"), None);
    }

    /// v1.67：拿不到最终 URL 时退到 `<title>Release v1.2.3 · o/r</title>`
    #[test]
    fn tag_from_body_falls_back_to_title() {
        let body =
            "<html><head><title>Release v2.3.4 \u{00b7} o/r \u{00b7} GitHub</title></head></html>";
        assert_eq!(tag_from_body(body.as_bytes()).as_deref(), Some("v2.3.4"));
        // 页面里第一条 /releases/tag/ 优先
        let body2 = "<a href=\"/o/r/releases/tag/v9.9.9\">x</a>";
        assert_eq!(tag_from_body(body2.as_bytes()).as_deref(), Some("v9.9.9"));
        // 普通仓库页（没 tag）不能瞎猜
        assert_eq!(tag_from_body(b"<title>o/r: something</title>"), None);
    }

    /// v1.85：镜像整页返回时，页面里 JS 模板 `releases/tag/*name` 排在真实链接前面，
    /// 必须先认 `<title>`，不能把模板当 tag（曾把 17 个包全判成 "*name"）。
    #[test]
    fn tag_from_body_prefers_title_over_template_noise() {
        let body = "<html><head><title>Release v2.3.4 \u{00b7} o/r \u{00b7} GitHub</title></head>\
                    <body><script>const u=\"/o/r/releases/tag/*name\";</script>\
                    <a href=\"/o/r/releases/tag/v2.3.4\">v2.3.4</a></body></html>";
        assert_eq!(tag_from_body(body.as_bytes()).as_deref(), Some("v2.3.4"));

        // 只有模板、没有真 tag：宁可返回 None，也不能吐出 `*name`
        let only_template = "<script>x=\"/o/r/releases/tag/*name\"</script>";
        assert_eq!(tag_from_body(only_template.as_bytes()), None);

        // 标题缺失时用 og:url
        let og = "<meta property=\"og:url\" content=\"/o/r/releases/tag/v7.1.0\">";
        assert_eq!(tag_from_body(og.as_bytes()).as_deref(), Some("v7.1.0"));
    }
    /// 平时忽略，避免离线环境/CI 卡住。
    /// v1.67：真网跑一遍网页通道（`cargo test web_latest_live -- --ignored --nocapture`）。
    #[test]
    #[ignore]
    fn web_latest_live() {
        let t = latest_tag_web("Ray-lea/Argus", 15_000).expect("网页通道应能拿到 tag");
        assert!(!t.is_empty() && t != "latest", "tag={t}");
        let t2 = latest_tag_web("Koimsurai/Arke", 15_000).expect("第二个仓库也应成功");
        assert!(!t2.is_empty() && t2 != "latest", "tag={t2}");
    }

    /// v1.68：清单里带子目录的 exe（`current/rustyfiles.exe`）必须能定位到。
    /// RustyFiles「反复更新却一直停在 1.3.2」的回归测试。
    #[test]
    fn locate_exe_matches_nested_and_picks_biggest() {
        // 1) 包内结构与清单完全一致
        let d = tmp_dir("locate");
        std::fs::create_dir_all(d.join("current")).unwrap();
        std::fs::write(d.join("current/rustyfiles.exe"), vec![0u8; 200]).unwrap();
        let (p, exact) = locate_exe(&d, "current/rustyfiles.exe").expect("应命中 current/");
        assert!(exact, "路径完全一致应算精确");
        assert_eq!(p, d.join("current/rustyfiles.exe"));
        let _ = std::fs::remove_dir_all(&d);

        // 2) 上游把子目录摊平了：根部同名 exe 就是真身
        let d = tmp_dir("locate-flat");
        std::fs::write(d.join("rustyfiles.exe"), vec![0u8; 300]).unwrap();
        let (p, exact) = locate_exe(&d, "current/rustyfiles.exe").expect("摊平也该命中");
        assert!(exact, "同名就算精确，不能报「上游改名」");
        assert_eq!(p, d.join("rustyfiles.exe"));
        let _ = std::fs::remove_dir_all(&d);

        // 3) 同名多处、根部没有（都在子目录）→ 取体积最大的
        let d = tmp_dir("locate-two");
        std::fs::create_dir_all(d.join("stub")).unwrap();
        std::fs::create_dir_all(d.join("current")).unwrap();
        std::fs::write(d.join("stub/rustyfiles.exe"), vec![0u8; 40]).unwrap();
        std::fs::write(d.join("current/rustyfiles.exe"), vec![0u8; 999]).unwrap();
        let (p, exact) = locate_exe(&d, "rustyfiles.exe").expect("应命中");
        assert!(exact);
        assert_eq!(
            p,
            d.join("current/rustyfiles.exe"),
            "多处同名要选体积最大的"
        );
        let _ = std::fs::remove_dir_all(&d);

        // 4) 老行为：包里只有一个 exe 且名字不同 → 认它但 exact=false
        let d = tmp_dir("locate-one");
        std::fs::write(d.join("other.exe"), vec![0u8; 10]).unwrap();
        let (p, exact) = locate_exe(&d, "y.exe").expect("单个 exe 兜底");
        assert!(!exact);
        assert_eq!(p, d.join("other.exe"));
        let _ = std::fs::remove_dir_all(&d);

        // 5) 多个 exe 且都不叫这名 → 不猜
        let d = tmp_dir("locate-none");
        std::fs::write(d.join("a.exe"), b"1").unwrap();
        std::fs::write(d.join("b.exe"), b"2").unwrap();
        assert!(locate_exe(&d, "c.exe").is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn wildcard() {
        assert!(wild_match("arke.exe", "arke.exe"));
        assert!(wild_match("Argus_*_x64.exe", "Argus_0.8.0_x64.exe"));
        assert!(!wild_match("Argus_*_x64.exe", "Argus_0.8.0_arm64.exe"));
        assert!(wild_match(
            "LightC_portable_x64_*.zip",
            "LightC_portable_x64_v2.19.4.zip"
        ));
        assert!(wild_match("*", "anything.bin"));
        assert!(!wild_match("*.zip", "a.exe"));
    }

    /// v1.46：上游改版本号导致资产名对不上时，靠"去版本号的 token"兜底
    #[test]
    fn pick_falls_back_when_only_version_changed() {
        let rel = Release {
            tag: "v0.3.32".into(),
            version: "0.3.32".into(),
            page: String::new(),
            body: String::new(),
            assets: vec![
                asset("mydouyin-0.3.32-windows-amd64.tar.gz", 90),
                asset("mydouyin-setup-0.3.32-amd64.exe", 50),
                asset("mydouyin-setup-0.3.32-arm64.exe", 49),
                asset("mydouyin_0.3.32_amd64.deb", 40),
                asset("SHA256SUMS", 1),
            ],
        };
        let hit = pick(&rel, "mydouyin-setup-0.3.31-amd64.exe", &[]).expect("应当兜底命中");
        assert_eq!(hit.name, "mydouyin-setup-0.3.32-amd64.exe");

        // 精确通配优先
        let exact = pick(&rel, "mydouyin-setup-*-amd64.exe", &[]).expect("精确命中");
        assert_eq!(exact.name, "mydouyin-setup-0.3.32-amd64.exe");

        // 名字里带数字的产品名不能被当成版本号丢掉
        let t3 = Release {
            tag: "v1.7.14".into(),
            version: "1.7.14".into(),
            page: String::new(),
            body: String::new(),
            assets: vec![
                asset("Tools3000-v1.7.14-Setup.exe", 60),
                asset("Tools3000-v1.7.14-win-x64-portable.zip", 30),
                asset("SHA256SUMS.txt", 1),
            ],
        };
        let hit = pick(&t3, "Tools3000-v1.7.13-win-x64-portable.zip", &[]).expect("应当兜底命中");
        assert_eq!(hit.name, "Tools3000-v1.7.14-win-x64-portable.zip");

        // 完全对不上的仍然返回 None（不许乱配）
        assert!(pick(&rel, "other-app-1.0-setup.exe", &[]).is_none());
        // exclude 在兜底路径里同样生效
        assert!(pick(&rel, "mydouyin-setup-0.3.31-amd64.exe", &["*arm64*".into()]).is_some());
    }

    /// v1.46：真网验证（`cargo test --release live_pick -- --ignored --nocapture`）。
    ///
    /// 用用户实测失败的那两个 release 走一遍「旧资产名 + 新 release」的匹配，
    /// 不联网的常规质检不会跑到它（`#[ignore]`）。
    #[test]
    #[ignore]
    fn live_pick_after_version_bump() {
        let cases = [
            (
                "margbug01/MyDouyin",
                "mydouyin-setup-0.3.31-amd64.exe",
                "mydouyin-setup-0.3.32-amd64.exe",
            ),
            (
                "yuan278501381/Tools3000",
                "Tools3000-v1.7.13-win-x64-portable.zip",
                "Tools3000-v1.7.14-win-x64-portable.zip",
            ),
        ];
        for (repo, old, want) in cases {
            let rel = latest(repo, None, 20_000).expect("拉 latest 失败");
            println!("{repo} → {}（{} 个资产）", rel.tag, rel.assets.len());
            let hit = pick(&rel, old, &[]).unwrap_or_else(|| panic!("{repo} 仍然匹配不到 {old}"));
            println!("  {old} → {}", hit.name);
            assert_eq!(hit.name, want, "{repo} 匹配到了别的资产");
        }
    }

    fn asset(name: &str, size: u64) -> Asset {
        Asset {
            name: name.into(),
            url: format!("https://example.invalid/{name}"),
            size,
        }
    }

    #[test]
    fn version_normalize() {
        assert_eq!(normalize_version("v0.13.0"), "0.13.0");
        assert_eq!(normalize_version("2.19.4"), "2.19.4");
        assert_eq!(normalize_version("jq-1.8.2"), "1.8.2");
        assert_eq!(normalize_version("release-2024.01.15"), "2024.01.15");
        assert_eq!(normalize_version("1.8.2-rc1"), "1.8.2-rc1");
        assert_eq!(normalize_version("nightly"), "nightly");
    }

    #[test]
    fn mirror_candidates() {
        let mirrors = vec![
            "https://ghfast.top/{url}".to_string(),
            "https://mirror.example/".to_string(),
            "  ".to_string(),
        ];
        let pub_url = "https://github.com/o/r/releases/download/v1/a.zip";
        let c = download_candidates(pub_url, &mirrors);
        // 用户配的镜像排前面，空模板被丢掉
        assert_eq!(c[0].0, format!("https://ghfast.top/{pub_url}"));
        assert!(c[0].1);
        // 没有 {url} 占位时按前缀拼
        assert!(
            c.iter()
                .any(|(u, m)| *m && u == &format!("https://mirror.example/{pub_url}"))
        );
        // v1.62：内置镜像按实测重排，最快的 fastgit.cc 排第一
        assert!(c.iter().any(|(u, m)| *m && u.contains("fastgit.cc")));
        // 最后一项必须是原始地址、且标记为非镜像
        assert_eq!(c.last().unwrap().0, pub_url);
        assert!(!c.last().unwrap().1);
        // 镜像数量有上限（每个最坏 12 s），不能无限堆
        let nmirror = c.iter().filter(|(_, m)| *m).count();
        assert!(nmirror <= 10, "镜像候选 {nmirror} 个，超过上限");
        // 不能有重复 URL
        let mut seen = std::collections::HashSet::new();
        for (u, _) in &c {
            assert!(seen.insert(u.clone()), "候选里出现重复：{u}");
        }

        // api.github.com 要带 Token，绝不走镜像
        let api_url = "https://api.github.com/repos/o/r/releases/assets/1";
        let c = download_candidates(api_url, &mirrors);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].0, api_url);
        assert!(!c[0].1);

        // 非 GitHub 域名也不需要镜像
        let other = "https://example.com/a.zip";
        assert_eq!(download_candidates(other, &mirrors).len(), 1);
    }

    /// v1.63：测速排序——快的在前、不通的按原序垫后、原始地址仍收尾。
    #[test]
    fn rank_by_probe_orders_by_measured_speed() {
        let mk = |u: &str, m: bool| (u.to_string(), m);
        let cands = vec![
            mk("a", true),
            mk("b", true),
            mk("c", true),
            mk("orig", false),
        ];
        // 第三条返回 None（探不通）
        let probes = vec![
            Some(net::Probe {
                ms: 500,
                bytes: 64 * 1024,
            }),
            Some(net::Probe {
                ms: 100,
                bytes: 64 * 1024,
            }),
            None,
        ];
        let out = rank_by_probe(cands, &probes);
        assert_eq!(out[0].0, "b", "最快的那条要排第一");
        assert_eq!(out[1].0, "a");
        assert_eq!(out[2].0, "c", "探不通的按原序垫后，仍保留兜底机会");
        assert_eq!(out[3].0, "orig", "原始地址永远收尾");
        assert!(!out[3].1);
    }

    /// 没有探测结果（镜像不足 2 条 / 包太小 / 被喊停）时顺序原样不动。
    #[test]
    fn rank_by_probe_noop_without_probes() {
        let cands = vec![("m".to_string(), true), ("orig".to_string(), false)];
        assert_eq!(rank_by_probe(cands.clone(), &[]), cands);
    }

    /// v1.64：赛跑赢家优先；没有赢家就取已落盘最多的那路；全 0 放弃。
    #[test]
    fn pick_lane_prefers_winner_then_largest() {
        // 赢家胜出，哪怕另一路更多（另一路只会在赢家定下来之前多跑几块）
        assert_eq!(pick_lane(&[300 * 1024, 400 * 1024], 0), Some(0));
        // 超时收网：赢家位是 -1，取最大的
        assert_eq!(pick_lane(&[64 * 1024, 200 * 1024], -1), Some(1));
        assert_eq!(pick_lane(&[200 * 1024, 64 * 1024], -1), Some(0));
        // 两路都没写出东西：放弃，回退普通流程
        assert_eq!(pick_lane(&[0, 0], -1), None);
        // 赢家下标越界（理论上不会）也不能 panic
        assert_eq!(pick_lane(&[7, 9], 5), Some(1));
    }

    /// v1.63：镜像测速缓存的读写与覆盖（TTL 过期要等 60 s，不在这里测）。
    #[test]
    fn speed_cache_remembers_and_overwrites() {
        cache_put("镜像 cache-test.example", 12345.0);
        assert_eq!(cache_get("镜像 cache-test.example"), Some(12345.0));
        // 不通也要记住，免得下一批再去撞同一个死镜像
        cache_put("镜像 cache-test.example", 0.0);
        assert_eq!(cache_get("镜像 cache-test.example"), Some(0.0));
        assert_eq!(cache_get("镜像 cache-test-never.example"), None);
    }

    /// v1.64 真机验证：只下前 256 KB，确认赛跑能抢到一条、改名落位、临时件清干净。
    #[test]
    #[ignore = "真机网络：只读几百 KB 验证首块赛跑"]
    fn race_first_block_real() {
        let url = "https://github.com/Koimsurai/Arke/releases/download/v0.14.2/Arke.exe";
        let cands = download_candidates(url, &[]);
        assert!(cands.len() >= 2, "应该有镜像候选");
        let d = tmp_dir("race");
        let dest = d.join("out.bin");
        let headers = [("Accept", "application/octet-stream")];
        let r = race_first_block(
            &cands,
            &headers,
            &dest,
            512 * 1024 * 1024,
            12_000,
            Halt::none(),
            &mut |_, _| {},
        );
        let (idx, got, ms) = r.expect("赛跑应该抢到一条");
        // 只断言"真的写出了东西"：落多少完全看当时网络，硬要求 256 KB
        // 会在慢链路上假失败（链路 40 KB/s 时 3 秒预算凑不出 256 KB，属正常收网）
        assert!(got > 0, "赛跑应至少落一些字节，实际 {got}");
        assert!(idx < cands.len());
        assert!(
            (1..=RACE_BUDGET_MS).contains(&ms),
            "耗时应落在预算内，实际 {ms} ms"
        );
        if got >= RACE_BYTES {
            // 真抢到了：时刻必须是"凑够 256 KB"的那一刻，不能是整个预算
            assert!(ms < RACE_BUDGET_MS, "赢家的耗时不该等于预算，实际 {ms} ms");
        }
        assert_eq!(
            std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0),
            got,
            "赢家临时件应已改名成正式分片"
        );
        let left: Vec<String> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(".race"))
            .collect();
        assert!(left.is_empty(), "临时文件没清干净：{left:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("udt-fetch-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("建临时目录");
        d
    }

    /// 能扛多路并发的极简 HTTP 服务：按 `honor_range` 决定认不认 `Range`。
    /// 返回 (base_url, 命中计数) —— 计数用来断言"真的开了 4 条连接"。
    fn serve_multi(
        body: std::sync::Arc<Vec<u8>>,
        honor_range: bool,
        times: usize,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定端口");
        let addr = l.local_addr().expect("取地址");
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let h2 = hits.clone();
        std::thread::spawn(move || {
            for _ in 0..times {
                let Ok((mut s, _)) = l.accept() else { return };
                h2.fetch_add(1, Ordering::SeqCst);
                let body = body.clone();
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 2048];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let range = text.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("range")
                            .then(|| v.trim().to_string())
                    });
                    let (code, payload, extra) = match (&range, honor_range) {
                        (Some(r), true) => {
                            let spec = r.trim_start_matches("bytes=");
                            let (a, b) = spec.split_once('-').expect("Range 形如 a-b");
                            let a: usize = a.parse().expect("起点");
                            let b: usize = if b.is_empty() {
                                body.len() - 1
                            } else {
                                b.parse().expect("终点")
                            };
                            let b = b.min(body.len() - 1);
                            (
                                206,
                                body[a..=b].to_vec(),
                                format!("Content-Range: bytes {a}-{b}/{}\r\n", body.len()),
                            )
                        }
                        _ => (200, body.to_vec(), String::new()),
                    };
                    let head = format!(
                        "HTTP/1.1 {code} OK\r\nContent-Length: {}\r\n{extra}Accept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = s.write_all(head.as_bytes());
                    let _ = s.write_all(&payload);
                    let _ = s.flush();
                });
            }
        });
        (format!("http://{addr}/blob"), hits)
    }

    /// v1.65 四路分片：段边界、段长校验、按序拼接、临时件清理，全在本地验，
    /// 不碰外网。拼错一个字节这份数据就对不上（每字节是 i % 251）。
    #[test]
    fn segmented_joins_lanes_into_original() {
        use std::sync::atomic::Ordering;
        let body: Vec<u8> = (0..20 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let len = body.len() as u64;
        let (url, hits) = serve_multi(std::sync::Arc::new(body.clone()), true, SEGS);
        let d = tmp_dir("seg");
        let dest = d.join("out.bin");
        // 假装首块赛跑已经赢下前 256 KB
        let have = 256 * 1024u64;
        std::fs::write(&dest, &body[..have as usize]).expect("写已有分片");

        let pause = std::sync::atomic::AtomicBool::new(false);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let r = segmented(
            &(url, false),
            &[],
            &dest,
            have,
            len,
            10_000,
            Halt::new(&pause, &cancel),
            &mut |_, _| {},
            SegProfile::GITHUB,
        );
        match r {
            SegOutcome::Done(n) => assert_eq!(n, len, "总长应等于资产体积"),
            _ => panic!("四路分片应该成功"),
        }
        let got = std::fs::read(&dest).expect("读回成品");
        assert_eq!(got.len(), body.len(), "成品长度不对");
        assert!(got == body, "四段拼出来的内容必须与原始数据逐字节相同");
        assert_eq!(hits.load(Ordering::SeqCst), SEGS, "应该真的开了 4 条连接");
        let left: Vec<String> = std::fs::read_dir(&d)
            .expect("列目录")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(".seg"))
            .collect();
        assert!(left.is_empty(), "分片临时件没清干净：{left:?}");
        assert_eq!(
            std::fs::read_dir(&d).unwrap().count(),
            1,
            "完工后目录里只该剩成品"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 服务端不认 Range（回 200 全量）时必须整体回退，且 `dest` 要停回原样，
    /// 否则主循环会从一个错位的长度续传，拼出坏文件。
    #[test]
    fn segmented_falls_back_when_server_ignores_range() {
        let body = vec![7u8; 12 * 1024 * 1024];
        let (url, _hits) = serve_multi(std::sync::Arc::new(body.clone()), false, SEGS);
        let d = tmp_dir("segnorange");
        let dest = d.join("out.bin");
        let have = 1024 * 1024u64;
        std::fs::write(&dest, &body[..have as usize]).expect("写已有分片");

        let pause = std::sync::atomic::AtomicBool::new(false);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let r = segmented(
            &(url, false),
            &[],
            &dest,
            have,
            body.len() as u64,
            10_000,
            Halt::new(&pause, &cancel),
            &mut |_, _| {},
            SegProfile::GITHUB,
        );
        assert!(
            matches!(r, SegOutcome::Fallback),
            "不认 Range 时必须回退单连接"
        );
        assert_eq!(
            std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0),
            have,
            "回退后 dest 必须还是原来那截分片"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn skips_when_partial_is_already_the_whole_file() {
        // "下完了但还没解压就被关掉"：体积已够，直接当完成，不再发请求
        let d = tmp_dir("skip");
        let dest = d.join("a.bin");
        std::fs::write(&dest, vec![7u8; 4096]).expect("写整包");
        let asset = Asset {
            name: "a.bin".into(),
            url: "http://127.0.0.1:1/never".into(),
            size: 4096,
        };
        let mut hint = String::new();
        let got = download_progress(
            &asset,
            &dest,
            None,
            1 << 20,
            2_000,
            &[],
            Halt::none(),
            &mut |_, h| hint = h.to_string(),
        )
        .expect("应直接返回已完成");
        assert_eq!(got, Downloaded::Done(4096));
        assert!(hint.contains("完整"), "提示要说明是已完整，实际：{hint}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 速度看门狗的判决逻辑（不真的等 5 秒，直接把窗口拨到过去）
    fn guard(secs: u64, bytes: u64, has_next: bool, base: Option<f64>) -> SpeedGuard {
        SpeedGuard {
            at: Instant::now() - std::time::Duration::from_secs(secs),
            bytes,
            has_next,
            base,
            last_bps: 0.0,
        }
    }
    const KB: f64 = 1024.0;

    /// v1.65：判据改成"跟自己比"——同一路掉到基线的 20% 以下才换
    #[test]
    fn speed_guard_verdicts() {
        // 窗口没到：不判
        let mut g = guard(1, 0, true, None);
        assert!(!g.verdict(10 << 20), "窗口没到不该判");

        // 第一个完整窗口跑出 512 KB/s：这是基线，不当场判死；窗口重开
        let mut g = guard(6, 0, true, None);
        assert!(!g.verdict(3 << 20), "首窗 512 KB/s 不该判");
        assert_eq!(
            g.base.map(|b| (b / KB).round() as i64),
            Some(512),
            "首窗速度应记为基线"
        );
        assert!(g.at.elapsed().as_secs_f64() < 1.0, "窗口应重开");

        // 同样这路下一窗只跑到 30 KB/s（基线的 6%）：判
        let mut g = guard(6, 3 << 20, true, Some(512.0 * KB));
        assert!(g.verdict((3 << 20) + 180 * 1024), "掉到基线 6% 应换源");

        // 掉到 400 KB/s（基线的 78%）：不判——这是正常的网络抖动
        let mut g = guard(6, 0, true, Some(512.0 * KB));
        assert!(!g.verdict(2400 * 1024), "基线的 78% 不该换源");

        // 本来就慢的镜像（基线 50 KB/s）掉到 20 KB/s（40%）：不判。
        // 这正是旧判据的毛病——固定 120 KB/s 会让它每 10 秒白切一次
        let mut g = guard(6, 0, true, Some(50.0 * KB));
        assert!(!g.verdict(120 * 1024), "慢镜像的相对衰减不该被误杀");

        // 但基线 50 KB/s 一路掉到 4 KB/s（8%）就该换，绝对地板 10 KB/s
        let mut g = guard(6, 0, true, Some(50.0 * KB));
        assert!(g.verdict(24 * 1024), "掉到 4 KB/s 应换源");

        // 首窗就低到没法看（5 KB/s < 20 KB/s 地板）：当场换
        let mut g = guard(6, 0, true, None);
        assert!(g.verdict(30 * 1024), "首窗 5 KB/s 应直接换");

        // 窗口里压根没动：交给读取超时，不在这儿抢裁决
        let mut g = guard(6, 0, true, None);
        assert!(!g.verdict(0), "没动不该由看门狗裁决");

        // 没有下一个候选：再慢也不折腾
        let mut last = guard(6, 0, false, None);
        assert!(!last.verdict(1024), "最后一路不换");
    }

    /// v1.43：star 数的解析（离线单测，不联网）
    #[test]
    fn repo_stat_parses_stargazers() {
        let body = br#"{"full_name":"ray-lea/argus","stargazers_count":12345,"forks_count":42}"#;
        let st = parse_repo_stat(body, "ray-lea/argus").expect("应能解析");
        assert_eq!(st.stars, 12345);
        // 少字段要报错，而不是静静显示 0
        assert!(parse_repo_stat(br#"{"full_name":"x/y"}"#, "x/y").is_err());
        assert!(parse_repo_stat(b"{not json", "x/y").is_err());
    }

    #[test]
    fn failed_download_leaves_no_half_file() {
        // 连不上：全部候选失败 → 分片删掉（续传只保"进程被杀"，不保"下载失败"）
        let d = tmp_dir("fail");
        let dest = d.join("b.bin");
        std::fs::write(&dest, vec![1u8; 1024]).expect("写分片");
        let asset = Asset {
            name: "b.bin".into(),
            url: "http://127.0.0.1:1/never".into(),
            size: 0,
        };
        let e = download_progress(
            &asset,
            &dest,
            None,
            1 << 20,
            1_000,
            &[],
            Halt::none(),
            &mut |_, _| {},
        )
        .expect_err("连不上必须报错");
        assert!(e.starts_with("下载失败"), "错误信息前缀：{e}");
        assert!(!dest.exists(), "失败后不该留下半截文件");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// v1.42 暂停 / 继续的端到端验证：本地慢速 HTTP 服务 + 真 Range。
    ///
    /// 断言三件事：①暂停后**分片还在**且长度等于停手时的字节数；
    /// ②再跑一次就能接着下完，内容与原始载荷逐字节一致；③续传请求真的带了 `Range`。
    #[test]
    fn pause_then_resume_continues_from_partial() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};

        let body: Vec<u8> = (0..400_000u32).map(|i| (i % 251) as u8).collect();
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定端口");
        let addr = l.local_addr().expect("取地址");
        let seen: std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let body2 = body.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { break };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let range = req
                    .lines()
                    .find(|x| x.to_ascii_lowercase().starts_with("range:"))
                    .map(|x| x.trim().to_string());
                seen2.lock().map(|mut v| v.push(range.clone())).ok();
                let start = range
                    .as_deref()
                    .and_then(|r| r.split('=').nth(1))
                    .and_then(|v| v.split('-').next())
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0)
                    .min(body2.len());
                let part = &body2[start..];
                let code = if start > 0 {
                    "206 Partial Content"
                } else {
                    "200 OK"
                };
                let head = format!(
                    "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    part.len()
                );
                if s.write_all(head.as_bytes()).is_err() {
                    continue;
                }
                for c in part.chunks(16 * 1024) {
                    if s.write_all(c).is_err() {
                        break;
                    }
                    let _ = s.flush();
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        });

        let d = tmp_dir("pause");
        let dest = d.join("p.bin");
        let asset = Asset {
            name: "p.bin".into(),
            url: format!("http://{addr}/p.bin"),
            size: body.len() as u64,
        };
        let pause = AtomicBool::new(false);
        let cancel = AtomicBool::new(false);
        let half = body.len() as u64 / 2;
        let pw = &pause;
        let first = download_progress(
            &asset,
            &dest,
            None,
            1 << 20,
            5_000,
            &[],
            Halt::new(&pause, &cancel),
            &mut |n, _| {
                if n >= half {
                    pw.store(true, Ordering::Relaxed);
                }
            },
        )
        .expect("暂停不是错误");
        let got = match first {
            Downloaded::Paused(n) => n,
            other => panic!("第一轮应是暂停，实际 {other:?}"),
        };
        assert!(got > 0 && got < body.len() as u64, "应是半截：{got}");
        assert_eq!(
            std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0),
            got,
            "暂停后分片必须留在磁盘上，长度等于停手时的字节数"
        );

        // 点"继续"：同一份分片 + 新一次请求
        pause.store(false, Ordering::Relaxed);
        let second = download_progress(
            &asset,
            &dest,
            None,
            1 << 20,
            5_000,
            &[],
            Halt::new(&pause, &cancel),
            &mut |_, _| {},
        )
        .expect("续传应成功");
        assert_eq!(second, Downloaded::Done(body.len() as u64));
        assert_eq!(
            std::fs::read(&dest).expect("读回"),
            body,
            "续传后内容必须完整"
        );
        let ranges = seen.lock().map(|v| v.clone()).unwrap_or_default();
        assert!(
            ranges
                .iter()
                .flatten()
                .any(|r| r == &format!("Range: bytes={got}-")),
            "续传必须带 Range: bytes={got}-，实际 {ranges:?}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    // ---- v1.92 C/D：第三方直链分片 + 低速/断连重连 --------------------------------

    #[test]
    fn seg_profile_picks_direct_only_for_single_non_mirror() {
        let direct = vec![("https://x.test/a.zip".to_string(), false)];
        assert!(
            matches!(seg_profile_for(&direct), p if p.min_remain == 1024 * 1024),
            "单条非镜像直链用激进档"
        );
        let gh = vec![
            ("https://mirror.test/a.zip".to_string(), true),
            ("https://github.com/o/r/a.zip".to_string(), false),
        ];
        assert!(
            matches!(seg_profile_for(&gh), p if p.min_remain == 8 * 1024 * 1024),
            "多候选（镜像链）维持保守档"
        );
        // 只有一条但被标成镜像（理论上不会出现）也走保守档
        let one_mirror = vec![("https://m.test/a.zip".to_string(), true)];
        assert!(matches!(
            seg_profile_for(&one_mirror),
            p if p.min_remain == 8 * 1024 * 1024
        ));
    }

    #[test]
    fn host_of_url_strips_scheme_path_and_userinfo() {
        assert_eq!(
            host_of_url("https://geekuninstaller.com/geek.zip"),
            "geekuninstaller.com"
        );
        assert_eq!(
            host_of_url("http://user:pw@127.0.0.1:7897/a"),
            "127.0.0.1:7897"
        );
        assert_eq!(host_of_url("not-a-url"), "not-a-url");
    }

    #[test]
    fn direct_failure_message_distinguishes_transport_and_http() {
        let transport = direct_failure_message(
            "https://geekuninstaller.com/geek.zip",
            "读取响应失败（WinHTTP 12002，请求超时）",
            11.0 * 1024.0,
            true,
        );
        assert!(transport.starts_with("下载失败"));
        assert!(transport.contains("geekuninstaller.com"));
        assert!(transport.contains("代理"));
        assert!(transport.contains("重连 1 次"));
        assert!(transport.contains("11 KB/s"), "应带实测速度：{transport}");

        let http = direct_failure_message("https://x.test/a.zip", "HTTP 404", 0.0, false);
        assert!(http.contains("HTTP 404"));
        assert!(http.contains("失效"));
        assert!(!http.contains("代理"), "明确 HTTP 错误不该建议代理：{http}");

        let no_retry = direct_failure_message("https://x.test/a.zip", "连接被重置", 0.0, false);
        assert!(!no_retry.contains("重连 1 次"));
        assert!(no_retry.contains("代理"));
    }

    /// v1.92 C：5 MB 量级的小文件直链（单候选、非镜像）也应走 4 路 Range 分片。
    /// 用连接数 == 4 区分"真分片"与"回退单连接"；dest 预先不存在（have=0、不经过赛跑
    /// 预写），同时回归"从零分片拼接时必须 create 成品文件"的缺陷。
    #[test]
    fn direct_small_file_download_uses_four_segments() {
        use std::sync::atomic::Ordering;
        let body: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let (url, hits) = serve_multi(std::sync::Arc::new(body.clone()), true, 8);
        let d = tmp_dir("direct-seg");
        let dest = d.join("geek.zip");
        let asset = Asset {
            name: "geek.zip".into(),
            url,
            size: body.len() as u64,
        };
        let got = download_progress(
            &asset,
            &dest,
            None,
            1 << 30,
            15_000,
            &[],
            Halt::none(),
            &mut |_, _| {},
        )
        .expect("小文件直链应下载成功");
        assert_eq!(got, Downloaded::Done(body.len() as u64));
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            body,
            "分片拼接必须逐字节一致"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 4, "应真的开 4 条 Range 连接");
        let left: Vec<String> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(".seg"))
            .collect();
        assert!(left.is_empty(), "分片临时件没清干净：{left:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 前 `drops` 个连接读完请求后不回响应直接关闭（模拟连接被重置/超时），
    /// 之后正常返回完整 body（支持 Range）。返回 (url, 已接受连接数)。
    fn serve_drop_first(
        body: std::sync::Arc<Vec<u8>>,
        drops: usize,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定端口");
        let addr = l.local_addr().expect("取地址");
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let h2 = hits.clone();
        std::thread::spawn(move || {
            let mut n = 0usize;
            for s in l.incoming() {
                let Ok(mut s) = s else { break };
                n += 1;
                h2.fetch_add(1, Ordering::SeqCst);
                let drop_this = n <= drops;
                let body = body.clone();
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 2048];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(k) => buf.extend_from_slice(&chunk[..k]),
                        }
                    }
                    if drop_this {
                        // 不回任何响应直接 drop(s)：客户端拿到传输层错误（Err 分支）
                        return;
                    }
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let range = text.lines().find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("range")
                            .then(|| v.trim().to_string())
                    });
                    let (code, payload, extra) = match range {
                        Some(r) => {
                            let spec = r.trim_start_matches("bytes=");
                            let (a, b) = spec.split_once('-').expect("Range 形如 a-b");
                            let a: usize = a.parse().expect("起点");
                            let b: usize = if b.is_empty() {
                                body.len() - 1
                            } else {
                                b.parse().expect("终点")
                            };
                            let b = b.min(body.len() - 1);
                            (
                                206u16,
                                body[a..=b].to_vec(),
                                format!("Content-Range: bytes {a}-{b}/{}\r\n", body.len()),
                            )
                        }
                        None => (200, body.to_vec(), String::new()),
                    };
                    let head = format!(
                        "HTTP/1.1 {code} OK\r\nContent-Length: {}\r\n{extra}Accept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = s.write_all(head.as_bytes());
                    let _ = s.write_all(&payload);
                    let _ = s.flush();
                });
            }
        });
        (format!("http://{addr}/blob"), hits)
    }

    /// v1.92 D：直链传输层失败时自动同 URL 重连一次；仍失败则给人话错误且不无限重试。
    #[test]
    fn direct_transport_failure_retries_once_then_explains() {
        use std::sync::atomic::Ordering;
        let body = std::sync::Arc::new(vec![7u8; 4096]);
        // 所有连接都在响应前被断开
        let (url, hits) = serve_drop_first(body, usize::MAX);
        let d = tmp_dir("direct-drop");
        let dest = d.join("a.zip");
        let asset = Asset {
            name: "a.zip".into(),
            url,
            size: 0,
        };
        let e = download_progress(
            &asset,
            &dest,
            None,
            1 << 20,
            3_000,
            &[],
            Halt::none(),
            &mut |_, _| {},
        )
        .expect_err("持续断连必须报错");
        assert!(e.starts_with("下载失败"), "前缀：{e}");
        assert!(e.contains("代理"), "应给出代理/手动下载建议：{e}");
        assert!(e.contains("重连 1 次"), "应说明已自动重连：{e}");
        let n = hits.load(Ordering::SeqCst);
        assert!(
            (1..=4).contains(&n),
            "应只重连有限次（底层可能内部重试），实际连接 {n}"
        );
        assert!(!dest.exists(), "失败后应清理分片");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// v1.92 D：第一次连接被断开、第二次恢复时，自动重连应能把文件下完整。
    #[test]
    fn direct_transport_drop_then_reconnect_succeeds() {
        use std::sync::atomic::Ordering;
        let body: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let (url, hits) = serve_drop_first(std::sync::Arc::new(body.clone()), 1);
        let d = tmp_dir("direct-recover");
        let dest = d.join("b.zip");
        // 100 KB < 直链分片门槛 1 MB，分片阶段直接跳过，只走主循环单连接
        let asset = Asset {
            name: "b.zip".into(),
            url,
            size: body.len() as u64,
        };
        let got = download_progress(
            &asset,
            &dest,
            None,
            1 << 20,
            5_000,
            &[],
            Halt::none(),
            &mut |_, _| {},
        )
        .expect("首次断连后自动重连应成功");
        assert_eq!(got, Downloaded::Done(body.len() as u64));
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert!(
            hits.load(Ordering::SeqCst) >= 2,
            "应至少有首次失败 + 重连两次连接"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 对每个请求返回固定状态码（用于 404 等明确 HTTP 错误）。
    fn serve_status(code: u16) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定端口");
        let addr = l.local_addr().expect("取地址");
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let h2 = hits.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { break };
                h2.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 2048];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(k) => buf.extend_from_slice(&chunk[..k]),
                        }
                    }
                    let reason = if code == 404 { "Not Found" } else { "Error" };
                    let head = format!(
                        "HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = s.write_all(head.as_bytes());
                    let _ = s.flush();
                });
            }
        });
        (format!("http://{addr}/missing.zip"), hits)
    }

    /// v1.92 D：明确的 HTTP 404 不做同 URL 重连（重试无意义），错误文案指向地址失效。
    #[test]
    fn direct_http_404_is_not_retried() {
        use std::sync::atomic::Ordering;
        let (url, hits) = serve_status(404);
        let d = tmp_dir("direct-404");
        let dest = d.join("c.zip");
        let asset = Asset {
            name: "c.zip".into(),
            url,
            size: 0,
        };
        let e = download_progress(
            &asset,
            &dest,
            None,
            1 << 20,
            3_000,
            &[],
            Halt::none(),
            &mut |_, _| {},
        )
        .expect_err("404 必须报错");
        assert!(e.contains("HTTP 404"), "{e}");
        assert!(!e.contains("代理"), "HTTP 错误不该建议代理：{e}");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "404 不应自动重连");
        let _ = std::fs::remove_dir_all(&d);
    }
}
