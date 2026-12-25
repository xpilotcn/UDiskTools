//! 远程软件源：拉取 `appsource.json`（FR-13），带 ETag 条件请求与离线缓存。
//!
//! 数据流：`GET …/appsource.json` → 解析成 `Catalog` → 写 `data/appsource.cache.json`
//! 与 `data/appsource.meta.json`（ETag / 拉取时间 / URL）。下次带 `If-None-Match`，
//! 304 直接用缓存；网络不通也用缓存，并在界面标注"这是 <时间> 的缓存"。

use crate::model::Catalog;
use crate::net;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 默认源：仓库的 contents API（FR-13.4）。公开库可换成 raw 地址。
///
/// v1.88 修正：不再钉死 `?ref=main`——本仓库的默认分支是 `master`，钉死 main 会 404
/// 并一路降级到缓存。不写 ref 时 GitHub 按默认分支取，改分支名（master↔main）不用改代码。
pub const DEFAULT_URL: &str =
    "https://api.github.com/repos/xpilotcn/UDiskTools/contents/appsource.json";

/// 源元信息（`data/appsource.meta.json`）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Meta {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub etag: String,
    #[serde(default)]
    pub fetched_at: String,
    #[serde(default)]
    pub bytes: usize,
}

/// 一次拉取的结果
pub struct Refresh {
    pub catalog: Catalog,
    /// 内容来自本地缓存（304 或网络失败）；T3/T4 会据此决定是否允许自动替换
    #[allow(dead_code)]
    pub from_cache: bool,
    /// 给界面看的一句话
    pub note: String,
    pub meta: Meta,
}

pub fn cache_path(root: &Path) -> PathBuf {
    root.join("data").join("appsource.cache.json")
}

pub fn meta_path(root: &Path) -> PathBuf {
    root.join("data").join("appsource.meta.json")
}

pub fn load_meta(root: &Path) -> Meta {
    let Ok(b) = std::fs::read(meta_path(root)) else {
        return Meta::default();
    };
    serde_json::from_slice(&b).unwrap_or_default()
}

/// FR-05.21 / 5.6 的 L2：按包的 `readme` 引用拉一个 Markdown 文档。
/// 走 contents API + `vnd.github.raw`（私有库需要 PAT，与源文件同一套凭据）。
pub fn fetch_doc(root: &Path, repo: &str, path: &str) -> Result<String, String> {
    if repo.trim().is_empty() {
        return Err("这个包没有声明上游仓库，无法加载源内说明".to_string());
    }
    let path = path.trim_start_matches('/');
    // v1.88：不写 `?ref=`，按仓库默认分支取（上游有的用 master、有的用 main）
    let url = format!("https://api.github.com/repos/{repo}/contents/{path}");
    let token = crate::cred::load_token(root);
    let auth = token.map(|t| format!("Bearer {t}"));
    let mut headers: Vec<(&str, &str)> = vec![("Accept", "application/vnd.github.raw")];
    if let Some(a) = &auth {
        headers.push(("Authorization", a.as_str()));
    }
    let resp = net::get(&url, &headers, 20_000)?;
    match resp.status {
        200 => String::from_utf8(resp.body).map_err(|e| format!("说明不是 UTF-8 文本：{e}")),
        401 | 403 => Err("私有库需要 GitHub Token（在更新面板填写）".to_string()),
        404 => Err(format!("上游没有这个文件：{path}")),
        c => Err(format!("HTTP {c}")),
    }
}

// ---------------------------------------------------------------- README 自动探测（v1.35）

/// 单份说明的大小上限。真实 README 极少超过 100 KB，几百 KB 的多半塞了
/// base64 图片或超长表格，全量渲染只会把详情抽屉拖到滚不动，所以到顶就截断。
pub const DOC_MAX_BYTES: usize = 256 * 1024;

/// 简中标记（越靠前越确定）
const ZH_SIMPLE: &[&str] = &[
    "zh-cn", "zh_cn", "zh-hans", "zh_hans", "zhcn", "chinese", "chs", "cn", "简体", "中文",
];
/// 繁中标记
const ZH_TRAD: &[&str] = &[
    "zh-tw", "zh_tw", "zh-hk", "zh_hk", "zh-hant", "zh_hant", "hant", "繁体", "繁體", "cht",
];

/// 只看 `README` 后面那截（语言标记 + 扩展名），避免被 "readme" 本身的字母干扰。
fn zh_kind(name_lower: &str) -> Option<(i32, bool)> {
    let stem = name_lower.strip_prefix("readme").unwrap_or(name_lower);
    if ZH_SIMPLE.iter().any(|m| stem.contains(m)) {
        return Some((120, true));
    }
    if ZH_TRAD.iter().any(|m| stem.contains(m)) {
        return Some((100, true));
    }
    // 只写 zh 不写简繁的，实测多数是简体
    if stem.contains("zh") {
        return Some((110, true));
    }
    None
}

