//! 界面偏好持久化：`data/settings.json`。
//!
//! 承载 FR-05.2（视图选择记忆）、FR-05.10（窗口位置/大小/视图/排序恢复）、
//! FR-05.15 + U4（图标墙档位 64/48/32，默认 48）、FR-05.8（主题记忆）。
//! 与 catalog.json 分开存：偏好损坏不该影响软件清单，反之亦然。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 右侧内容区的四种视图（FR-05.2）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum View {
    /// ① 大图标：网格，图标为主，仅名称
    #[default]
    Large,
    /// ② 小图标 + 简介：网格，图标 + 名称 + 两行简介
    Small,
    /// ③ 详细列表：多列，可点表头排序
    /// v1.87：「紧凑列表」已删除，老配置里的 compact 也按详细列表读
    #[serde(alias = "compact")]
    Detail,
}

impl View {
    pub const ALL: [View; 3] = [View::Large, View::Small, View::Detail];

    pub fn label(self) -> &'static str {
        match self {
            View::Large => "大图标",
            View::Small => "图标+简介",
            View::Detail => "详细列表",
        }
    }

    pub fn from_arg(s: &str) -> Option<View> {
        match s.to_ascii_lowercase().as_str() {
            "large" | "大图标" => Some(View::Large),
            "small" | "简介" => Some(View::Small),
            "detail" | "详细" => Some(View::Detail),
            _ => None,
        }
    }
}

/// 排序字段（仅详细列表视图生效，但状态全局记忆）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Sort {
    #[default]
    Name,
    Version,
    Programs,
    Size,
    /// FR-05.2a：最近启动时间（没启动过的排最后）
    Launched,
    /// FR-05.2b：最近一次导入 / 更新落盘的时间
    Updated,
}

impl Sort {
    #[allow(dead_code)]
    pub const ALL: [Sort; 6] = [
        Sort::Name,
        Sort::Version,
        Sort::Programs,
        Sort::Size,
        Sort::Launched,
        Sort::Updated,
    ];

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Sort::Name => "名称",
            Sort::Version => "版本",
            Sort::Programs => "程序数",
            Sort::Size => "大小",
            Sort::Launched => "最近启动",
            Sort::Updated => "更新时间",
        }
    }
}

/// 窗口几何（逻辑点）。全 0 表示"没有记录过"，用默认尺寸
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct WindowGeom {
    #[serde(default)]
    pub w: f32,
    #[serde(default)]
    pub h: f32,
    #[serde(default)]
    pub x: f32,
    #[serde(default)]
    pub y: f32,
}

impl WindowGeom {
    /// 尺寸可用（位置可能仍为 0，此时只恢复大小）
    pub fn has_size(&self) -> bool {
        self.w >= 640.0 && self.h >= 400.0
    }

    pub fn has_pos(&self) -> bool {
        !(self.x == 0.0 && self.y == 0.0)
    }
}

fn default_true() -> bool {
    true
}

/// v1.54：软件源取数方式。默认网络（订阅远程 appsource.json）；
/// 选离线则直接读本地那份 json（U 盘上没有网络、或想锁定某个版本清单时用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SourceMode {
    /// 网络源：拉 URL 上的 appsource.json
    #[default]
    Network,
    /// 离线本地源：读 `source_file` 指的 json
    Local,
}

