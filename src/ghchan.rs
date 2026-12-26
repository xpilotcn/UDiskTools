//! v1.85：国内网络下的 GitHub 通道选择。
//!
//! 背景（本机实测，2026-12-24，无任何代理软件）：
//! - `https://github.com/...` 直连：TCP 能连上，但 TLS 握手后长时间收不到字节，
//!   12 s 超时；偶发 302 成功，属于碰运气。
//! - `https://api.github.com/...` 直连：0.6~0.8 s，**快**，但匿名只有 60 次/小时。
//! - `https://fastgit.cc/https://github.com/...`：1.8 s / 155 KB，开 gzip 后 30 KB / 0.8 s。
//! - `https://gh-proxy.com/https://api.github.com/...`：0.6 s / 40 KB，能把 API 也代理出来。
//!
//! 于是"更新检查"的正确姿势是：**优先走能用的镜像拿网页（零配额），拿不到再退回 API**，
//! 并且把"试过就不通"的主机记 10 分钟，别让 17 个包每个都在同一个死域名上白等。
//!
//! 本模块只做两件事：给候选顺序、记健康度。真正发请求仍在 `fetch`（它要按状态码分账），
//! 免得把 HTTP 语义拆成两处。

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 能代理 **github.com 网页** 的镜像（前缀式：`{镜像}https://github.com/...`）。
///
/// 只收实测能把 release 页原样吐回来的：`gh-proxy.com` / `gh-proxy.org` 对网页会回
/// 自己的落地页（解析不出 tag，白花 2 s），所以它们只进 [`API_MIRRORS`]。
pub const HTML_MIRRORS: &[&str] = &["https://fastgit.cc/", "https://xsadwsd.kdns.fr/"];

/// 能代理 **api.github.com** 的镜像。仅匿名时可用——带 PAT 的请求会附
/// `Authorization`，交给第三方等于把凭据送人。
pub const API_MIRRORS: &[&str] = &["https://gh-proxy.com/", "https://gh-proxy.org/"];

/// 死路记忆时长：10 分钟内不再试同一个主机。
const DEAD_TTL: Duration = Duration::from_secs(600);

#[derive(Default)]
struct Health {
    /// 主机 → 解封时间点
    dead: Vec<(String, Instant)>,
    /// 最近成功过的主机（越靠前越新），用于把好路排前面
    good: Vec<String>,
}

static HEALTH: Mutex<Health> = Mutex::new(Health {
    dead: Vec::new(),
    good: Vec::new(),
});

/// 取 URL 的主机名（`https://host/path` → `host`），解析失败就整串返回。
pub fn host_of(url: &str) -> String {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    rest.split(['/', '?', '#'])
        .next()
        .unwrap_or(rest)
        .to_string()
}

fn is_dead(host: &str) -> bool {
    let Ok(mut h) = HEALTH.lock() else {
        return false;
    };
    let now = Instant::now();
    h.dead.retain(|(_, until)| *until > now);
    h.dead.iter().any(|(x, _)| x == host)
}

/// 报告一次结果：成了进"好路"，没成进"死路"。
pub fn note(url: &str, ok: bool) {
    let host = host_of(url);
    let Ok(mut h) = HEALTH.lock() else { return };
    if ok {
        h.dead.retain(|(x, _)| x != &host);
        h.good.retain(|x| x != &host);
        h.good.insert(0, host);
        // 只记最近 8 条，够排序用
        h.good.truncate(8);
    } else {
        h.good.retain(|x| x != &host);
        if !h.dead.iter().any(|(x, _)| x == &host) {
            h.dead.push((host, Instant::now() + DEAD_TTL));
        }
    }
}

/// 测试用：清空健康记忆。
#[cfg(test)]
pub fn reset_health() {
    if let Ok(mut h) = HEALTH.lock() {
        h.dead.clear();
        h.good.clear();
    }
}

/// 排序：去掉死路，把最近成功的排前面，其余保持原序。
///
/// 环境变量 `UDT_GH_NO_DIRECT=1` 时把"直连 github.com / api.github.com"整个剔掉——
/// 自测镜像链路、或用户明确知道自己直连不通时用（不改代码就能验证）。
fn order(cands: Vec<String>) -> Vec<String> {
    let no_direct = std::env::var("UDT_GH_NO_DIRECT")
        .map(|v| !v.trim().is_empty() && v.trim() != "0")
        .unwrap_or(false);
    let good = HEALTH.lock().map(|h| h.good.clone()).unwrap_or_default();
    let mut live: Vec<String> = cands
        .into_iter()
        .filter(|u| {
            let host = host_of(u);
            if no_direct && (host == "github.com" || host == "api.github.com") {
                return false;
            }
            !is_dead(&host)
        })
        .collect();
    // 稳定排序：好路在前（按最近成功次序），其余按原顺序
    live.sort_by_key(|u| {
        let host = host_of(u);
        good.iter().position(|g| g == &host).unwrap_or(usize::MAX)
    });
    live
}