/// 从仓库根目录的文件名里挑一个最像"我们要的 README"的。
///
/// 多语言项目的写法没有统一约定，实测见过 `README.zh-CN.md` / `README_zh.md` /
/// `README-cn.md` / `README.chinese.md` / `readme.zh_hans.md` 五种，所以不认死名字：
/// 只要以 `readme` 开头，就按「中文标记 + 后缀可读性」打分，中文永远压过英文。
///
/// 返回 `(文件名, 是否中文)`。
pub fn pick_readme(names: &[String]) -> Option<(String, bool)> {
    let mut best: Option<(i32, usize, String, bool)> = None;
    for name in names {
        let lower = name.to_ascii_lowercase();
        if !lower.starts_with("readme") {
            continue;
        }
        let ext = if lower.ends_with(".md") || lower.ends_with(".markdown") {
            20
        } else if lower.ends_with(".rst") {
            10
        } else if lower.ends_with(".txt") || lower.ends_with(".text") {
            5
        } else {
            // 没扩展名的 `README` 也是纯文本
            8
        };
        let (lang, zh) = zh_kind(&lower).unwrap_or((0, false));
        let score = lang + ext;
        let cand = (score, name.len(), name.clone(), zh);
        // 同分取名字更短的（更像主 README），再按字典序稳定
        let better = match &best {
            None => true,
            Some((bs, bl, bn, _)) => {
                score > *bs
                    || (score == *bs && (name.len() < *bl || (name.len() == *bl && name < bn)))
            }
        };
        if better {
            best = Some(cand);
        }
    }
    best.map(|(_, _, n, zh)| (n, zh))
}

/// 文件名里的非 ASCII / 空格按百分号编码（README 名基本是纯 ASCII，这里只是兜底）
fn encode_path(name: &str) -> String {
    let mut out = String::new();
    for b in name.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 把响应体转成文本并按上限截断。返回 `(文本, 是否截断)`。
fn clip_doc(body: &[u8]) -> (String, bool) {
    let cut = body.len() > DOC_MAX_BYTES;
    let slice = if cut { &body[..DOC_MAX_BYTES] } else { body };
    // 截断点可能落在多字节字符中间，往回退到合法的 char 边界
    let mut end = slice.len();
    while end > 0 && std::str::from_utf8(&slice[..end]).is_err() {
        end -= 1;
    }
    let text = match std::str::from_utf8(&slice[..end]) {
        Ok(s) => s.to_string(),
        // 非 UTF-8（老项目里有 GBK 的 README）：能读多少读多少，别整个失败
        Err(_) => String::from_utf8_lossy(&slice[..end]).to_string(),
    };
    (text, cut)
}

/// v1.35：源里没写 `readme` 时，直接从上游仓库根目录找 README 拉正文。
///
/// 请求数是 2：先列目录（只要文件名，不下载正文），再从选中的那个文件名拉 raw。
/// 仓库一个 README 都没有时退回仓库简介（`/repos/{repo}` 的 `description`），
/// 保证点"获取"总能拿到点东西，而不是一句错误。
///
/// 返回 `(正文, 来源标注)`，标注形如 `README.zh-CN.md` / `README.md（仓库没有中文版）`。
pub fn fetch_readme_auto(root: &Path, repo: &str) -> Result<(String, String), String> {
    let repo = repo.trim().trim_matches('/');
    if repo.is_empty() {
        return Err("这个包没有登记上游 GitHub 仓库，拉不到 README".to_string());
    }
    let token = crate::cred::load_token(root);
    let auth = token.map(|t| format!("Bearer {t}"));
    let mut json_headers: Vec<(&str, &str)> = vec![
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];
    if let Some(a) = &auth {
        json_headers.push(("Authorization", a.as_str()));
    }

    // ① 列根目录
    // v1.36：超时故意收短（列目录 8 s / 拉正文 12 s）。这两步只是为了"把最新说明补上"，
    // 本地已经有一份可直接用，没必要让慢网把抽屉卡在那儿等——超时就快速失败、用本地的。
    let list_url = format!("https://api.github.com/repos/{repo}/contents/");
    let resp = net::get(&list_url, &json_headers, 8_000)?;
    match resp.status {
        200 => {}
        404 => return Err(format!("上游仓库不存在或已改名：{repo}")),
        401 | 403 => {
            return Err("私有库或匿名额度用尽，需要 GitHub Token（更新面板里填）".to_string());
        }
        c => return Err(format!("列目录失败：HTTP {c}")),
    }
    let items: Vec<serde_json::Value> =
        serde_json::from_slice(&resp.body).map_err(|e| format!("仓库目录不是预期的 JSON：{e}"))?;
    let files: Vec<String> = items
        .iter()
        .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("file"))
        .filter_map(|v| v.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .collect();

    // ② 有 README 就拉正文
    if let Some((name, zh)) = pick_readme(&files) {
        let mut raw_headers: Vec<(&str, &str)> = vec![("Accept", "application/vnd.github.raw")];
        if let Some(a) = &auth {
            raw_headers.push(("Authorization", a.as_str()));
        }
        let raw_url = format!(
            "https://api.github.com/repos/{repo}/contents/{}",
            encode_path(&name)
        );
        let r2 = net::get(&raw_url, &raw_headers, 12_000)?;
        if r2.status != 200 {
            return Err(format!("读取 {name} 失败：HTTP {}", r2.status));
        }
        let (text, cut) = clip_doc(&r2.body);
        if text.trim().is_empty() {
            return Err(format!("{name} 是空文件"));
        }
        // 标注只写文件名 + 是否截断，不猜"有没有中文版"：
        // 有的项目中英混在一个 README 里（Tools3000 就是），按正文中文比例判断会误报。
        let mut note = name;
        if !zh {
            note.push_str("（英文名）");
        }
        if cut {
            note.push_str("（原文过长已截断）");
        }
        return Ok((text, note));
    }

    // ③ 没有 README：退回仓库简介
    let r3 = net::get(
        &format!("https://api.github.com/repos/{repo}"),
        &json_headers,
        20_000,
    )?;
    if r3.status == 200
        && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&r3.body)
        && let Some(d) = v.get("description").and_then(|d| d.as_str())
        && !d.trim().is_empty()
    {
        let text = format!(
            "# {}\n\n{}\n\n> 这个仓库没有 README，上面是仓库简介。点「来源页」看项目主页。\n",
            repo,
            d.trim()
        );
        return Ok((text, "仓库简介（没有 README）".to_string()));
    }
    Err(format!("{repo} 既没有 README，也没填仓库简介"))
}

