//! 程序自身更新（v1.56）：查本仓库 releases/latest，比版本、下新 exe、校验、替换自己。
//!
//! 设计约束（与整个项目的便携原则一致）：
//! - **不写注册表、不装服务**：新版本就是同目录的一个 exe，旧版本改名成 `*.old.exe` 留着，
//!   想回退把名字改回来即可。
//! - **只认 release 里那份 `UDiskTools.exe`**：不猜别的资产，也不动 `appsource.json`
//!   （清单同步另有入口，两者混在一起会让"更新程序"意外改掉用户的软件库）。
//! - **下载走镜像链**：国内直连 GitHub 常超时，复用 `fetch::download_progress` 的整条
//!   镜像 + 测速换源逻辑，与下载软件包是同一条代码路径。
//! - **校验**：release 资产带 `digest`（`sha256:…`）就核对 sha256 与体积；不带就只核体积，
//!   并在界面上说明"上游没给校验值"。

use crate::model;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// 本项目仓库（自更新只查这一个，不接受用户改地址）
pub const REPO: &str = "xpilotcn/UDiskTools";

/// 当前版本：直接用 Cargo 的版本号，发布时改 `Cargo.toml` 一处即可
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 一次自检的结论
#[derive(Debug, Clone)]
pub struct Info {
    /// 原始 tag（`v1.57`）
    pub tag: String,
    /// 可比较的版本号（`1.57`）
    pub version: String,
    /// release 页面（界面上给"看看更新了什么"用）
    pub page: String,
    /// release 正文（截断后的纯文本，用来显示两行更新说明）
    pub notes: String,
    pub size: u64,
    pub url: String,
    /// 上游给的 sha256（小写十六进制，没有就是 `None`）
    pub sha256: Option<String>,
    /// 线上版本比本机新
    pub newer: bool,
}

/// 下载进度（后台线程写、UI 每帧读）
#[derive(Default)]
pub struct Live {
    pub got: AtomicU64,
    pub total: AtomicU64,
    /// 当前候选的说明（"镜像 ghfast.top" / "原始地址"），只给 UI 显示
    pub hint: std::sync::Mutex<String>,
}

impl Live {
    pub fn new() -> Arc<Live> {
        Arc::new(Live::default())
    }

    pub fn ratio(&self) -> f32 {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return 0.0;
        }
        (self.got.load(Ordering::Relaxed) as f32 / total as f32).clamp(0.0, 1.0)
    }

    pub fn got(&self) -> u64 {
        self.got.load(Ordering::Relaxed)
    }

    pub fn hint(&self) -> String {
        self.hint.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

/// 查最新 release。`token` 只在仓库转私有后才有意义，公开库传 `None` 即可。
pub fn check(token: Option<&str>) -> Result<Info, String> {
    let url = format!(
        "{}/repos/{}/releases/latest",
        crate::fetch::api_base(),
        REPO
    );
    let mut headers: Vec<(&str, &str)> = vec![
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];
    let auth;
    if let Some(t) = token {
        auth = format!("Bearer {t}");
        headers.push(("Authorization", &auth));
    }
    let resp = crate::net::get(&url, &headers, 20_000)?;
    match resp.status {
        200 => parse(&resp.body),
        404 => Err(format!(
            "{REPO} 查不到最新发布（仓库不存在、已转私有，或还没发过 release）"
        )),
        403 => Err(
            "查询被拒（HTTP 403）：GitHub 匿名接口每小时 60 次，稍后再试或配置访问令牌".to_string(),
        ),
        s => Err(format!("查询失败：HTTP {s}")),
    }
}

/// 解析 `releases/latest` 的 JSON。
///
/// 单独抽出来是为了能拿固定 JSON 做单测（不联网也能验证"挑哪份资产 / 认不认 digest"）。
pub fn parse(body: &[u8]) -> Result<Info, String> {
    let v: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("发布信息解析失败：{e}"))?;
    let tag = v
        .get("tag_name")
        .and_then(|x| x.as_str())
        .ok_or_else(|| "发布信息里没有 tag 名".to_string())?
        .to_string();
    let version = crate::fetch::normalize_version(&tag);
    let page = v
        .get("html_url")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let notes = short_notes(v.get("body").and_then(|x| x.as_str()).unwrap_or(""));

    let mut hit: Option<Info> = None;
    if let Some(arr) = v.get("assets").and_then(|x| x.as_array()) {
        for a in arr {
            let name = a.get("name").and_then(|x| x.as_str()).unwrap_or("");
            if !is_self_exe(name) {
                continue;
            }
            let url = a
                .get("browser_download_url")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if url.is_empty() {
                continue;
            }
            let sha256 = a
                .get("digest")
                .and_then(|x| x.as_str())
                .and_then(|d| d.strip_prefix("sha256:"))
                .filter(|d| d.len() == 64)
                .map(|d| d.to_ascii_lowercase());
            hit = Some(Info {
                tag: tag.clone(),
                version: version.clone(),
                page: page.clone(),
                notes: notes.clone(),
                size: a.get("size").and_then(|x| x.as_u64()).unwrap_or(0),
                url,
                sha256,
                newer: model::cmp_version(&version, VERSION).is_gt(),
            });
            break;
        }
    }
    hit.ok_or_else(|| format!("{tag} 的发布里没有 UDiskTools.exe（只发了清单或源码？）"))
}