impl SourceMode {
    pub fn label(self) -> &'static str {
        match self {
            SourceMode::Network => "网络",
            SourceMode::Local => "离线",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            SourceMode::Network => {
                "从地址拉 appsource.json（默认用本项目的源，也就是本程序自己的软件清单）"
            }
            SourceMode::Local => {
                "不联网，直接读本地那份 appsource.json（导出件、别人给的清单都算），文件放在程序目录里"
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub view: View,
    /// 大图标视图的图标档位：64 / 48 / 32（U4 默认 48）
    #[serde(default = "default_icon_size")]
    pub icon_size: u32,
    #[serde(default)]
    pub sort: Sort,
    #[serde(default)]
    pub sort_desc: bool,
    /// 主题：true=深色（原 U1 默认）；v1.10 起默认改为浅色卡片风（参考 LightC 界面基线）
    #[serde(default)]
    pub dark: bool,
    #[serde(default)]
    pub window: WindowGeom,
    // ---- 更新策略（Q2 / FR-08.10 / FR-10.1 / FR-13.3）
    /// 全局更新方式：自动静默 / 手动确认
    #[serde(default)]
    pub update_mode: UpdateMode,
    /// 启动时是否检查更新
    #[serde(default = "default_true")]
    pub check_on_start: bool,
    /// 距上次成功拉取源的最小间隔（小时）。0 = 每次启动都查
    #[serde(default = "default_interval")]
    pub update_interval_hours: u32,
    /// 静默更新的单次下载体积上限（MB），0 = 用默认 512 MB 上限
    #[serde(default)]
    pub auto_update_max_mb: u32,
    /// FR-08.4 下载镜像：模板列表，`{url}` 为原始地址占位；按序尝试后回落直连。
    /// 只作用于公开 GitHub 资产（带凭据的 api 地址与私有库不走镜像，避免 token 外泄）。
    #[serde(default = "default_mirrors")]
    pub mirrors: Vec<String>,
    /// FR-13.12（v1.33）：附加源。按顺序在主源之后拉取，**只补主源没有的包**
    /// （同 id 一律主源胜出），用于订阅朋友推荐的清单。一行一个地址，空行忽略。
    #[serde(default)]
    pub extra_sources: Vec<String>,
    /// 界面字号：80%~200%，5% 一档，默认 100%。
    /// v1.16 起只乘字号与随字走的尺寸（不改 `pixels_per_point`），窗口尺寸恒定。
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f32,
    /// FR-14.6 回收站保留天数：超过这个天数的 `data/.trash/*` 在启动时清理；0 = 不自动清理
    #[serde(default = "default_trash_days")]
    pub trash_days: u32,
    /// FR-05.24 展开模式：图标墙把包内每个程序平铺成独立图标（默认关）
    #[serde(default)]
    pub expand_programs: bool,
    /// FR-06.7 启动后最小化自身（默认关；工具类软件被本程序遮住时可开）
    #[serde(default)]
    pub minimize_on_start: bool,
    /// v1.34 托盘常驻：显示托盘图标（默认开，双击图标回主窗口）
    #[serde(default = "default_true")]
    pub tray_icon: bool,
    /// v1.34 托盘常驻：点关闭时收进托盘而不是退出（默认关，避免"关不掉"的困惑）
    #[serde(default)]
    pub tray_on_close: bool,
    /// v1.45 同时下载数量：1~5，默认 3。导入 / 其他版本 / 软件库更新共用一个闸门。
    #[serde(default = "default_max_dl")]
    pub max_dl: u8,
    /// v1.47 保留旧版本：更新替换时把旧文件留一份在包目录 `.versions/<时间戳>/`。
    /// 默认**不保留**（用户定的默认值）；单个包可用 `extra.keep_old` 覆盖。
    #[serde(default)]
    pub keep_old: bool,
    /// v1.54 软件源：网络源 / 离线本地源
    #[serde(default)]
    pub source_mode: SourceMode,
    /// v1.54 自定义网络软件源 URL。空 = 用内置默认（本项目仓库里的 appsource.json）。
    /// 只有「验证并保存」通过才会写进来，见 `App::poll_verify`。
    #[serde(default)]
    pub source_url: String,
    /// v1.54 离线本地源文件：绝对路径，或相对 root 的路径（空 = 没选）
    #[serde(default)]
    pub source_file: String,
    /// v1.87 软件包保存目录（apps 根）。空 = 默认 `<数据目录>/apps`。
    /// 清单里的 `dir` 仍写逻辑路径 `apps/<分类>/<包id>`，解析时按它替换前缀。
    #[serde(default)]
    pub apps_dir: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// v1.45：默认同时下 3 条（需求方指定）
fn default_max_dl() -> u8 {
    3
}

fn default_trash_days() -> u32 {
    30
}

/// v1.62：v1.61 及更早版本的**出厂默认**镜像清单。
///
/// 只在"用户完全没动过、值恰好还是这两条"时用来做一次静默升级（见 `load`），
/// 所以必须逐字一致——不要跟着 `default_mirrors()` 一起改。
const OLD_DEFAULT_MIRRORS: [&str; 2] = ["https://ghfast.top/{url}", "https://gh-proxy.com/{url}"];

/// 默认的 GitHub 加速前缀（用户可清空，清空即纯直连）。
///
/// v1.62：换成实测最快的一批——`fastgit.cc` 613 KB/s。老配置里若是这两条旧默认，
/// `load` 会静默迁移过来；用户自己改过的不动。`fetch::BUILTIN_MIRRORS` 另外兜底。
fn default_mirrors() -> Vec<String> {
    vec![
        "https://fastgit.cc/{url}".to_string(),
        "https://gh-proxy.org/{url}".to_string(),
    ]
}

fn default_icon_size() -> u32 {
    48
}

fn default_ui_scale() -> f32 {
    1.0
}

/// 更新方式（Q2 已定：默认自动静默；条目可在清单里覆盖为 inherit / manual / ignore）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpdateMode {
    /// 自动静默：检查到新版本就直接替换（仍受 FR-08.14 闸门约束）
    #[default]
    Auto,
    /// 手动确认：只提示，用户点「更新此包 / 全部更新」才动
    Manual,
}

impl UpdateMode {
    pub fn label(self) -> &'static str {
        match self {
            UpdateMode::Auto => "自动静默",
            UpdateMode::Manual => "手动确认",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            UpdateMode::Auto => {
                "启动时检查到新版本即自动替换（旧版仍进 .versions），结果在状态行可见"
            }
            UpdateMode::Manual => "只在面板里提示，点按钮才下载替换",
        }
    }

    pub fn from_arg(s: &str) -> Option<UpdateMode> {
        match s.to_ascii_lowercase().as_str() {
            "auto" | "silent" | "自动" | "静默" => Some(UpdateMode::Auto),
            "manual" | "手动" | "提示" => Some(UpdateMode::Manual),
            _ => None,
        }
    }
}

fn default_interval() -> u32 {
    6
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            schema_version: 1,
            view: View::Large,
            icon_size: 48,
            sort: Sort::Name,
            sort_desc: false,
            dark: false,
            window: WindowGeom::default(),
            update_mode: UpdateMode::Auto,
            check_on_start: true,
            update_interval_hours: 6,
            auto_update_max_mb: 0,
            mirrors: default_mirrors(),
            extra_sources: Vec::new(),
            ui_scale: 1.0,
            trash_days: 30,
            expand_programs: false,
            minimize_on_start: false,
            tray_icon: true,
            tray_on_close: false,
            max_dl: default_max_dl(),
            keep_old: false,
            source_mode: SourceMode::Network,
            source_url: String::new(),
            source_file: String::new(),
            apps_dir: String::new(),
            extra: serde_json::Map::new(),
        }
    }
}