/// v1.83：只取仓库简介（`GET /repos/{repo}` 的 `description`）。
///
/// 给「更新完一个包顺手刷新它的简介」用：更新链路本来就在跟这个仓库打交道，
/// 多一次轻请求换简介常新（上游改了 tagline，卡片跟着变）。
/// 一切失败都返回 `None`——简介是锦上添花，不能因为它让更新报错、也不能把
/// 用户写在清单里的简介抹成空串（上游没填 description 时保持原样）。
pub fn repo_description(root: &Path, repo: &str) -> Option<String> {
    let repo = repo.trim().trim_matches('/');
    if repo.split('/').count() != 2 {
        return None;
    }
    let token = crate::cred::load_token(root);
    let auth = token.map(|t| format!("Bearer {t}"));
    let mut headers: Vec<(&str, &str)> = vec![
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];
    if let Some(a) = &auth {
        headers.push(("Authorization", a.as_str()));
    }
    // 超时压到 8 s：这一步在更新收尾之后跑，慢网不该让任务卡片多挂十几秒
    let r = net::get(
        &format!("https://api.github.com/repos/{repo}"),
        &headers,
        8_000,
    )
    .ok()?;
    if r.status != 200 {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&r.body).ok()?;
    let d = v.get("description").and_then(|d| d.as_str())?.trim();
    if d.is_empty() {
        None
    } else {
        Some(d.to_string())
    }
}

/// 读取缓存：只有缓存记录里的源地址与当前一致、且内容通过结构校验才算数。
/// 否则会把"别的源"或"上次误写入的垃圾"当成这个源的结果（两种都实测踩到过）。
fn load_cache(root: &Path, url: &str) -> Option<Catalog> {
    let meta = load_meta(root);
    if meta.url != url {
        return None;
    }
    let b = std::fs::read(cache_path(root)).ok()?;
    match parse_catalog(&b) {
        Ok(c) => Some(c),
        Err(e) => {
            crate::log::warn(format!("源缓存不可用：{e}"));
            None
        }
    }
}

/// 缓存里最近一次成功拉取的时间（给界面标注用）
pub fn cache_age_note(root: &Path) -> Option<String> {
    let m = load_meta(root);
    if m.fetched_at.is_empty() {
        None
    } else {
        Some(format!("源数据为 {} 的缓存", m.fetched_at))
    }
}

fn is_github_contents(url: &str) -> bool {
    url.contains("api.github.com") && url.contains("/contents/")
}

/// 一次底层请求：按需补上 GitHub 专用头、凭据与 ETag。
fn get_source(
    url: &str,
    token: Option<&str>,
    etag: Option<&str>,
    timeout_ms: u32,
) -> Result<net::Response, String> {
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if is_github_contents(url) {
        // 私有库必须走 contents API + raw 媒体类型（FR-13.4）
        headers.push(("Accept", "application/vnd.github.raw"));
        headers.push(("X-GitHub-Api-Version", "2022-11-28"));
    }
    let auth = token.map(|t| format!("Bearer {t}"));
    if let Some(a) = &auth {
        headers.push(("Authorization", a.as_str()));
    }
    if let Some(e) = etag
        && !e.is_empty()
    {
        headers.push(("If-None-Match", e));
    }
    net::get(url, &headers, timeout_ms)
}

fn host_of(url: &str) -> String {
    url.split("://")
        .nth(1)
        .and_then(|s| s.split('/').next())
        .unwrap_or(url)
        .to_string()
}

/// NFR-16 的 raw 兜底：`api.github.com/repos/{o}/{r}/contents/{path}?ref={ref}`
/// 换成 `raw.githubusercontent.com/{o}/{r}/{ref}/{path}`。
///
/// 两条通道互相独立：公开库里 API 会按 IP 限流（403/429），raw 不吃 API 配额；
/// 而私有库 raw 需要 `?token=`，所以 raw 只当兜底，不替代 API。
pub fn raw_fallback(url: &str) -> Option<String> {
    let rest = url.split("api.github.com/repos/").nth(1)?;
    let (owner_repo, tail) = rest.split_once("/contents/")?;
    if owner_repo.is_empty() || tail.is_empty() {
        return None;
    }
    let (path, refname) = match tail.split_once("?ref=") {
        Some((p, r)) => (p, r.split('&').next().unwrap_or("main")),
        None => (tail, "main"),
    };
    let refname = if refname.trim().is_empty() {
        "main"
    } else {
        refname
    };
    Some(format!(
        "https://raw.githubusercontent.com/{owner_repo}/{refname}/{path}"
    ))
}

