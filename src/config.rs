//! 本地配置：`%APPDATA%\windows-listenbrainz-smtc\config.toml`，
//! 数据目录为同目录下的 `data/`。
//!
//! 旧版把配置/数据放在项目目录（编译时路径 `CARGO_MANIFEST_DIR`），
//! 分发 exe 到其他电脑会写到不存在的路径。首次运行新版时
//! `ensure_storage_migrated` 会把旧文件复制到新目录（不删除旧文件）。
//! 设置环境变量 `WINDOWS_LISTENBRAINZ_SMTC_HOME` 可指定其他目录
//! （便携模式 / 测试）。

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// 应用数据根目录：环境变量覆盖 > %APPDATA% > %LOCALAPPDATA% > exe 所在目录。
pub fn app_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("WINDOWS_LISTENBRAINZ_SMTC_HOME") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    for var in ["APPDATA", "LOCALAPPDATA"] {
        if let Some(base) = std::env::var_os(var) {
            if !base.is_empty() {
                return PathBuf::from(base).join("windows-listenbrainz-smtc");
            }
        }
    }
    // 极端情况（无 APPDATA）：退回 exe 所在目录，至少行为可预期。
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 旧版存储位置（迁移来源）：编译时项目目录，以及 exe 所在目录
/// （便携包把 config.toml 放在 exe 旁边的情形）。
fn legacy_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR"))];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let dir = dir.to_path_buf();
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    let current = app_dir();
    dirs.retain(|dir| dir != &current);
    dirs
}

/// 首次运行新版时，把旧版的 config.toml / data/history.db(+wal/shm) /
/// data/app.log 复制到新目录。目标已存在时跳过，旧文件保留不删。
/// 返回实际迁移到的目标路径列表（供调用方打日志）。
/// 注意：应在打开数据库之前调用；迁移时请先退出旧版实例，
/// 否则复制到的数据库可能不是最新状态。
pub fn ensure_storage_migrated() -> Result<Vec<PathBuf>> {
    let dest_root = app_dir();
    fs::create_dir_all(dest_root.join("data"))
        .with_context(|| format!("创建数据目录失败: {}", dest_root.display()))?;

    // (旧目录下的相对路径, 新目录下的相对路径)
    let files: [(&str, &str); 5] = [
        ("config.toml", "config.toml"),
        ("data/history.db", "data/history.db"),
        ("data/history.db-wal", "data/history.db-wal"),
        ("data/history.db-shm", "data/history.db-shm"),
        ("data/app.log", "data/app.log"),
    ];

    let mut migrated = Vec::new();
    for legacy in legacy_dirs() {
        // 只从第一个真正有旧配置/数据库的目录迁移，避免混搭两个来源。
        let has_legacy_data =
            legacy.join("config.toml").exists() || legacy.join("data").join("history.db").exists();
        if !has_legacy_data {
            continue;
        }
        for (src_rel, dst_rel) in files {
            let src = legacy.join(src_rel);
            let dst = dest_root.join(dst_rel);
            if src.exists() && !dst.exists() {
                fs::copy(&src, &dst)
                    .with_context(|| format!("迁移 {} 到 {} 失败", src.display(), dst.display()))?;
                migrated.push(dst);
            }
        }
        break;
    }
    Ok(migrated)
}

pub fn config_path() -> PathBuf {
    app_dir().join("config.toml")
}

pub fn data_dir() -> PathBuf {
    app_dir().join("data")
}

pub fn db_path() -> PathBuf {
    data_dir().join("history.db")
}

pub fn log_path() -> PathBuf {
    data_dir().join("app.log")
}

fn default_true() -> bool {
    true
}

fn default_threshold() -> f64 {
    50.0
}

/// 关闭主窗口时最小化到系统托盘（继续后台统计）
pub const CLOSE_ACTION_TRAY: &str = "minimize_to_tray";
/// 关闭主窗口时直接退出应用
pub const CLOSE_ACTION_QUIT: &str = "quit";

fn default_close_action() -> String {
    CLOSE_ACTION_TRAY.to_string()
}

/// 默认主题强调色（薄荷绿）
pub const DEFAULT_ACCENT_COLOR: &str = "#34D399";

fn default_accent_color() -> String {
    DEFAULT_ACCENT_COLOR.to_string()
}

/// 解析 `#RRGGBB` / `RRGGBB` 形式的十六进制颜色。
pub fn parse_hex_rgb(input: &str) -> Option<[u8; 3]> {
    let s = input.trim().trim_start_matches('#');
    if s.len() != 6 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some([r, g, b])
}

pub fn rgb_to_hex(rgb: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}

pub fn normalize_accent_color(value: &str) -> String {
    parse_hex_rgb(value)
        .map(rgb_to_hex)
        .unwrap_or_else(|| DEFAULT_ACCENT_COLOR.to_string())
}