/// release 里哪份资产算"程序本体"。
fn is_self_exe(name: &str) -> bool {
    name.eq_ignore_ascii_case("udisktools.exe")
}

/// 更新说明取前两行有内容的文字，去掉 Markdown 标记，界面上只展示一行字。
fn short_notes(body: &str) -> String {
    let mut out = String::new();
    for line in body.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') && l.trim_start_matches('#').trim().is_empty() {
            continue;
        }
        let l = l.trim_start_matches('#').trim();
        let l = l.trim_start_matches(['-', '*', '>']).trim();
        // 行内标记（`**粗**`、`` `代码` ``、`~~删~~`）在单行摘要里是噪声，直接抹掉
        let l: String = l
            .chars()
            .filter(|c| !matches!(c, '*' | '`' | '~'))
            .collect();
        let l = l.trim();
        if l.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str(" · ");
        }
        out.push_str(l);
        if out.chars().count() >= 80 {
            break;
        }
    }
    let mut s: String = out.chars().take(80).collect();
    if out.chars().count() > 80 {
        s.push('…');
    }
    s
}

/// 新 exe 的落点：`<程序目录>/UDiskTools.new.exe`（与本体同目录，保证"拷走就能用"）。
pub fn staged_path() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("UDiskTools.exe"));
    let dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
    dir.join("UDiskTools.new.exe")
}

/// 下载新版本到 [`staged_path`]，返回落点。`mirrors` 是设置里的自定义镜像（可空）。
pub fn fetch_to_staging(info: &Info, mirrors: &[String], live: &Live) -> Result<PathBuf, String> {
    let dest = staged_path();
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败：{e}"))?;
    }
    let _ = std::fs::remove_file(&dest);
    let asset = crate::fetch::Asset {
        name: "UDiskTools.exe".to_string(),
        url: info.url.clone(),
        size: info.size,
    };
    live.total.store(info.size, Ordering::Relaxed);
    live.got.store(0, Ordering::Relaxed);
    // 上限给得宽松：本体现在 8 MB 出头，留 4 倍余量防将来变大
    let max_bytes = info.size.max(64 * 1024 * 1024) * 2;
    let hint = &live.hint;
    let got = &live.got;
    let mut cb = |bytes: u64, why: &str| {
        got.store(bytes, Ordering::Relaxed);
        if let Ok(mut h) = hint.lock()
            && h.as_str() != why
        {
            *h = why.to_string();
        }
    };
    match crate::fetch::download_progress(
        &asset,
        &dest,
        None,
        max_bytes,
        120_000,
        mirrors,
        crate::net::Halt::none(),
        &mut cb,
    )? {
        crate::fetch::Downloaded::Done(n) => {
            live.got.store(n, Ordering::Relaxed);
            verify(&dest, info)?;
            Ok(dest)
        }
        crate::fetch::Downloaded::Paused(_) => Err(crate::fetch::PAUSED.to_string()),
    }
}

/// 校验落盘结果：体积必须对得上；上游给了 sha256 就再核一遍内容。
pub fn verify(path: &Path, info: &Info) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("读不到刚下载的文件：{e}"))?;
    if info.size > 0 && meta.len() != info.size {
        let _ = std::fs::remove_file(path);
        return Err(format!(
            "体积不对（应为 {}，实际 {}），已删掉这份下载",
            crate::app::human_bytes(info.size),
            crate::app::human_bytes(meta.len())
        ));
    }
    if let Some(want) = &info.sha256 {
        let data = std::fs::read(path).map_err(|e| format!("读取下载文件失败：{e}"))?;
        let got = crate::hash::hex(&crate::hash::sha256(&data));
        if !got.eq_ignore_ascii_case(want) {
            let _ = std::fs::remove_file(path);
            return Err(format!(
                "SHA-256 不匹配（上游 {}，实际 {}），已删掉这份下载",
                &want[..12.min(want.len())],
                &got[..12.min(got.len())]
            ));
        }
    }
    Ok(())
}