/// 拉取远程源；`token` 用于私有库（Authorization: Bearer）
///
/// NFR-16：单个地址最多试 2 次（失败/5xx/429 才重试，401/403/404 重试没用）；
/// 主地址（GitHub contents API）整体失败或 404 时，再试一次 raw 直链兜底。
pub fn refresh(
    root: &Path,
    url: &str,
    token: Option<&str>,
    timeout_ms: u32,
) -> Result<Refresh, String> {
    let url = if url.trim().is_empty() {
        DEFAULT_URL
    } else {
        url.trim()
    };
    let cached_meta = load_meta(root);

    let mut candidates: Vec<String> = vec![url.to_string()];
    if let Some(raw) = raw_fallback(url)
        && raw != url
    {
        candidates.push(raw);
    }

    let mut last_err = String::from("未知错误");
    let mut attempts_note: Vec<String> = Vec::new();
    let mut got: Option<(String, net::Response)> = None;

    'cand: for cand in &candidates {
        for attempt in 1..=2u32 {
            let etag = if cached_meta.url == *cand {
                Some(cached_meta.etag.as_str())
            } else {
                None
            };
            match get_source(cand, token, etag, timeout_ms) {
                Ok(r) => {
                    // 限流与服务端故障值得重试；401/403/404 是权限/地址问题，重试没有意义
                    let retriable = r.status >= 500 || r.status == 429;
                    if retriable && attempt < 2 {
                        attempts_note.push(format!("{} 返回 HTTP {}", host_of(cand), r.status));
                        std::thread::sleep(std::time::Duration::from_millis(400));
                        continue;
                    }
                    got = Some((cand.clone(), r));
                    break 'cand;
                }
                Err(e) => {
                    last_err = e.clone();
                    if attempt < 2 {
                        attempts_note.push(format!("{} 连接失败，重试", host_of(cand)));
                        std::thread::sleep(std::time::Duration::from_millis(400));
                    }
                }
            }
        }
    }

    let Some((used, resp)) = got else {
        let why = if attempts_note.is_empty() {
            last_err.clone()
        } else {
            format!("{last_err}（{}）", attempts_note.join("；"))
        };
        return match load_cache(root, url) {
            Some(c) => Ok(Refresh {
                catalog: c,
                from_cache: true,
                note: format!(
                    "拉取失败（{why}），已使用本地缓存{}",
                    match cache_age_note(root) {
                        Some(s) => format!("：{s}"),
                        None => String::new(),
                    }
                ),
                meta: cached_meta,
            }),
            None => Err(format!("拉取失败且无本地缓存：{why}")),
        };
    };
    let url = used.as_str();

    match resp.status {
        304 => {
            let cat = load_cache(root, url).ok_or_else(|| {
                "服务端返回 304，但本地缓存缺失或不可用（可能是别的源或已损坏），请删除 data/appsource.meta.json 后重试".to_string()
            })?;
            Ok(Refresh {
                catalog: cat,
                from_cache: true,
                note: "源未变化（304），使用本地缓存".to_string(),
                meta: cached_meta,
            })
        }
        200..=299 => match parse_catalog(&resp.body) {
            Ok(cat) => {
                let meta = Meta {
                    url: url.to_string(),
                    etag: resp.header("etag").unwrap_or_default(),
                    fetched_at: crate::model::now_local_iso(),
                    bytes: resp.body.len(),
                };
                // 落盘：先缓存正文，再写元信息
                if let Err(e) = write_cache(root, &resp.body, &meta) {
                    crate::log::warn(format!("源缓存写入失败：{e}"));
                }
                let note = format!(
                    "已拉取远程源：{} 个分类 / {} 个包（{} 字节，HTTP {}）",
                    cat.categories.len(),
                    cat.packages.len(),
                    meta.bytes,
                    resp.status
                );
                Ok(Refresh {
                    catalog: cat,
                    from_cache: false,
                    note,
                    meta,
                })
            }
            // 内容不是合法的源：不写缓存，有旧缓存就退回旧的
            Err(e) => match load_cache(root, url) {
                Some(c) => Ok(Refresh {
                    catalog: c,
                    from_cache: true,
                    note: format!("{e}；已降级使用上次缓存的源"),
                    meta: cached_meta,
                }),
                None => Err(e),
            },
        },
        401 | 403 | 404 => {
            // GitHub 对"私有库 + 无凭据"返回 404 而不是 401（防仓库探测），两者都要提示 PAT
            let hint = if token.is_some() {
                "凭据无效或权限不足（需要该仓库 Contents: Read），请重新填写 PAT"
            } else if resp.status == 404 {
                "源不存在或无权限（私有库在未配置 PAT 时返回 404），请检查地址或填写 GitHub PAT"
            } else {
                "该源需要凭据（私有库），请先填写 GitHub PAT"
            };
            match load_cache(root, url) {
                Some(c) => Ok(Refresh {
                    catalog: c,
                    from_cache: true,
                    note: format!("HTTP {}：{hint}；已降级使用缓存", resp.status),
                    meta: cached_meta,
                }),
                None => Err(format!("HTTP {}：{hint}", resp.status)),
            }
        }
        s => match load_cache(root, url) {
            Some(c) => Ok(Refresh {
                catalog: c,
                from_cache: true,
                note: format!("HTTP {s}，已使用本地缓存"),
                meta: cached_meta,
            }),
            None => Err(format!(
                "HTTP {s}：{}",
                String::from_utf8_lossy(&resp.body[..resp.body.len().min(200)])
            )),
        },
    }
}