impl Settings {
    /// 夹在安全区间：0.8~2.0（设置面板滑块同范围）。手改 settings.json 写进 0 / NaN / 10
    /// 也不会把界面搞没。
    pub fn ui_scale_clamped(&self) -> f32 {
        if self.ui_scale.is_finite() {
            self.ui_scale.clamp(0.8, 2.0)
        } else {
            1.0
        }
    }

    /// 静默更新的下载上限（字节）：0 表示用 512 MB 默认值
    pub fn auto_update_limit_bytes(&self) -> u64 {
        if self.auto_update_max_mb == 0 {
            512u64 << 20
        } else {
            (self.auto_update_max_mb as u64) << 20
        }
    }

    /// v1.54：当前生效的网络软件源地址。没填就用内置默认（本项目的 appsource.json），
    /// 这样"用户不设置时自动填本项目 URL"只有一个真源，界面与取数不会各说一套。
    pub fn source_url_effective(&self) -> String {
        let t = self.source_url.trim();
        if t.is_empty() {
            crate::source::DEFAULT_URL.to_string()
        } else {
            t.to_string()
        }
    }
}

impl Settings {
    pub fn path(root: &Path) -> PathBuf {
        root.join("data").join("settings.json")
    }

    /// 读偏好；文件不存在或损坏一律回落到默认值（不阻塞启动、不弹错）
    pub fn load(root: &Path) -> Self {
        let s = Settings::load_raw(root);
        // v1.87：apps 根全局单值就在这一处落定——所有 `paths::resolve` 之后都按它解析，
        // 于是"改保存目录"只需让这里的值变一下，全仓路径自动跟着走。
        crate::paths::set_root(crate::paths::from_pref(root, &s.apps_dir));
        s
    }