/// 把下载好的新版本换上来：本体改名 `*.old.exe` → 新文件就位 → 起新进程。
///
/// Windows 允许**重命名**正在运行的 exe（不允许直接覆盖），所以顺序必须是
/// 先改名再拷贝；拷贝失败时把旧名字改回去，保证任何时候都有一份能跑的本体。
/// 成功后本进程直接退出（调用方不要再往下走）。
pub fn install(staged: &Path) -> Result<(), String> {
    let cur = std::env::current_exe().map_err(|e| format!("定位自身失败：{e}"))?;
    install_at(&cur, staged, true)
}

/// [`install`] 的本体：`cur` 是要被替换的 exe，`spawn` 决定换完要不要拉起新进程。
///
/// 拆出来是为了能在临时目录里完整跑一遍替换与回滚（单测不需要真自杀）。
fn install_at(cur: &Path, staged: &Path, spawn: bool) -> Result<(), String> {
    let dir = cur
        .parent()
        .ok_or_else(|| "自身不在任何目录里".to_string())?
        .to_path_buf();
    let old = dir.join(old_name(cur));
    let _ = std::fs::remove_file(&old);
    std::fs::rename(cur, &old).map_err(|e| format!("旧版本改名失败（可能被杀软占用）：{e}"))?;
    if let Err(e) = std::fs::copy(staged, cur) {
        // 回滚：把旧名字改回来，让用户至少还能继续用当前版本
        let _ = std::fs::rename(&old, cur);
        return Err(format!("写入新版本失败：{e}（已回滚到旧版本）"));
    }
    let _ = std::fs::remove_file(staged);
    if !spawn {
        return Ok(());
    }
    // 起新进程：不继承当前参数，避免把 `--show-settings` 之类的临时开关带过去
    match std::process::Command::new(cur).current_dir(&dir).spawn() {
        Ok(_) => {
            crate::log::info(format!(
                "自更新完成：{} → 重启新版本",
                old.file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default()
            ));
            Ok(())
        }
        // 起不来也别回滚：新旧两份都在，用户双击本体还是新版本
        Err(e) => Err(format!(
            "新版本已就位，但自动重启失败：{e}（手动重开一次即可）"
        )),
    }
}

/// 旧版本的文件名：`UDiskTools.exe` → `UDiskTools.old.exe`
fn old_name(cur: &Path) -> String {
    let stem = cur
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "UDiskTools".to_string());
    format!("{stem}.old.exe")
}