/// FR-13.12（v1.33）：多源合并的结果
pub struct Merge {
    pub catalog: Catalog,
    /// 每个包来自哪个源（只有附加源补进来的才有；主源的包不登记）
    pub origins: std::collections::HashMap<String, String>,
    /// 附加源的逐条结果，给界面/CLI 显示
    pub notes: Vec<String>,
    /// 主源的一句话
    pub note: String,
    /// 主源的 ETag / 拉取时间等元信息
    pub meta: Meta,
}

/// 把 `other` 里主源没有的包追加进 `base`；返回追加条数。
///
/// **冲突语义（FR-13.12）**：同 id 一律保留 `base`（高优先级），附加源不覆盖；
/// 附加源独有的分类按 id 补进来，同名不同 id 的分类不合并（宁可多一个，不乱猜）。
pub fn merge_catalogs(
    base: &mut Catalog,
    other: &Catalog,
    host: &str,
    origins: &mut std::collections::HashMap<String, String>,
) -> usize {
    let mut added = 0;
    for c in &other.categories {
        if !base.categories.iter().any(|x| x.id == c.id) {
            base.categories.push(c.clone());
        }
    }
    for p in &other.packages {
        if base.packages.iter().any(|x| x.id == p.id) {
            continue; // 主源胜出
        }
        let mut q = p.clone();
        // 留痕：清单里能看出这条来自哪个附加源（导出/对比时也不丢）
        q.extra.insert(
            "source_origin".to_string(),
            serde_json::Value::String(host.to_string()),
        );
        origins.insert(q.id.clone(), host.to_string());
        base.packages.push(q);
        added += 1;
    }
    added
}

/// 拉取「主源 + 若干附加源」并合并（FR-13.12）。
///
/// 主源失败仍按老规矩处理（有缓存用缓存、没缓存报错）；**附加源失败只记一条
/// note 不整体失败**——订阅别人的清单不该因为对方仓库挂了就查不了更新。
pub fn refresh_multi(
    root: &Path,
    primary: &str,
    extras: &[String],
    token: Option<&str>,
    timeout_ms: u32,
) -> Result<Merge, String> {
    let main = refresh(root, primary, token, timeout_ms)?;
    let mut catalog = main.catalog;
    let mut origins = std::collections::HashMap::new();
    let mut notes: Vec<String> = Vec::new();
    let mut total_added = 0usize;

    for e in extras.iter() {
        let e = e.trim();
        if e.is_empty() {
            continue;
        }
        if e == primary.trim() {
            continue; // 跟主源同一个地址，别拉两遍
        }
        let host = host_of(e);
        match refresh(root, e, token, timeout_ms) {
            Ok(r) => {
                let n = merge_catalogs(&mut catalog, &r.catalog, &host, &mut origins);
                total_added += n;
                notes.push(format!("附加源 {}：追加 {n} 个包", host));
            }
            Err(err) => {
                notes.push(format!("附加源 {} 拉取失败（{err}）", host));
            }
        }
    }
    if !notes.is_empty() {
        notes.insert(0, format!("多源：共追加 {total_added} 个包"));
    }
    Ok(Merge {
        catalog,
        origins,
        notes,
        note: main.note,
        meta: main.meta,
    })
}

/// v1.54：把一份**本地 json** 当软件源读进来。相对路径按 root 解析。
///
/// 容忍 UTF-8 BOM；校验口径与远程源完全一致（`parse_catalog`），
/// 所以"能当本地源的文件"和"能当网络源的文件"是同一套标准，不会两套说法。
pub fn read_local_source(root: &Path, file: &str) -> Result<Catalog, String> {
    let f = file.trim();
    if f.is_empty() {
        return Err("没有选择离线源文件".to_string());
    }
    let p = {
        let pb = PathBuf::from(f);
        if pb.is_absolute() { pb } else { root.join(pb) }
    };
    let bytes = std::fs::read(&p).map_err(|e| format!("读不到离线源 {}：{e}", p.display()))?;
    if bytes.is_empty() {
        return Err(format!("离线源是空文件：{}", p.display()));
    }
    parse_catalog(&bytes)
}