    fn load_raw(root: &Path) -> Self {
        let p = Settings::path(root);
        let Ok(bytes) = std::fs::read(&p) else {
            return Settings::default();
        };
        match serde_json::from_slice::<Settings>(&bytes) {
            Ok(s) => {
                let mut s = s;
                if s.schema_version == 0 {
                    s.schema_version = 1;
                }
                if !matches!(s.icon_size, 64 | 48 | 32) {
                    s.icon_size = 48;
                }
                // v1.62：老版本把当时的两条旧默认值原样写进了 settings.json，
                // 而 `ghfast.top` 已经彻底失效（DNS 解析失败）、`gh-proxy.com` 只剩 60 KB/s。
                // 只要用户没动过（值恰好等于旧默认），就静默换成新的默认；
                // 用户自己加过/删过一条的，一律不动。
                if s.mirrors.len() == OLD_DEFAULT_MIRRORS.len()
                    && s.mirrors
                        .iter()
                        .map(|m| m.trim())
                        .eq(OLD_DEFAULT_MIRRORS.iter().copied())
                {
                    s.mirrors = default_mirrors();
                    // 顺手写回磁盘：不然界面上还显示旧的那两条，用户会以为没生效
                    let _ = s.save(root);
                }
                s
            }
            Err(e) => {
                crate::log::warn(format!("设置解析失败，使用默认值：{e}"));
                Settings::default()
            }
        }
    }

    /// 原子写：.tmp → rename
    pub fn save(&self, root: &Path) -> Result<(), String> {
        let dir = root.join("data");
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建 data 目录失败：{e}"))?;
        let tmp = dir.join("settings.json.tmp");
        let target = dir.join("settings.json");
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| format!("序列化偏好失败：{e}"))?;
        std::fs::write(&tmp, bytes).map_err(|e| format!("写 settings.json.tmp 失败：{e}"))?;
        std::fs::rename(&tmp, &target).map_err(|e| format!("替换 settings.json 失败：{e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("udt-settings-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("data")).expect("建临时目录");
        d
    }

    #[test]
    fn old_default_mirrors_migrate_once() {
        // v1.62：老版本的出厂默认（ghfast.top 已失效）要静默换成新默认
        let root = tmp_root("mig");
        let old = format!(
            r#"{{"mirrors":["{}","{}"]}}"#,
            OLD_DEFAULT_MIRRORS[0], OLD_DEFAULT_MIRRORS[1]
        );
        std::fs::write(root.join("data").join("settings.json"), old).expect("写旧配置");
        let s = Settings::load(&root);
        assert_eq!(s.mirrors, default_mirrors());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn custom_mirrors_are_left_alone() {
        let root = tmp_root("keep");
        let custom = r#"{"mirrors":["https://my.example/{url}"]}"#;
        std::fs::write(root.join("data").join("settings.json"), custom).expect("写自定义配置");
        let s = Settings::load(&root);
        assert_eq!(s.mirrors, vec!["https://my.example/{url}".to_string()]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