/// "拿 github.com 网页"的候选：用户镜像 → 内置镜像 → 原地址。
///
/// 原地址放最后：本机实测它在被墙网络里基本不通，但通的时候它是唯一权威来源，
/// 而且换到没有墙的网络（或用户自己开了代理）时它往往最快。
pub fn html_candidates(url: &str, user_mirrors: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in user_mirrors
        .iter()
        .map(|m| m.as_str())
        .chain(HTML_MIRRORS.iter().copied())
    {
        let m = m.trim();
        if m.is_empty() {
            continue;
        }
        let u = if m.contains("{url}") {
            m.replace("{url}", url)
        } else {
            format!("{}/{}", m.trim_end_matches('/'), url)
        };
        if !out.iter().any(|x| x == &u) {
            out.push(u);
        }
    }
    out.push(url.to_string());
    order(out)
}

/// "拿 api.github.com JSON"的候选：直连优先，匿名时再挂 API 镜像兜底。
pub fn api_candidates(url: &str, allow_mirror: bool) -> Vec<String> {
    let mut out = vec![url.to_string()];
    if allow_mirror {
        for m in API_MIRRORS {
            let u = format!("{}/{}", m.trim_end_matches('/'), url);
            if !out.iter().any(|x| x == &u) {
                out.push(u);
            }
        }
    }
    order(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 这些用例共用全局 `HEALTH`（谁把哪个镜像标成"死路"），并行跑会互相污染：
    /// 一个用例刚 `note(x,false)` 把镜像判死，另一个用例的候选列表就直接少一条。
    /// 所以凡是碰健康记忆的用例都先拿这把锁，串行执行。
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 拿串行锁并清空健康记忆；返回的 guard 要在用例全程持有。
    fn solo() -> std::sync::MutexGuard<'static, ()> {
        let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        reset_health();
        g
    }
    #[test]
    fn html_candidates_put_mirrors_first_and_direct_last() {
        let _g = solo();
        let url = "https://github.com/o/r/releases/latest";
        let c = html_candidates(url, &[]);
        assert!(c.len() >= 3, "至少两条内置镜像 + 原地址：{c:?}");
        assert_eq!(c.last().map(String::as_str), Some(url), "原地址必须垫底");
        assert!(
            c[0].starts_with("https://") && c[0].ends_with(url),
            "第一条应是镜像前缀 + 原地址：{}",
            c[0]
        );
    }

    #[test]
    fn user_mirror_comes_before_builtin() {
        let _g = solo();
        let url = "https://github.com/o/r/releases/latest";
        let c = html_candidates(url, &["https://mine.example/{url}".to_string()]);
        assert_eq!(c[0], format!("https://mine.example/{url}"));
    }

    #[test]
    fn api_candidates_hide_mirrors_when_token_present() {
        let _g = solo();
        let url = "https://api.github.com/repos/o/r/releases/latest";
        let with_token = api_candidates(url, false);
        assert_eq!(with_token, vec![url.to_string()], "有凭据时绝不走第三方");

        let anon = api_candidates(url, true);
        assert!(anon.len() > 1, "匿名时应挂镜像兜底：{anon:?}");
        assert_eq!(anon[0], url, "直连优先");
    }

    #[test]
    fn dead_host_is_skipped_then_revived() {
        let _g = solo();
        let url = "https://github.com/o/r/releases/latest";
        let first = html_candidates(url, &[]);
        let host = host_of(&first[0]);
        note(&first[0], false);
        let after = html_candidates(url, &[]);
        assert!(
            !after.iter().any(|u| host_of(u) == host),
            "死路不该再进候选：{after:?}"
        );
        note(&first[0], true);
        let back = html_candidates(url, &[]);
        assert!(
            back.iter().any(|u| host_of(u) == host),
            "报告成功后应恢复：{back:?}"
        );
        reset_health();
    }

    #[test]
    fn good_host_is_tried_first() {
        let _g = solo();
        let url = "https://github.com/o/r/releases/latest";
        let list = html_candidates(url, &[]);
        let second = list[1].clone();
        note(&second, true);
        let after = html_candidates(url, &[]);
        assert_eq!(host_of(&after[0]), host_of(&second), "最近成功的应排第一");
        reset_health();
    }

    #[test]
    fn no_direct_env_drops_github_hosts() {
        let _g = solo();
        // SAFETY: 单元测试单线程改环境变量，只为覆盖这个诊断开关
        unsafe {
            std::env::set_var("UDT_GH_NO_DIRECT", "1");
        }
        let url = "https://github.com/o/r/releases/latest";
        let list = html_candidates(url, &[]);
        // SAFETY: 同上，测完立刻摘掉，免得影响同进程其它用例
        unsafe {
            std::env::remove_var("UDT_GH_NO_DIRECT");
        }
        assert!(
            list.iter().all(|u| host_of(u) != "github.com"),
            "不该再出现直连：{list:?}"
        );
        assert!(!list.is_empty(), "镜像候选应还在");
    }
}