/// v1.54：软件源统一取数入口——离线模式读本地文件，网络模式走 `refresh_multi`。
///
/// 界面（拉取清单 / 检查软件源清单）与 CLI 都从这里过，保证"设置里选了什么"就是
/// "实际按什么取数"。`local_file` 传 `Some` 即表示离线模式。
pub fn load_by_mode(
    root: &Path,
    local_file: Option<&str>,
    primary: &str,
    extras: &[String],
    token: Option<&str>,
    timeout_ms: u32,
) -> Result<Merge, String> {
    if let Some(f) = local_file {
        let catalog = read_local_source(root, f)?;
        let note = format!(
            "离线本地源：{} 个分类 / {} 个包（{}）",
            catalog.categories.len(),
            catalog.packages.len(),
            f.trim()
        );
        return Ok(Merge {
            catalog,
            origins: std::collections::HashMap::new(),
            notes: Vec::new(),
            note,
            meta: Meta::default(),
        });
    }
    refresh_multi(root, primary, extras, token, timeout_ms)
}

/// v1.54：只验证一个地址能不能当软件源——**不写缓存、不改任何文件**。
///
/// 设置里「验证并保存」用它：拉一次、按 `parse_catalog` 严格解析，
/// 成功返回 (分类数, 包数)。失败会说明是人话（不是 JSON / 缺字段 / 分类为空 / 来源链断裂）。
pub fn probe(url: &str, token: Option<&str>, timeout_ms: u32) -> Result<(usize, usize), String> {
    let url = {
        let t = url.trim();
        if t.is_empty() { DEFAULT_URL } else { t }
    };
    let mut candidates: Vec<String> = vec![url.to_string()];
    if let Some(raw) = raw_fallback(url)
        && raw != url
    {
        candidates.push(raw);
    }

    let mut last_err = String::from("未知错误");
    for cand in &candidates {
        // 验证只试一次：用户点按钮是即时反馈，重试留给真正的拉取
        match get_source(cand, token, None, timeout_ms) {
            Ok(r) if (200..300).contains(&r.status) => {
                let cat = parse_catalog(&r.body)?;
                return Ok((cat.categories.len(), cat.packages.len()));
            }
            Ok(r) => {
                last_err = format!(
                    "HTTP {}：{}",
                    r.status,
                    http_hint(r.status, token.is_some())
                );
            }
            Err(e) => last_err = format!("{} 连不上（{e}）", host_of(cand)),
        }
    }
    Err(last_err)
}

/// HTTP 状态码的人话提示（验证按钮与拉取共用口径）
fn http_hint(status: u32, has_token: bool) -> &'static str {
    match status {
        401 | 403 => {
            if has_token {
                "凭据无效或权限不足（需要该仓库 Contents: Read）"
            } else {
                "该源需要凭据（私有库），请先填写 GitHub PAT"
            }
        }
        404 => {
            if has_token {
                "源不存在或路径不对"
            } else {
                "源不存在或无权限（私有库在未配置 PAT 时返回 404）"
            }
        }
        429 => "请求太频繁（被限流），稍再试",
        _ => "服务端返回异常状态",
    }
}

/// 严格解析源文件。///
/// `Catalog` 各字段都带 `#[serde(default)]`，若直接反序列化，任何 JSON 都会被
/// 静默解析成"空源"（实测踩到：把 GitHub API 的仓库信息当成了 0 包源，还写进了缓存）。
/// 所以先做结构校验，宁可报错也不让空源覆盖本地清单。
fn parse_catalog(body: &[u8]) -> Result<Catalog, String> {
    let body = body.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(body);
    let v: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("源文件不是合法 JSON：{e}"))?;

    if v.get("schema_version").and_then(|x| x.as_u64()).is_none() {
        let head = String::from_utf8_lossy(&body[..body.len().min(100)]).replace(['\r', '\n'], " ");
        return Err(format!(
            "源文件缺少 schema_version，不是 appsource.json（开头：{head}…）"
        ));
    }
    for key in ["categories", "packages"] {
        if !v.get(key).is_some_and(|x| x.is_array()) {
            return Err(format!("源文件缺少 {key} 数组"));
        }
    }
    let cat: Catalog = serde_json::from_value(v).map_err(|e| format!("源文件结构不符：{e}"))?;
    if cat.categories.is_empty() {
        return Err("源文件 categories 为空，拒绝套用（防止把本地清单清空）".to_string());
    }
    // FR-08.20：来源链校验 —— 程序声称"随包更新"却找不到包级上游，整份源拒绝，
    // 而不是留一个谁也更新不了的条目在本地清单里。
    for pkg in &cat.packages {
        let upstream = pkg
            .extra
            .get("package_source")
            .map(|s| {
                s.get("type").and_then(|v| v.as_str()) == Some("github")
                    && s.get("repo")
                        .and_then(|v| v.as_str())
                        .is_some_and(|r| !r.trim().is_empty())
            })
            .unwrap_or(false);
        if upstream {
            continue;
        }
        for prog in &pkg.programs {
            let bundle = prog
                .extra
                .get("source")
                .and_then(|s| s.get("type"))
                .and_then(|v| v.as_str())
                == Some("bundle");
            if bundle {
                return Err(format!(
                    "来源链断裂：包 {} 的程序 {} 标为 bundle（随包更新），但该包没有 GitHub 上游 package_source；整份源已拒绝",
                    pkg.id, prog.id
                ));
            }
        }
    }
    Ok(cat)
}