/// 启动时清掉上次替换留下的旧版本（体积不小，留着没意义）。
/// 只在"本体确实存在且大小正常"时才删，避免把唯一一份 exe 删了。
pub fn sweep_old() {
    let Ok(cur) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = cur.parent() else { return };
    let old = dir.join(old_name(&cur));
    if !old.exists() {
        return;
    }
    let ok = std::fs::metadata(&cur)
        .map(|m| m.len() > 1024 * 1024)
        .unwrap_or(false);
    if ok {
        let _ = std::fs::remove_file(&old);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel_json(tag: &str, assets: &str) -> String {
        format!(
            r#"{{"tag_name":"{tag}","html_url":"https://github.com/xpilotcn/UDiskTools/releases/tag/{tag}","body":"- 修了下载清单的空白\n- 加了自更新","assets":[{assets}]}}"#
        )
    }

    fn asset_json(name: &str, size: u64, digest: &str) -> String {
        format!(
            r#"{{"name":"{name}","size":{size},"browser_download_url":"https://github.com/xpilotcn/UDiskTools/releases/download/v1.57/{name}","digest":"{digest}"}}"#
        )
    }

    #[test]
    fn parse_picks_self_exe_and_reads_digest() {
        let sha = "a".repeat(64);
        let body = rel_json(
            "v1.57",
            &format!(
                "{},{}",
                asset_json("appsource.json", 21304, "sha256:bb"),
                asset_json("UDiskTools.exe", 8_200_000, &format!("sha256:{sha}"))
            ),
        );
        let info = parse(body.as_bytes()).unwrap();
        assert_eq!(info.version, "1.57");
        assert_eq!(info.size, 8_200_000);
        assert_eq!(info.sha256.as_deref(), Some(sha.as_str()));
        assert!(info.newer, "1.57 应当比本机 {} 新", VERSION);
        assert!(
            info.notes.contains("下载清单"),
            "说明应取正文首行：{}",
            info.notes
        );
    }

    #[test]
    fn parse_rejects_release_without_exe() {
        let body = rel_json("v1.57", &asset_json("appsource.json", 100, "sha256:bb"));
        let err = parse(body.as_bytes()).unwrap_err();
        assert!(err.contains("没有 UDiskTools.exe"), "{err}");
    }

    #[test]
    fn older_or_equal_release_is_not_newer() {
        // 本机 1.5x：拿一个明显更老的 tag 试
        let body = rel_json("v0.9", &asset_json("UDiskTools.exe", 1000, ""));
        let info = parse(body.as_bytes()).unwrap();
        assert!(!info.newer);
        assert!(info.sha256.is_none(), "空 digest 不该变成 Some");
    }

    #[test]
    fn notes_strip_markdown_and_cut() {
        let s = short_notes("# 标题\n\n- **修**了空白\n- 加了自更新\n- 第三条会被截掉吗");
        assert!(!s.contains('#'));
        assert!(!s.contains("**"));
        assert!(s.contains("修"));
    }

    #[test]
    fn old_name_keeps_stem() {
        assert_eq!(
            old_name(Path::new("D:/x/UDiskTools.exe")),
            "UDiskTools.old.exe"
        );
        assert_eq!(
            old_name(Path::new("D:/x/udisktools.exe")),
            "udisktools.old.exe"
        );
    }

    /// 替换 + 回滚：在临时目录里真改文件，不起新进程。
    #[test]
    fn install_swaps_exe_and_keeps_old() {
        let dir = std::env::temp_dir().join(format!("udt-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cur = dir.join("UDiskTools.exe");
        let new = dir.join("UDiskTools.new.exe");
        std::fs::write(&cur, b"OLD-BUILD").unwrap();
        std::fs::write(&new, b"NEW-BUILD").unwrap();

        install_at(&cur, &new, false).expect("替换应当成功");
        assert_eq!(std::fs::read(&cur).unwrap(), b"NEW-BUILD", "本体应当是新版");
        assert_eq!(
            std::fs::read(dir.join("UDiskTools.old.exe")).unwrap(),
            b"OLD-BUILD",
            "旧版应当留成 .old.exe"
        );
        assert!(!new.exists(), "临时文件用完要清掉");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 新文件读不到时必须回滚，不能留下"本体没了"的状态。
    #[test]
    fn install_rolls_back_when_copy_fails() {
        let dir = std::env::temp_dir().join(format!("udt-rollback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cur = dir.join("UDiskTools.exe");
        std::fs::write(&cur, b"OLD-BUILD").unwrap();
        let ghost = dir.join("missing.new.exe");

        let err = install_at(&cur, &ghost, false).unwrap_err();
        assert!(err.contains("回滚"), "{err}");
        assert_eq!(std::fs::read(&cur).unwrap(), b"OLD-BUILD", "本体要改回来");
        assert!(
            !dir.join("UDiskTools.old.exe").exists(),
            "回滚后不该留 .old"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 端到端：真的从线上 release 下一份 exe 下来，跑体积 + SHA-256 校验。
    ///
    /// 会联网、会写 `UDiskTools.new.exe`，所以默认忽略；手动验连通性时：
    /// `cargo test fetch_real_release -- --ignored --nocapture`
    #[test]
    #[ignore = "联网：真下载一份线上 release 资产"]
    fn fetch_real_release_end_to_end() {
        let root = crate::model::program_root();
        let token = crate::cred::load_token(&root);
        let info = check(token.as_deref()).expect("查线上最新发布");
        assert!(info.size > 0, "线上资产体积不该是 0");
        let live = Live::new();
        let mirrors = vec![
            "https://ghfast.top/{url}".to_string(),
            "https://gh-proxy.com/{url}".to_string(),
        ];
        let p = fetch_to_staging(&info, &mirrors, &live).expect("下载 + 校验应当通过");
        let n = std::fs::metadata(&p).unwrap().len();
        assert_eq!(n, info.size, "落盘体积应与发布页一致");
        assert!(live.got() > 0, "进度回拨应当被调用过");
        assert_eq!(p.file_name().unwrap(), "UDiskTools.new.exe");
        let _ = std::fs::remove_file(&p);
    }
}