fn normalize_close_action(value: &str) -> String {
    if value.eq_ignore_ascii_case(CLOSE_ACTION_QUIT) {
        CLOSE_ACTION_QUIT.to_string()
    } else {
        CLOSE_ACTION_TRAY.to_string()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    /// ListenBrainz User Token（通过 `set-token` 交互写入）
    #[serde(default)]
    pub token: String,
    /// 曲目开始时是否上报 playing_now
    #[serde(default = "default_true")]
    pub playing_now: bool,
    /// 记录门槛：播放到曲长的百分比（与 240 秒取较早者）
    #[serde(default = "default_threshold")]
    pub threshold_percent: f64,
    /// 关闭统计的会话（存 App ID / AUMID）
    #[serde(default)]
    pub disabled_apps: Vec<String>,
    /// ListenBrainz 用户名（用于在 ListenBrainz 页面查看公开统计数据）
    #[serde(default)]
    pub username: String,
    /// 关闭主窗口时的行为：`minimize_to_tray` 或 `quit`
    #[serde(default = "default_close_action")]
    pub close_action: String,
    /// 界面主题强调色（`#RRGGBB`）
    #[serde(default = "default_accent_color")]
    pub accent_color: String,
    /// Windows 11 透明效果（DWM Mica 系统背景 + 半透明面板），对应系统设置「透明效果」
    #[serde(default = "default_true")]
    pub transparency: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            token: String::new(),
            playing_now: true,
            threshold_percent: 50.0,
            disabled_apps: Vec::new(),
            username: String::new(),
            close_action: default_close_action(),
            accent_color: default_accent_color(),
            transparency: true,
        }
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = config_path();
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(&path)
            .with_context(|| format!("读取配置失败: {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text)
            .with_context(|| format!("解析配置失败: {}", path.display()))?;
        cfg.token = cfg.token.trim().to_string();
        cfg.username = cfg.username.trim().to_string();
        cfg.threshold_percent = cfg.threshold_percent.clamp(1.0, 100.0);
        cfg.disabled_apps.retain(|k| !k.trim().is_empty());
        cfg.close_action = normalize_close_action(&cfg.close_action);
        cfg.accent_color = normalize_accent_color(&cfg.accent_color);
        Ok(cfg)
    }

    pub fn load_or_default() -> Self {
        match Self::load() {
            Ok(c) => c,
            Err(e) => {
                crate::log::warn(&format!("{e:#}，使用默认配置"));
                Self::default()
            }
        }
    }

    pub fn save(&self) -> Result<()> {
        fs::create_dir_all(app_dir())?;
        let text = toml::to_string_pretty(self)?;
        let path = config_path();
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, text)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// 关闭主窗口时是否缩小到系统托盘（未识别值按默认行为处理）
    pub fn close_to_tray(&self) -> bool {
        self.close_action != CLOSE_ACTION_QUIT
    }

    /// 会话是否被关闭统计（按会话 key、App ID 或应用显示名任一匹配，忽略大小写）
    pub fn is_disabled(&self, key: &str, app_id: &str, app_name: &str) -> bool {
        self.disabled_apps.iter().any(|k| {
            let k = k.trim();
            !k.is_empty()
                && (k.eq_ignore_ascii_case(key)
                    || (!app_id.is_empty() && k.eq_ignore_ascii_case(app_id))
                    || (!app_name.is_empty() && k.eq_ignore_ascii_case(app_name)))
        })
    }

}

/// ListenBrainz 记录门槛：曲长 × percent 与 4 分钟取较早者。
/// 时长未知（<=0）时回退为 4 分钟。
pub fn threshold_ms(duration_ms: i64, percent: f64) -> i64 {
    let pct = percent.clamp(1.0, 100.0);
    const CAP_MS: i64 = 240_000;
    if duration_ms > 0 {
        (((duration_ms as f64) * pct / 100.0).round() as i64).min(CAP_MS)
    } else {
        CAP_MS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threshold_follows_listenbrainz_rule() {
        // 3 分钟曲目：50% = 90s (< 240s)
        assert_eq!(threshold_ms(180_000, 50.0), 90_000);
        // 10 分钟曲目：50% = 300s，但封顶 240s
        assert_eq!(threshold_ms(600_000, 50.0), 240_000);
        // 时长未知：4 分钟
        assert_eq!(threshold_ms(0, 50.0), 240_000);
        // 自定义 80%：4 分钟曲目 -> 192s (<240s)
        assert_eq!(threshold_ms(240_000, 80.0), 192_000);
    }

    #[test]
    fn close_action_defaults_and_parses() {
        let legacy: Config = toml::from_str("token = \"x\"").unwrap();
        assert_eq!(legacy.close_action, CLOSE_ACTION_TRAY);
        assert!(legacy.close_to_tray());

        let quit: Config = toml::from_str("close_action = \"quit\"").unwrap();
        assert_eq!(quit.close_action, CLOSE_ACTION_QUIT);
        assert!(!quit.close_to_tray());

        let unknown: Config = toml::from_str("close_action = \"bogus\"").unwrap();
        assert!(unknown.close_to_tray());
    }

    #[test]
    fn accent_color_normalizes_and_falls_back() {
        assert_eq!(normalize_accent_color("#34d399"), "#34D399");
        assert_eq!(normalize_accent_color("38bdf8"), "#38BDF8");
        assert_eq!(normalize_accent_color(" #a78bfa "), "#A78BFA");
        assert_eq!(normalize_accent_color("bad"), DEFAULT_ACCENT_COLOR);
        assert_eq!(normalize_accent_color("#12345G"), DEFAULT_ACCENT_COLOR);
        assert_eq!(parse_hex_rgb("#34D399"), Some([52, 211, 153]));
        let legacy: Config = toml::from_str("token = \"x\"").unwrap();
        assert_eq!(legacy.accent_color, DEFAULT_ACCENT_COLOR);
    }
}