fn write_cache(root: &Path, body: &[u8], meta: &Meta) -> Result<(), String> {
    let dir = root.join("data");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建 data 目录失败：{e}"))?;
    let tmp = dir.join("appsource.cache.json.tmp");
    std::fs::write(&tmp, body).map_err(|e| format!("写缓存失败：{e}"))?;
    std::fs::rename(&tmp, cache_path(root)).map_err(|e| format!("替换缓存失败：{e}"))?;

    let mt = dir.join("appsource.meta.json.tmp");
    let bytes = serde_json::to_vec_pretty(meta).map_err(|e| format!("序列化元信息失败：{e}"))?;
    std::fs::write(&mt, bytes).map_err(|e| format!("写元信息失败：{e}"))?;
    std::fs::rename(&mt, meta_path(root)).map_err(|e| format!("替换元信息失败：{e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        clip_doc, merge_catalogs, parse_catalog, pick_readme, raw_fallback, read_local_source,
        repo_description,
    };

    /// v1.83：不像 `owner/repo` 的字符串必须当场判 None，一个请求都不许发
    /// （更新收尾时要调它，不能因为清单里脏数据去撞 GitHub 限流）
    #[test]
    fn repo_description_rejects_malformed_repo() {
        let root = std::path::Path::new(".");
        assert!(repo_description(root, "").is_none());
        assert!(repo_description(root, "只一个词").is_none());
        assert!(repo_description(root, "a/b/c").is_none());
    }

    /// v1.83：真联网验一次解析路径（默认忽略，`cargo test -- --ignored` 才跑）
    #[test]
    #[ignore]
    fn repo_description_reads_github_live() {
        let root = std::path::Path::new(".");
        let d = repo_description(root, "rustdesk/rustdesk");
        assert!(d.as_deref().is_some_and(|s| !s.trim().is_empty()), "{d:?}");
    }

    /// 最小合法源：1 分类 + 1 包 + 1 程序；`upstream` 用来插/不插包级来源
    fn body(upstream: &str, src_type: &str) -> Vec<u8> {
        let s = String::new()
            + r#"{"schema_version":1,"categories":[{"id":"c1","name":"分类"}],"packages":[{"#
            + upstream
            + r#""id":"p1","name":"包","category_id":"c1","programs":[{"id":"p1-a","name":"A","exe":"A.exe","source":{"type":""#
            + src_type
            + r#""}}]}]}"#;
        s.into_bytes()
    }

    #[test]
    fn bundle_without_upstream_is_rejected() {
        let e = parse_catalog(&body("", "bundle")).unwrap_err();
        assert!(e.contains("p1-a"), "报错要点明 program_id：{e}");
        assert!(e.contains("p1"), "报错要点明 package_id：{e}");
    }

    #[test]
    fn bundle_with_github_upstream_passes() {
        let ok = parse_catalog(&body(
            r#""package_source":{"type":"github","repo":"a/b"},"#,
            "bundle",
        ));
        assert!(ok.is_ok(), "{:?}", ok.err());
    }

    #[test]
    fn manual_source_needs_no_upstream() {
        let ok = parse_catalog(&body("", "manual"));
        assert!(ok.is_ok(), "{:?}", ok.err());
    }

    /// NFR-16 的 raw 兜底：API 地址能正确折成 raw 直链，非 API 地址不硬凑
    #[test]
    fn raw_fallback_maps_api_url() {
        assert_eq!(
            raw_fallback(
                "https://api.github.com/repos/xpilotcn/UDiskTools/contents/appsource.json?ref=main"
            )
            .as_deref(),
            Some("https://raw.githubusercontent.com/xpilotcn/UDiskTools/main/appsource.json")
        );
        // ref 可省略，默认 main
        assert_eq!(
            raw_fallback("https://api.github.com/repos/a/b/contents/x%2Fy.json").as_deref(),
            Some("https://raw.githubusercontent.com/a/b/main/x%2Fy.json")
        );
        // 不是 contents API（例如用户直接填了 raw 或第三方源）→ 不生成兜底
        assert!(raw_fallback("https://example.com/appsource.json").is_none());
        assert!(
            raw_fallback("https://raw.githubusercontent.com/a/b/main/appsource.json").is_none()
        );
    }

    /// v1.54：离线本地源——合法文件能读成 Catalog，相对路径按 root 解析
    #[test]
    fn local_source_reads_relative_path() {
        let root = std::env::temp_dir().join(format!("udt-src-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("appsource.json"), body("", "manual")).unwrap();
        let c = read_local_source(&root, "appsource.json").unwrap();
        assert_eq!(c.categories.len(), 1);
        assert_eq!(c.packages.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// v1.54：不能当源的文件要被挡住，且报错是人话（本地/网络同一套校验口径）
    #[test]
    fn local_source_rejects_garbage_and_empty() {
        let root = std::env::temp_dir().join(format!("udt-src-bad-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("bad.json"), b"{ not json").unwrap();
        let e = read_local_source(&root, "bad.json").unwrap_err();
        assert!(e.contains("不是合法 JSON"), "{e}");
        std::fs::write(root.join("empty.json"), b"").unwrap();
        let e = read_local_source(&root, "empty.json").unwrap_err();
        assert!(e.contains("空文件"), "{e}");
        // 没选文件时也要说清楚，而不是悄悄回退成联网
        let e = read_local_source(&root, "  ").unwrap_err();
        assert!(e.contains("没有选择"), "{e}");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn cat(cats: &[(&str, &str)], pkgs: &[(&str, &str, &str)]) -> crate::model::Catalog {
        let mut c = crate::model::Catalog::default();
        for (id, name) in cats {
            c.categories.push(crate::model::Category {
                id: id.to_string(),
                name: name.to_string(),
                ..Default::default()
            });
        }
        for (id, name, cat_id) in pkgs {
            c.packages.push(crate::model::Package {
                id: id.to_string(),
                name: name.to_string(),
                category_id: cat_id.to_string(),
                ..Default::default()
            });
        }
        c
    }

    /// FR-13.12：主源优先——同 id 不覆盖，附加源独有的包与分类才补进来
    #[test]
    fn merge_keeps_primary_on_conflict() {
        let mut base = cat(&[("c1", "主源分类")], &[("a", "A主源版", "c1")]);
        let other = cat(
            &[("c1", "另一个同名 id 分类"), ("c2", "附加分类")],
            &[("a", "A附加版", "c1"), ("b", "B附加独有", "c2")],
        );
        let mut origins = std::collections::HashMap::new();
        let n = merge_catalogs(&mut base, &other, "example.com", &mut origins);
        assert_eq!(n, 1, "只该补进 b");
        assert_eq!(base.packages.len(), 2);
        // a 仍是主源的
        let a = base.packages.iter().find(|p| p.id == "a").unwrap();
        assert_eq!(a.name, "A主源版");
        // 分类：c1 不重复，c2 补进来
        assert_eq!(base.categories.len(), 2);
        // 来源留痕
        assert_eq!(origins.get("b").map(|s| s.as_str()), Some("example.com"));
        let b = base.packages.iter().find(|p| p.id == "b").unwrap();
        assert_eq!(
            b.extra.get("source_origin").and_then(|v| v.as_str()),
            Some("example.com")
        );
        // 主源的包不登记来源
        assert!(!origins.contains_key("a"));
    }

    /// 空附加源 / 全是同一份：不加包、也不重复加分类
    #[test]
    fn merge_same_source_adds_nothing() {
        let a = cat(&[("c1", "C")], &[("x", "X", "c1")]);
        let mut base = a.clone();
        let mut origins = std::collections::HashMap::new();
        assert_eq!(merge_catalogs(&mut base, &a, "h", &mut origins), 0);
        assert_eq!(base.categories.len(), 1);
        assert_eq!(base.packages.len(), 1);
        assert!(origins.is_empty());
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// 中文版永远压过英文版，各种写法都要认出来
    #[test]
    fn readme_prefers_chinese() {
        let all = names(&[
            "README.md",
            "README.zh-CN.md",
            "README_zh.md",
            "README-cn.md",
            "README.chinese.md",
            "readme.zh_hans.md",
            "README.de.md",
            "LICENSE",
        ]);
        let (name, zh) = pick_readme(&all).unwrap();
        assert!(zh, "应该认出中文版");
        assert!(
            [
                "README.zh-CN.md",
                "README_zh.md",
                "README-cn.md",
                "README.chinese.md",
                "readme.zh_hans.md"
            ]
            .contains(&name.as_str()),
            "实际挑到 {name}"
        );
    }

    /// 只有英文 README 时也要能用，且标成非中文
    #[test]
    fn readme_falls_back_to_english() {
        let (name, zh) = pick_readme(&names(&["LICENSE", "README.md", "CONTRIBUTING.md"])).unwrap();
        assert_eq!(name, "README.md");
        assert!(!zh);
    }

    /// .md 优于 .rst / .txt；没有扩展名的 README 也认
    #[test]
    fn readme_suffix_order() {
        let (name, _) = pick_readme(&names(&["README.rst", "README.md"])).unwrap();
        assert_eq!(name, "README.md");
        let (name, _) = pick_readme(&names(&["README.txt", "README"])).unwrap();
        assert_eq!(name, "README");
        assert!(pick_readme(&names(&["LICENSE", "logo.png"])).is_none());
    }

    /// 繁体标记能认出来，但排在简体之后
    #[test]
    fn readme_traditional() {
        let (_, zh) = pick_readme(&names(&["README.zh-TW.md"])).unwrap();
        assert!(zh);
        let (name, _) = pick_readme(&names(&["README.zh-TW.md", "README.zh-CN.md"])).unwrap();
        assert_eq!(name, "README.zh-CN.md");
    }

    /// 超长文档按字节上限截断，且截断点不能切碎多字节字符
    #[test]
    fn clip_doc_cuts_on_char_boundary() {
        let (t, cut) = clip_doc("短".repeat(10).as_bytes());
        assert!(!cut);
        assert_eq!(t.chars().count(), 10);
        // 每个汉字 3 字节，上限落在字符中间时必须回退
        let big = "汉".repeat(super::DOC_MAX_BYTES);
        let (t, cut) = clip_doc(big.as_bytes());
        assert!(cut);
        assert!(!t.is_empty());
        assert!(t.len() <= super::DOC_MAX_BYTES);
    }
}
