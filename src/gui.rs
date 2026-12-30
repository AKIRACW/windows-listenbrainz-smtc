//! 桌面图形界面（eframe/egui 0.28）：按确认的设计稿实现「听歌统计」。
//!
//! 页面：总览 / 播放记录 / 会话管理 / 上报队列 / ListenBrainz / 设置
//! 后台引擎与 CLI `run` 共用 `engine` 模块，界面直接读取同一个 SQLite。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Datelike, Local};
use eframe::egui::{
    self, Align, Align2, Color32, CursorIcon, FontData, FontDefinitions, FontFamily, FontId, Label,
    Layout, Margin, Painter, Pos2, Rect, RichText, Rounding, ScrollArea, Sense, Shape,
    Stroke, TextStyle, Ui, Vec2,
};

use crate::autostart;
use crate::config::{self, Config};
use crate::engine::{self, EngineHandle, EngineShared};
use crate::listenbrainz::{self, LbStats, ValidateOutcome};
use crate::smtc::{PlaybackStatus, SessionSnapshot};
use crate::stats::{self, DayBar, Range, RecentPlay, Summary};
use crate::store::{self, Db, OutboxDetail};
use crate::util;

// ---------------- 配色（Windows 11 Fluent 深色 Mica 材质色板） ----------------
// 主内容区与标题栏共用同一块深蓝灰 Mica 底色，窗口标题栏通过 DWM 强制设为相同颜色，避免出现上下两种材质
const BG: Color32 = Color32::from_rgb(28, 32, 40);
const CARD: Color32 = Color32::from_rgb(43, 47, 56);
const CARD2: Color32 = Color32::from_rgb(58, 63, 75);
const BORDER_SOFT: Color32 = Color32::from_rgb(54, 60, 72);
const TEXT: Color32 = Color32::from_rgb(255, 255, 255);
const MUTED: Color32 = Color32::from_rgb(170, 175, 186);
const BLUE: Color32 = Color32::from_rgb(110, 170, 250);
const PURPLE: Color32 = Color32::from_rgb(180, 150, 250);
const AMBER: Color32 = Color32::from_rgb(250, 200, 90);
const RED: Color32 = Color32::from_rgb(248, 113, 113);

/// 当前主题强调色（0xRRGGBB），由设置页实时修改。
static THEME_RGB: AtomicU32 = AtomicU32::new(0x34D399);

/// 当前「透明效果」开关状态（Windows 11 Mica 半透明窗口材质）。
static TRANSPARENCY: AtomicBool = AtomicBool::new(false);

fn transparency_on() -> bool {
    TRANSPARENCY.load(Ordering::Relaxed)
}

fn set_transparency_enabled(on: bool) {
    TRANSPARENCY.store(on, Ordering::Relaxed);
}

fn accent() -> Color32 {
    let v = THEME_RGB.load(Ordering::Relaxed);
    Color32::from_rgb(((v >> 16) & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, (v & 0xFF) as u8)
}

fn set_accent(c: Color32) {
    let v = ((c.r() as u32) << 16) | ((c.g() as u32) << 8) | c.b() as u32;
    THEME_RGB.store(v, Ordering::Relaxed);
}

/// 根据强调色亮度选择实心按钮上的前景色，保证可读性。
fn on_accent() -> Color32 {
    let c = accent();
    let luma = 299 * c.r() as u32 + 587 * c.g() as u32 + 114 * c.b() as u32;
    if luma > 145_000 {
        Color32::from_rgb(8, 24, 18)
    } else {
        Color32::from_rgb(248, 250, 252)
    }
}

fn alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

/// 主内容区背景：
/// - 透明效果开启时由应用内磨砂亚克力材质铺底，面板本身保持透明（与侧栏共用同一背景）；
/// - 关闭时使用与标题栏一致的深蓝灰不透明底色。
fn background() -> Color32 {
    if transparency_on() {
        Color32::TRANSPARENT
    } else {
        BG
    }
}


/// 卡片表面：透明模式下使用半透明磨砂层，透出亚克力背景的壁纸色彩。
fn card_fill() -> Color32 {
    if transparency_on() {
        Color32::from_rgba_unmultiplied(46, 51, 62, 196)
    } else {
        CARD
    }
}

/// 次级填充表面（输入框/标签/进度条轨道等）。
fn card2_fill() -> Color32 {
    if transparency_on() {
        Color32::from_rgba_unmultiplied(69, 76, 91, 218)
    } else {
        CARD2
    }
}

/// 细边框：透明模式下改为低对比度的白色磨砂描边，避免深色硬线割裂。
fn border_soft() -> Color32 {
    if transparency_on() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 26)
    } else {
        BORDER_SOFT
    }
}

/// Windows 11：初始化窗口材质。透明效果开启时启用 DWM Mica 系统背景并把标题栏交还系统 Mica 着色；
/// 关闭时使用不透明标题栏 + 内容区同色。返回实际是否启用了透明效果。
#[cfg(target_os = "windows")]
fn window_raw_handle(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = cc.window_handle().ok()?;
    let RawWindowHandle::Win32(w) = handle.as_raw() else {
        return None;
    };
    Some(w.hwnd.get())
}

#[cfg(not(target_os = "windows"))]
fn window_raw_handle(_cc: &eframe::CreationContext<'_>) -> Option<isize> {
    None
}

#[cfg(target_os = "windows")]
fn apply_window_material(cc: &eframe::CreationContext<'_>, transparent: bool) -> bool {
    match window_raw_handle(cc) {
        Some(raw) => apply_window_material_raw(raw as *mut core::ffi::c_void, transparent),
        None => false,
    }
}

#[cfg(not(target_os = "windows"))]
fn apply_window_material(_cc: &eframe::CreationContext<'_>, _transparent: bool) -> bool {
    false
}

/// 设置窗口材质（可在运行中切换透明效果时再次调用）。
/// 透明效果开启时尝试启用 DWM Mica 标题栏；界面主体由应用内 Mica 壁纸材质渲染（兼容 OpenGL 窗口），
/// 因此无论 DWM 是否支持 Mica，透明效果开关都可用。返回是否处于透明效果开启状态。
#[cfg(target_os = "windows")]
fn apply_window_material_raw(raw: *mut core::ffi::c_void, transparent: bool) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMSBT_MAINWINDOW, DWMSBT_NONE, DWMWA_BORDER_COLOR,
        DWMWA_CAPTION_COLOR, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_TEXT_COLOR,
        DWMWA_USE_IMMERSIVE_DARK_MODE,
    };

    let hwnd = HWND(raw);
    // DWM COLORREF 为 0x00BBGGRR
    let colorref = |c: Color32| -> u32 {
        (c.r() as u32) | ((c.g() as u32) << 8) | ((c.b() as u32) << 16)
    };
    let dark = 1i32;
    unsafe {
        // Windows 10 1809+：深色标题栏
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        if transparent {
            // Windows 11 22H2+：尝试 Mica 主窗口背景（标题栏跟随壁纸着色）
            let backdrop = DWMSBT_MAINWINDOW.0;
            let mica_ok = DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE,
                &backdrop as *const i32 as *const core::ffi::c_void,
                std::mem::size_of::<i32>() as u32,
            )
            .is_ok();
            if mica_ok {
                let default_color = 0xFFFF_FFFFu32;
                for attr in [DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_BORDER_COLOR] {
                    let _ = DwmSetWindowAttribute(
                        hwnd,
                        attr,
                        &default_color as *const u32 as *const core::ffi::c_void,
                        std::mem::size_of::<u32>() as u32,
                    );
                }
            } else {
                let caption = colorref(Color32::from_rgb(24, 29, 38));
                let text = colorref(TEXT);
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_CAPTION_COLOR,
                    &caption as *const u32 as *const core::ffi::c_void,
                    std::mem::size_of::<u32>() as u32,
                );
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_TEXT_COLOR,
                    &text as *const u32 as *const core::ffi::c_void,
                    std::mem::size_of::<u32>() as u32,
                );
            }
            return true;
        }
        // 不透明模式：关闭系统背景，标题栏染成与内容区相同颜色
        let none = DWMSBT_NONE.0;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &none as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let caption = colorref(BG);
        let text = colorref(TEXT);
        let border = colorref(Color32::from_rgb(43, 47, 56));
        for (attr, value) in [
            (DWMWA_CAPTION_COLOR, caption),
            (DWMWA_TEXT_COLOR, text),
            (DWMWA_BORDER_COLOR, border),
        ] {
            let _ = DwmSetWindowAttribute(
                hwnd,
                attr,
                &value as *const u32 as *const core::ffi::c_void,
                std::mem::size_of::<u32>() as u32,
            );
        }
    }
    false
}
#[cfg(not(target_os = "windows"))]
fn apply_window_material_raw(_raw: *mut core::ffi::c_void, _transparent: bool) -> bool {
    false
}

/// 全局字号缩放：微软雅黑在相同字号下视觉偏小，整体约放大 16%（大标题约 8%）。
fn font_size(base: f32) -> f32 {
    if base >= 20.0 {
        base * 1.08
    } else {
        base * 1.16
    }
}

/// 页面标题区块：Windows 11 设置页风格的大标题 + 说明文字。
fn page_heading(ui: &mut Ui, _kicker: &str, title: &str, subtitle: &str) {
    ui.vertical(|ui| {
        ui.label(RichText::new(title).size(font_size(28.0)).color(TEXT).strong());
        ui.add_space(3.0);
        ui.label(RichText::new(subtitle).size(font_size(13.0)).color(MUTED));
    });
}

const THEME_PRESETS: [(&str, [u8; 3]); 12] = [
    ("Windows 蓝", [0, 120, 215]),
    ("海蓝", [0, 153, 188]),
    ("薄荷绿", [52, 211, 153]),
    ("翠绿", [16, 137, 62]),
    ("天空蓝", [56, 189, 248]),
    ("紫罗兰", [167, 139, 250]),
    ("珊瑚橙", [251, 146, 60]),
    ("玫瑰粉", [244, 114, 182]),
    ("琥珀金", [251, 191, 36]),
    ("青碧", [45, 212, 191]),
    ("绯红", [248, 113, 113]),
    ("石墨灰", [105, 112, 120]),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Overview,
    History,
    Sessions,
    Outbox,
    ListenBrainz,
    Settings,
}

impl Page {
    fn label(self) -> &'static str {
        match self {
            Page::Overview => "总览",
            Page::History => "播放记录",
            Page::Sessions => "会话管理",
            Page::Outbox => "上报队列",
            Page::ListenBrainz => "ListenBrainz",
            Page::Settings => "设置",
        }
    }
}

// ==================== 启动入口 ====================

pub fn run() -> eframe::Result<()> {
    // 启动前的准备（配置文件/数据库）
    let _ = std::fs::create_dir_all(config::data_dir());
    if !config::config_path().exists() {
        let _ = Config::default().save();
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1440.0, 900.0])
            .with_min_inner_size([1120.0, 700.0])
            .with_title("听歌统计 · ListenBrainz SMTC")
            .with_decorations(false)
            .with_resizable(true)
            .with_icon(Arc::new(build_app_icon())),
        centered: true,
        ..Default::default()
    };

    eframe::run_native(
        "听歌统计",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

struct App {
    db: Db,
    shared: Arc<EngineShared>,
    engine: Option<EngineHandle>,
    startup_error: Option<String>,

    page: Page,
    range: Range,

    last_refresh: Instant,
    summary: Summary,
    recent: Vec<RecentPlay>,
    history: Vec<RecentPlay>,
    daily: Vec<DayBar>,
    outbox: Vec<OutboxDetail>,
    pending_count: i64,
    today_scrobbled: i64,

    // 设置表单
    token_input: String,
    token_status: Option<(Color32, String)>,
    token_checking: bool,
    token_rx: Option<Receiver<ValidateOutcome>>,
    username_input: String,
    playing_now: bool,
    threshold_percent: f64,
    settings_initialized: bool,
    autostart_enabled: bool,
    accent_edit: [u8; 3],
    /// 透明效果（Windows 11 Mica）当前是否生效
    transparency: bool,
    /// 主窗口原生句柄（用于运行中切换 DWM 材质）
    window_raw: Option<isize>,
    /// Mica 壁纸材质纹理（透明效果开启时作为窗口背景，半透明表面叠加其上）
    acrylic_tex: Option<egui::TextureHandle>,

    // 系统托盘与窗口关闭行为
    tray: Option<tray_icon::TrayIcon>,
    tray_error: Option<String>,
    exit_requested: Arc<AtomicBool>,

    // ListenBrainz 页面
    lb_range: &'static str,
    lb_loading: bool,
    lb_stats: Option<LbStats>,
    lb_error: Option<String>,
    lb_rx: Option<Receiver<Result<LbStats, String>>>,
    lb_loaded_for: Option<(String, &'static str)>,
    lb_auto_loaded: bool,
    /// 当前展示的 ListenBrainz 数据的获取时间（Unix 秒），来自本地缓存或最新请求
    lb_fetched_at: Option<i64>,

    // 图片纹理缓存
    cover_texture: Option<egui::TextureHandle>,
    cover_key: Option<String>,
    app_icon_textures: HashMap<String, egui::TextureHandle>,

    toast: Option<(String, Instant)>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let cfg = Config::load_or_default();
        let accent_rgb = config::parse_hex_rgb(&cfg.accent_color).unwrap_or([52, 211, 153]);
        set_accent(Color32::from_rgb(accent_rgb[0], accent_rgb[1], accent_rgb[2]));
        install_fonts(&cc.egui_ctx);
        install_visuals(&cc.egui_ctx);
        let window_raw = window_raw_handle(&cc);
        let transparency = apply_window_material(&cc, cfg.transparency);
        set_transparency_enabled(transparency);

        let db = match store::open() {
            Ok(db) => db,
            Err(e) => {
                // 极端情况：数据库打不开，仍显示界面并提示
                let fallback = rusqlite::Connection::open_in_memory()
                    .map(|c| std::sync::Arc::new(std::sync::Mutex::new(c)))
                    .expect("in-memory sqlite");
                eprintln!("打开数据库失败: {e:#}");
                return Self::with_error(fallback, format!("打开数据库失败: {e:#}"));
            }
        };
        if let Ok(conn) = db.lock() {
            let _ = store::cleanup_stale_active(&conn);
        }
        let engine = match engine::start(db.clone(), cfg.clone()) {
            Ok(h) => Some(h),
            Err(e) => {
                let msg = format!("启动后台监听失败: {e:#}");
                eprintln!("{msg}");
                None
            }
        };
        let shared = engine
            .as_ref()
            .map(|h| h.shared.clone())
            .unwrap_or_else(|| Arc::new(EngineShared::new(cfg.clone())));

        let (tray, tray_error) = match build_tray_icon() {
            Ok(t) => (Some(t), None),
            Err(e) => {
                let msg = format!("创建系统托盘图标失败: {e:#}");
                crate::log::warn(&msg);
                (None, Some(msg))
            }
        };
        let exit_requested = Arc::new(AtomicBool::new(false));
        if tray.is_some() {
            spawn_tray_listener(exit_requested.clone());
        }

        let mut app = Self {
            db,
            shared,
            engine,
            startup_error: None,
            page: Page::Overview,
            range: Range::Today,
            last_refresh: Instant::now() - Duration::from_secs(10),
            summary: Summary::default(),
            recent: Vec::new(),
            history: Vec::new(),
            daily: Vec::new(),
            outbox: Vec::new(),
            pending_count: 0,
            today_scrobbled: 0,
            token_input: String::new(),
            token_status: None,
            token_checking: false,
            token_rx: None,
            username_input: cfg.username.clone(),
            playing_now: cfg.playing_now,
            threshold_percent: cfg.threshold_percent,
            settings_initialized: false,
            autostart_enabled: autostart::is_enabled(),
            accent_edit: accent_rgb,
            transparency,
            window_raw,
            acrylic_tex: Some(build_acrylic_texture(&cc.egui_ctx)),
            tray,
            tray_error,
            exit_requested,
            lb_range: "this_month",
            lb_loading: false,
            lb_stats: None,
            lb_error: None,
            lb_rx: None,
            lb_loaded_for: None,
            lb_auto_loaded: false,
            lb_fetched_at: None,
            cover_texture: None,
            cover_key: None,
            app_icon_textures: HashMap::new(),
            toast: None,
        };
        app.refresh();
        app
    }

    fn with_error(db: Db, msg: String) -> Self {
        let cfg = Config::default();
        Self {
            db,
            shared: Arc::new(EngineShared::new(cfg.clone())),
            engine: None,
            startup_error: Some(msg),
            page: Page::Overview,
            range: Range::Today,
            last_refresh: Instant::now() - Duration::from_secs(10),
            summary: Summary::default(),
            recent: Vec::new(),
            history: Vec::new(),
            daily: Vec::new(),
            outbox: Vec::new(),
            pending_count: 0,
            today_scrobbled: 0,
            token_input: String::new(),
            token_status: None,
            token_checking: false,
            token_rx: None,
            username_input: cfg.username,
            playing_now: cfg.playing_now,
            threshold_percent: cfg.threshold_percent,
            settings_initialized: false,
            autostart_enabled: autostart::is_enabled(),
            accent_edit: [52, 211, 153],
            transparency: false,
            window_raw: None,
            acrylic_tex: None,
            tray: None,
            tray_error: None,
            exit_requested: Arc::new(AtomicBool::new(false)),
            lb_range: "this_month",
            lb_loading: false,
            lb_stats: None,
            lb_error: None,
            lb_rx: None,
            lb_loaded_for: None,
            lb_auto_loaded: false,
            lb_fetched_at: None,
            cover_texture: None,
            cover_key: None,
            app_icon_textures: HashMap::new(),
            toast: None,
        }
    }

    fn refresh(&mut self) {
        let today_start = Range::Today.start_ts();
        if let Ok(conn) = self.db.lock() {
            self.summary = stats::summary(&conn, self.range).unwrap_or_default();
            self.recent = stats::recent_plays(&conn, 6).unwrap_or_default();
            self.history = stats::recent_plays(&conn, 200).unwrap_or_default();
            self.daily = stats::daily_activity(&conn, 7).unwrap_or_default();
            self.outbox = store::outbox_details(&conn).unwrap_or_default();
            self.pending_count = store::outbox_count(&conn).unwrap_or(0);
            self.today_scrobbled = store::scrobbled_since(&conn, today_start).unwrap_or(0);
        }
    }

    fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    /// 实时切换 DWM Mica 透明材质并保存配置
    fn apply_transparency(&mut self, on: bool) {
        if on {
            let ok = match self.window_raw {
                Some(raw) => apply_window_material_raw(raw as *mut std::ffi::c_void, true),
                None => false,
            };
            if !ok {
                self.toast("当前系统不支持透明效果，已保持不透明");
                return;
            }
        } else if let Some(raw) = self.window_raw {
            let _ = apply_window_material_raw(raw as *mut std::ffi::c_void, false);
        }
        self.transparency = on;
        set_transparency_enabled(on);
        let mut cfg = self.shared.config();
        if cfg.transparency != on {
            cfg.transparency = on;
            self.save_config(
                cfg,
                Some(if on {
                    "已开启透明效果（磨砂亚克力）"
                } else {
                    "已关闭透明效果"
                }),
            );
        } else {
            self.toast(if on {
                "已开启透明效果（磨砂亚克力）"
            } else {
                "已关闭透明效果"
            });
        }
    }

    /// 应用并保存主题强调色（同时实时更新界面与配置）
    fn apply_accent_color(&mut self, rgb: [u8; 3], toast: Option<&str>) {
        set_accent(Color32::from_rgb(rgb[0], rgb[1], rgb[2]));
        self.accent_edit = rgb;
        let hex = config::rgb_to_hex(rgb);
        let mut cfg = self.shared.config();
        if cfg.accent_color != hex {
            cfg.accent_color = hex;
            self.save_config(cfg, toast);
        } else if let Some(t) = toast {
            self.toast(t);
        }
    }

    /// 保存配置：写文件 + 更新共享配置（引擎约 1 秒内通过文件 mtime 热加载）
    fn save_config(&mut self, cfg: Config, toast: Option<&str>) {
        match cfg.save() {
            Ok(_) => {
                self.shared.update_config(cfg);
                if let Some(t) = toast {
                    self.toast(t);
                }
            }
            Err(e) => self.toast(format!("保存配置失败: {e:#}")),
        }
    }

    fn set_session_enabled(&mut self, snap: &SessionSnapshot, enabled: bool) {
        let mut cfg = self.shared.config();
        let store_key = if !snap.app_id.is_empty() && snap.app_id != "-" {
            snap.app_id.clone()
        } else {
            snap.key.clone()
        };
        cfg.disabled_apps.retain(|k| {
            !(k.eq_ignore_ascii_case(&snap.key)
                || (!snap.app_id.is_empty() && k.eq_ignore_ascii_case(&snap.app_id))
                || (!snap.app_name.is_empty() && k.eq_ignore_ascii_case(&snap.app_name)))
        });
        if !enabled {
            cfg.disabled_apps.push(store_key);
        }
        self.save_config(
            cfg,
            Some(if enabled {
                "已开启该会话统计，立即生效"
            } else {
                "已关闭该会话统计，立即生效"
            }),
        );
    }

    fn start_token_check(&mut self) {
        let token = self.token_input.trim().to_string();
        if token.is_empty() {
            self.token_status = Some((AMBER, "请先输入 User Token".into()));
            return;
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let outcome = listenbrainz::validate_token(&token);
            let _ = tx.send(outcome);
        });
        self.token_rx = Some(rx);
        self.token_checking = true;
        self.token_status = Some((MUTED, "正在校验 Token ...".into()));
    }

    fn persist_username(&mut self) {
        let name = self.username_input.trim().to_string();
        let mut cfg = self.shared.config();
        if cfg.username != name {
            cfg.username = name;
            let _ = cfg.save();
            self.shared.update_config(cfg);
        }
    }

    /// 首次进入 ListenBrainz 页面时，如果已有保存的用户名则自动加载（先读缓存再刷新）
    fn maybe_auto_load_lb(&mut self) {
        if self.page != Page::ListenBrainz || self.lb_auto_loaded {
            return;
        }
        let cfg = self.shared.config();
        if self.username_input.trim().is_empty() && !cfg.username.is_empty() {
            self.username_input = cfg.username.clone();
        }
        if !self.username_input.trim().is_empty() {
            self.lb_auto_loaded = true;
            self.start_lb_fetch();
        }
    }

    fn start_lb_fetch(&mut self) {
        let user = self.username_input.trim().to_string();
        if user.is_empty() {
            self.lb_error = Some("请先在下方填写 ListenBrainz 用户名".into());
            return;
        }
        let range = self.lb_range;
        self.lb_loaded_for = Some((user.clone(), range));
        self.lb_error = None;

        // 在最新数据返回前，先同步读取本地缓存并立即展示
        let cached = self
            .db
            .lock()
            .ok()
            .and_then(|conn| store::lb_cache_get(&conn, &user, range).ok().flatten())
            .and_then(|(ts, json)| {
                serde_json::from_str::<LbStats>(&json)
                    .ok()
                    .map(|stats| (ts, stats))
            });
        match cached {
            Some((ts, stats)) => {
                self.lb_stats = Some(stats);
                self.lb_fetched_at = Some(ts);
            }
            None => {
                self.lb_stats = None;
                self.lb_fetched_at = None;
            }
        }
        self.lb_loading = true;

        let (tx, rx) = mpsc::channel();
        let user_for_thread = user.clone();
        std::thread::spawn(move || {
            let res = listenbrainz::fetch_user_stats(&user_for_thread, range);
            let _ = tx.send(res);
        });
        self.lb_rx = Some(rx);
    }

    fn poll_background(&mut self) {
        if let Some(rx) = &self.token_rx {
            if let Ok(outcome) = rx.try_recv() {
                self.token_checking = false;
                self.token_rx = None;
                match outcome {
                    ValidateOutcome::Valid(_) => {
                        let mut cfg = self.shared.config();
                        cfg.token = self.token_input.trim().to_string();
                        // 如果文件里已有 username 变更也保留当前界面值
                        cfg.username = self.username_input.trim().to_string();
                        self.token_input.clear();
                        self.token_status = Some((accent(), "校验通过，Token 已保存".into()));
                        self.save_config(cfg, Some("Token 校验通过并已保存"));
                    }
                    ValidateOutcome::Invalid(msg) => {
                        self.token_status = Some((RED, format!("Token 无效: {msg}")));
                    }
                    ValidateOutcome::NetworkError(msg) => {
                        self.token_status =
                            Some((AMBER, format!("网络不可用，未保存: {msg}")));
                    }
                }
            }
        }
        if let Some(rx) = &self.lb_rx {
            if let Ok(res) = rx.try_recv() {
                self.lb_loading = false;
                self.lb_rx = None;
                let current = self.lb_loaded_for.clone();
                match res {
                    Ok(stats) => {
                        let now_ts = Local::now().timestamp();
                        if let Some((user, range)) = current {
                            if let Ok(json) = serde_json::to_string(&stats) {
                                if let Ok(conn) = self.db.lock() {
                                    let _ = store::lb_cache_save(
                                        &conn, &user, range, now_ts, &json,
                                    );
                                }
                            }
                        }
                        self.lb_stats = Some(stats);
                        self.lb_fetched_at = Some(now_ts);
                        self.lb_error = None;
                    }
                    Err(e) => {
                        // 获取失败时保留已显示的本地缓存，仅记录错误供界面提示
                        self.lb_error = Some(e);
                    }
                }
            }
        }
    }
}

impl eframe::App for App {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // 窗口底层始终用不透明深色清屏，透明模式由应用内 Mica 壁纸材质绘制背景
        BG.to_normalized_gamma_f32()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if ctx.input(|i| i.viewport().close_requested())
            && self.shared.config().close_to_tray()
            && !self.exit_requested.load(Ordering::SeqCst)
        {
            // 关闭窗口时仅隐藏到系统托盘，后台统计继续运行
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        self.poll_background();
        apply_accent_visuals(ctx);
        if self.last_refresh.elapsed() >= Duration::from_millis(800) {
            self.last_refresh = Instant::now();
            self.refresh();
        }
        ctx.request_repaint_after(Duration::from_millis(250));

        // 透明效果：先在整个窗口底层绘制 Mica 壁纸材质（模糊壁纸 + 深色着色），
        // 透明效果：在各面板内容之前绘制磨砂亚克力背景（强模糊壁纸 + 深色着色 + 细颗粒磨砂），
        // 侧栏与内容区共用同一背景完全融为一体，卡片再以半透明磨砂表面叠加其上。
        let acrylic_tex = if self.transparency {
            self.acrylic_tex.clone()
        } else {
            None
        };
        let sidebar_bg = if self.transparency {
            Color32::TRANSPARENT
        } else {
            // 不透明模式下侧栏与内容区也使用同一底色，整个窗口是一块连续平面
            BG
        };
        let central_bg = if self.transparency {
            Color32::TRANSPARENT
        } else {
            BG
        };
        let title_bg = if self.transparency {
            Color32::TRANSPARENT
        } else {
            BG
        };

        // 自定义标题栏：无系统边框，和侧栏/内容区共用同一份亚克力背景，完全融为一体
        egui::TopBottomPanel::top("titlebar")
            .exact_height(44.0)
            .show_separator_line(false)
            .frame(egui::Frame::none().fill(title_bg))
            .show(ctx, |ui| {
                if let Some(tex) = &acrylic_tex {
                    paint_acrylic_panel(ui, tex);
                }
                self.title_bar(ui);
            });
        handle_window_resize(ctx);

        // 侧边栏
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .show_separator_line(false)
            .exact_width(228.0)
            .frame(
                egui::Frame::none()
                    .fill(sidebar_bg)
                    .inner_margin(Margin::symmetric(12.0, 16.0)),
            )
            .show(ctx, |ui| {
                if let Some(tex) = &acrylic_tex {
                    paint_acrylic_panel(ui, tex);
                }
                self.sidebar(ui);
            });

        if self.page == Page::ListenBrainz {
            self.maybe_auto_load_lb();
        }

        // 主内容
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(central_bg)
                    .inner_margin(Margin::symmetric(28.0, 22.0)),
            )
            .show(ctx, |ui| {
                if let Some(tex) = &acrylic_tex {
                    paint_acrylic_panel(ui, tex);
                }
                if let Some(err) = self.startup_error.clone() {
                    card(ui, |ui| {
                        ui.colored_label(RED, err);
                    });
                    return;
                }
                match self.page {
                    Page::Overview => self.page_overview(ui),
                    Page::History => self.page_history(ui),
                    Page::Sessions => self.page_sessions(ui),
                    Page::Outbox => self.page_outbox(ui),
                    Page::ListenBrainz => self.page_listenbrainz(ui),
                    Page::Settings => self.page_settings(ui),
                }
            });

        // Toast
        if let Some((msg, at)) = self.toast.clone() {
            if at.elapsed() < Duration::from_secs(3) {
                egui::Area::new(egui::Id::new("toast"))
                    .anchor(Align2::CENTER_BOTTOM, vec2(0.0, -24.0))
                    .show(ctx, |ui| {
                        egui::Frame::none()
                            .fill(card_fill())
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(78, 84, 98)))
                            .rounding(Rounding::same(8.0))
                            .inner_margin(Margin::symmetric(20.0, 10.0))
                            .show(ui, |ui| {
                                ui.label(RichText::new(&msg).size(font_size(13.0)).color(TEXT));
                            });
                    });
            } else {
                self.toast = None;
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.tray = None;
        if let Some(h) = self.engine.take() {
            h.stop();
        }
    }
}

/// 无边框窗口的 5px 边缘缩放热区（左/右/上/下与四角）。
fn handle_window_resize(ctx: &egui::Context) {
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    if maximized {
        return;
    }
    let screen = ctx.screen_rect();
    let edge = 5.0;
    let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else {
        return;
    };
    let left = pos.x <= screen.left() + edge;
    let right = pos.x >= screen.right() - edge;
    let top = pos.y <= screen.top() + edge;
    let bottom = pos.y >= screen.bottom() - edge;
    let dir = match (left, right, top, bottom) {
        (true, _, true, _) => Some(egui::viewport::ResizeDirection::NorthWest),
        (_, true, true, _) => Some(egui::viewport::ResizeDirection::NorthEast),
        (true, _, _, true) => Some(egui::viewport::ResizeDirection::SouthWest),
        (_, true, _, true) => Some(egui::viewport::ResizeDirection::SouthEast),
        (true, _, _, _) => Some(egui::viewport::ResizeDirection::West),
        (_, true, _, _) => Some(egui::viewport::ResizeDirection::East),
        (_, _, true, _) => Some(egui::viewport::ResizeDirection::North),
        (_, _, _, true) => Some(egui::viewport::ResizeDirection::South),
        _ => None,
    };
    if let Some(dir) = dir {
        let cursor = match dir {
            egui::viewport::ResizeDirection::North | egui::viewport::ResizeDirection::South => {
                egui::CursorIcon::ResizeVertical
            }
            egui::viewport::ResizeDirection::East | egui::viewport::ResizeDirection::West => {
                egui::CursorIcon::ResizeHorizontal
            }
            egui::viewport::ResizeDirection::NorthWest
            | egui::viewport::ResizeDirection::SouthEast => egui::CursorIcon::ResizeNwSe,
            _ => egui::CursorIcon::ResizeNeSw,
        };
        ctx.set_cursor_icon(cursor);
        if ctx.input(|i| i.pointer.primary_pressed()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
        }
    }
}

/// 在面板内容之前铺一层磨砂亚克力背景（按面板在窗口中的位置映射纹理 UV），
/// 再叠加深色着色。侧栏与主内容使用同一份背景参数，因此二者完全融为一体。
fn paint_acrylic_panel(ui: &Ui, tex: &egui::TextureHandle) {
    let rect = ui.clip_rect();
    let screen = ui.ctx().screen_rect();
    if screen.width() <= 1.0 || screen.height() <= 1.0 || rect.width() <= 1.0 {
        return;
    }
    let uv = Rect::from_min_max(
        pos2(
            (rect.min.x - screen.min.x) / screen.width(),
            (rect.min.y - screen.min.y) / screen.height(),
        ),
        pos2(
            (rect.max.x - screen.min.x) / screen.width(),
            (rect.max.y - screen.min.y) / screen.height(),
        ),
    );
    let p = ui.painter();
    p.image(tex.id(), rect, uv, Color32::WHITE);
    p.rect_filled(
        rect,
        Rounding::ZERO,
        Color32::from_rgba_unmultiplied(18, 22, 30, 122),
    );
}

// ==================== 侧边栏 ====================

impl App {
    /// 自定义一体化标题栏：绘制品牌标识与窗口控制按钮，空白区域可拖动/双击最大化。
    /// 背景已由 TopBottomPanel 先绘制（与侧栏、内容区同一份材质），此处只负责内容。
    fn title_bar(&mut self, ui: &mut Ui) {
        let rect = ui.max_rect();
        let ctx = ui.ctx().clone();
        let btn_w = 46.0_f32;
        let drag_rect =
            Rect::from_min_max(rect.min, pos2(rect.max.x - btn_w * 3.0, rect.max.y));
        let drag = ui.interact(
            drag_rect,
            egui::Id::new("win_title_drag"),
            Sense::click_and_drag(),
        );
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        if drag.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if drag.double_clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
        }

        let p = ui.painter();
        let logo = Rect::from_min_size(
            pos2(rect.left() + 16.0, rect.center().y - 11.0),
            vec2(22.0, 22.0),
        );
        draw_logo(p, logo);
        p.text(
            pos2(logo.right() + 10.0, rect.center().y),
            Align2::LEFT_CENTER,
            "听歌统计",
            FontId::proportional(font_size(13.5)),
            TEXT,
        );
        p.text(
            pos2(rect.left() + 130.0, rect.center().y + 1.0),
            Align2::LEFT_CENTER,
            "ListenBrainz · SMTC",
            FontId::proportional(font_size(9.5)),
            MUTED,
        );

        // 窗口控制按钮：最小化 / 最大化（还原） / 关闭
        for (i, kind) in ["min", "max", "close"].iter().enumerate() {
            let x0 = rect.right() - btn_w * (3.0 - i as f32);
            let br = Rect::from_min_size(pos2(x0, rect.top()), vec2(btn_w, rect.height()));
            let resp = ui.interact(br, egui::Id::new(("win_btn", i)), Sense::click());
            if resp.hovered() {
                let fill = if *kind == "close" {
                    Color32::from_rgb(196, 43, 28)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 18)
                };
                ui.painter().rect_filled(br, Rounding::ZERO, fill);
            }
            let c = br.center();
            let s = Stroke::new(1.2_f32, Color32::WHITE);
            match *kind {
                "min" => {
                    ui.painter()
                        .line_segment([pos2(c.x - 5.0, c.y), pos2(c.x + 5.0, c.y)], s);
                }
                "max" => {
                    if maximized {
                        ui.painter().rect_stroke(
                            Rect::from_min_size(pos2(c.x - 5.0, c.y - 3.0), vec2(8.0, 8.0)),
                            Rounding::same(1.0),
                            Stroke::new(1.0_f32, Color32::WHITE),
                        );
                        ui.painter().rect_stroke(
                            Rect::from_min_size(pos2(c.x - 3.0, c.y - 5.0), vec2(8.0, 8.0)),
                            Rounding::same(1.0),
                            Stroke::new(1.0_f32, Color32::WHITE),
                        );
                    } else {
                        ui.painter().rect_stroke(
                            Rect::from_min_size(pos2(c.x - 5.0, c.y - 5.0), vec2(10.0, 10.0)),
                            Rounding::same(1.0),
                            s,
                        );
                    }
                }
                _ => {
                    ui.painter().line_segment(
                        [pos2(c.x - 5.0, c.y - 5.0), pos2(c.x + 5.0, c.y + 5.0)],
                        s,
                    );
                    ui.painter().line_segment(
                        [pos2(c.x + 5.0, c.y - 5.0), pos2(c.x - 5.0, c.y + 5.0)],
                        s,
                    );
                }
            }
            if resp.clicked() {
                match *kind {
                    "min" => ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true)),
                    "max" => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized))
                    }
                    _ => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                }
            }
        }
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        // 侧栏与主内容共用同一份背景（标题栏 / 侧栏 / 内容区一体），无分割线也无独立底色
        ui.add_space(2.0);

        // 导航：平面列表 + 左侧主题色短指示条（WinUI NavigationView）
        let top_pages = [Page::Overview, Page::History, Page::Sessions, Page::Outbox, Page::ListenBrainz];
        for page in top_pages {
            let selected = self.page == page;
            if nav_item(ui, page, selected) {
                self.page = page;
                if page == Page::ListenBrainz {
                    self.maybe_auto_load_lb();
                }
            }
        }
        ui.add_space(10.0);
        let selected = self.page == Page::Settings;
        if nav_item(ui, Page::Settings, selected) {
            self.page = Page::Settings;
        }

        // 底部状态区
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
            let dot = pos2(rect.left() + 8.0, rect.center().y);
            ui.painter().circle_filled(dot, 3.5, accent());
            ui.painter().text(
                pos2(dot.x + 10.0, rect.center().y),
                Align2::LEFT_CENTER,
                "正在监听 SMTC",
                FontId::proportional(font_size(12.0)),
                Color32::from_rgb(205, 205, 205),
            );
            ui.painter().text(
                pos2(rect.right() - 2.0, rect.center().y),
                Align2::RIGHT_CENTER,
                format!("v{}", env!("CARGO_PKG_VERSION")),
                FontId::proportional(font_size(10.0)),
                Color32::from_rgb(118, 118, 118),
            );
            ui.add_space(6.0);
            // 在 bottom_up 布局里用独立的 top_down 子布局承载卡片：
            // 既固定了卡片所在区域（不会盖住状态行），又保证卡片内部按“封面信息在上、进度条在下”排列
            let card_h = 102.0;
            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), card_h),
                Layout::top_down(Align::Min),
                |ui| {
                    self.sidebar_now_playing(ui);
                },
            );
        });
    }

    /// 侧栏底部「正在播放」小卡片：封面、曲名、艺人、状态与进度
    fn sidebar_now_playing(&mut self, ui: &mut Ui) {
        let width = ui.available_width();
        let content_w = (width - 20.0).max(100.0);
        let snaps = self.shared.snapshots();
        let current = snaps
            .iter()
            .filter(|s| s.meta.as_ref().map(|m| m.is_valid()).unwrap_or(false))
            .max_by_key(|s| if s.status == PlaybackStatus::Playing { 1 } else { 0 })
            .cloned();

        let frame_resp = egui::Frame::none()
            .fill(card_fill())
            .stroke(Stroke::new(1.0_f32, border_soft()))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::same(10.0));
        let frame_resp = frame_resp
            .show(ui, |ui| {
                ui.set_width(content_w);
                if let Some(s) = &current {
                    let meta = s.meta.as_ref().unwrap();
                    let is_playing = s.status == PlaybackStatus::Playing;
                    let accent = if is_playing { accent() } else { AMBER };
                    ui.horizontal(|ui| {
                        let (art, _) = ui.allocate_exact_size(vec2(42.0, 42.0), Sense::hover());
                        let mut drew_cover = false;
                        if let Some(img) = &s.cover {
                            let key = format!(
                                "{}|{}|{}",
                                s.key,
                                meta.key(),
                                Arc::as_ptr(&img.rgba) as usize
                            );
                            if self.cover_key.as_deref() != Some(key.as_str()) {
                                let color_img = egui::ColorImage::from_rgba_unmultiplied(
                                    [img.width as usize, img.height as usize],
                                    &img.rgba,
                                );
                                self.cover_texture = Some(ui.ctx().load_texture(
                                    key.clone(),
                                    color_img,
                                    egui::TextureOptions::LINEAR,
                                ));
                                self.cover_key = Some(key);
                            }
                            if let Some(tex) = &self.cover_texture {
                                draw_texture_rounded(
                                    ui.painter(),
                                    art,
                                    tex.id(),
                                    img.width,
                                    img.height,
                                    8.0,
                                    card_fill(),
                                );
                                drew_cover = true;
                            }
                        }
                        if !drew_cover {
                            draw_album_placeholder(ui.painter(), art);
                        }
                        ui.add_space(8.0);
                        ui.vertical(|ui| {
                            ui.add_space(1.0);
                            ui.add(
                                Label::new(
                                    RichText::new(&meta.title)
                                        .size(font_size(12.5))
                                        .color(TEXT)
                                        .strong(),
                                )
                                .truncate(),
                            );
                            let artist = if meta.artist.is_empty() {
                                "未知艺人"
                            } else {
                                meta.artist.as_str()
                            };
                            ui.add(Label::new(RichText::new(artist).size(font_size(10.5)).color(MUTED)).truncate());
                            ui.add_space(2.0);
                            ui.horizontal(|ui| {
                                let (dot, _) = ui.allocate_exact_size(vec2(8.0, 10.0), Sense::hover());
                                ui.painter().circle_filled(dot.center(), 3.0, accent);
                                ui.add(Label::new(
                                    RichText::new(if is_playing { "正在播放" } else { "已暂停" })
                                        .size(font_size(9.5))
                                        .color(accent),
                                ));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let dur = s.duration_ms.max(0);
                                    let time = if dur > 0 {
                                        format!(
                                            "{} / {}",
                                            util::fmt_ms(s.position_ms),
                                            util::fmt_ms(dur)
                                        )
                                    } else {
                                        util::fmt_ms(s.position_ms)
                                    };
                                    ui.add(Label::new(RichText::new(time).size(font_size(9.0)).color(MUTED)).truncate());
                                });
                            });
                        });
                    });
                    ui.add_space(7.0);
                    let dur = s.duration_ms.max(0);
                    let frac = if dur > 0 {
                        (s.position_ms as f32 / dur as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 3.0), Sense::hover());
                    ui.painter().rect_filled(bar, Rounding::same(1.5), card2_fill());
                    let fw = bar.width() * frac;
                    if fw > 1.0 {
                        ui.painter().rect_filled(
                            Rect::from_min_size(bar.min, vec2(fw, bar.height())),
                            Rounding::same(1.5),
                            accent,
                        );
                    }
                } else {
                    ui.horizontal(|ui| {
                        let (art, _) = ui.allocate_exact_size(vec2(42.0, 42.0), Sense::hover());
                        draw_album_placeholder(ui.painter(), art);
                        ui.add_space(8.0);
                        ui.vertical(|ui| {
                            ui.add_space(4.0);
                            ui.add(Label::new(RichText::new("暂无播放").size(font_size(12.0)).color(MUTED)).truncate());
                            ui.add(
                                Label::new(
                                    RichText::new("等待音乐播放")
                                        .size(font_size(10.0))
                                        .color(Color32::from_rgb(100, 110, 128)),
                                )
                                .truncate(),
                            );
                        });
                    });
                }
            });
        let resp = frame_resp.response.interact(Sense::click());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if resp.clicked() {
            self.page = Page::Overview;
        }
    }
}

fn nav_item(ui: &mut Ui, page: Page, selected: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::click());
    let p = ui.painter();
    if selected {
        // WinUI NavigationView：中性选中底色 + 左侧主题色短指示条（透明模式下更轻的磨砂高亮，避免形成独立侧栏块）
        let sel_bg = if transparency_on() {
            Color32::from_rgba_unmultiplied(255, 255, 255, 22)
        } else {
            CARD
        };
        p.rect_filled(rect, Rounding::same(4.0), sel_bg);
        let bar = Rect::from_min_size(
            pos2(rect.left() + 1.0, rect.center().y - 8.0),
            vec2(3.0, 16.0),
        );
        p.rect_filled(bar, Rounding::same(1.5), accent());
    } else if resp.hovered() {
        p.rect_filled(rect, Rounding::same(4.0), Color32::from_rgba_unmultiplied(255, 255, 255, 9));
    }
    let color = if selected { TEXT } else { Color32::from_rgb(202, 208, 220) };
    let icon_rect = Rect::from_center_size(
        pos2(rect.left() + 24.0, rect.center().y),
        vec2(16.0, 16.0),
    );
    draw_nav_icon(p, icon_rect, page, color);
    p.text(
        pos2(rect.left() + 44.0, rect.center().y),
        Align2::LEFT_CENTER,
        page.label(),
        FontId::proportional(font_size(14.0)),
        color,
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn draw_nav_icon(p: &Painter, r: Rect, page: Page, color: Color32) {
    let s = Stroke::new(1.7_f32, color);
    let l = r.left();
    let t = r.top();
    let w = r.width();
    let h = r.height();
    match page {
        Page::Overview => {
            let gap = 2.5;
            let bw = (w - gap) / 2.0;
            let bh = (h - gap) / 2.0;
            for (i, j) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let cell = Rect::from_min_size(
                    pos2(l + i as f32 * (bw + gap), t + j as f32 * (bh + gap)),
                    vec2(bw, bh),
                );
                p.rect_stroke(cell, Rounding::same(1.5), s);
            }
        }
        Page::History => {
            let c = r.center();
            p.circle_stroke(c, w * 0.42, s);
            p.line_segment([c, pos2(c.x, c.y - h * 0.26)], s);
            p.line_segment([c, pos2(c.x + w * 0.22, c.y + h * 0.06)], s);
        }
        Page::Sessions => {
            for (i, y) in [0.22f32, 0.5, 0.78].iter().enumerate() {
                let cy = t + h * y;
                p.circle_filled(pos2(l + 2.0, cy), 1.6, color);
                let end = if i == 1 { l + w * 0.72 } else { l + w };
                p.line_segment([pos2(l + 6.0, cy), pos2(end, cy)], s);
            }
        }
        Page::Outbox => {
            let tray = [
                pos2(l + w * 0.08, t + h * 0.58),
                pos2(l + w * 0.08, t + h * 0.92),
                pos2(l + w * 0.92, t + h * 0.92),
                pos2(l + w * 0.92, t + h * 0.58),
            ];
            p.add(Shape::line(tray.to_vec(), s));
            let cx = r.center().x;
            p.line_segment([pos2(cx, t + h * 0.62), pos2(cx, t + h * 0.04)], s);
            p.add(Shape::line(
                vec![
                    pos2(cx - w * 0.18, t + h * 0.22),
                    pos2(cx, t + h * 0.04),
                    pos2(cx + w * 0.18, t + h * 0.22),
                ],
                s,
            ));
        }
        Page::ListenBrainz => {
            // 竖直二分六边形 + 左耳机/右节点
            let cx = r.center().x;
            let cy = r.center().y;
            let hw = w * 0.46;
            let hex = vec![
                pos2(cx, cy - h * 0.5),
                pos2(cx + hw, cy - h * 0.25),
                pos2(cx + hw, cy + h * 0.25),
                pos2(cx, cy + h * 0.5),
                pos2(cx - hw, cy + h * 0.25),
                pos2(cx - hw, cy - h * 0.25),
                pos2(cx, cy - h * 0.5),
            ];
            p.add(Shape::line(hex, s));
            p.line_segment([pos2(cx, cy - h * 0.5), pos2(cx, cy + h * 0.5)], s);
            p.circle_filled(pos2(cx - hw * 0.45, cy), 1.4, color);
            p.circle_filled(pos2(cx + hw * 0.42, cy - h * 0.12), 1.4, color);
            p.circle_filled(pos2(cx + hw * 0.42, cy + h * 0.14), 1.4, color);
        }
        Page::Settings => {
            let c = r.center();
            p.circle_stroke(c, w * 0.22, s);
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::TAU / 8.0;
                let d = vec2(a.cos(), a.sin());
                p.line_segment([c + d * (w * 0.30), c + d * (w * 0.44)], s);
            }
        }
    }
}

fn draw_logo(p: &Painter, rect: Rect) {
    // 黑底圆角方形
    let outer = rect.shrink(1.0);
    p.rect_filled(outer, Rounding::same(11.0), Color32::from_rgb(8, 9, 12));
    p.rect_stroke(outer, Rounding::same(11.0), Stroke::new(1.0_f32, Color32::from_rgb(32, 36, 46)));
    let c = outer.center();
    let u = outer.width() / 40.0;

    let cyan = Color32::from_rgb(34, 211, 238);
    let blue = Color32::from_rgb(59, 130, 246);
    let purple = Color32::from_rgb(168, 85, 247);

    // 两根均衡器竖条
    let b1 = Rect::from_min_size(pos2(c.x - 10.0 * u, c.y + 0.0 * u), vec2(4.0 * u, 9.5 * u));
    p.rect_filled(b1, Rounding::same(2.0 * u), cyan);
    let b2 = Rect::from_min_size(pos2(c.x - 4.0 * u, c.y - 4.5 * u), vec2(4.0 * u, 14.0 * u));
    p.rect_filled(b2, Rounding::same(2.0 * u), blue);

    // 音符头（紫）+ 竖杆（蓝紫渐变）+ 旗
    let head = pos2(c.x + 6.0 * u, c.y + 5.5 * u);
    p.circle_filled(head, 4.2 * u, purple);
    let stem_top = pos2(c.x + 9.3 * u, c.y - 9.5 * u);
    let stem_bottom = pos2(c.x + 9.3 * u, c.y + 5.5 * u);
    let steps = 10;
    for i in 0..steps {
        let t0 = i as f32 / steps as f32;
        let t1 = (i + 1) as f32 / steps as f32;
        let a = stem_bottom + (stem_top - stem_bottom) * t0;
        let b = stem_bottom + (stem_top - stem_bottom) * t1;
        p.line_segment([a, b], Stroke::new(2.4 * u, lerp_color(purple, blue, t0)));
    }
    // 旗（向右下弯）
    let flag = vec![
        stem_top,
        pos2(c.x + 11.5 * u, c.y - 8.0 * u),
        pos2(c.x + 12.6 * u, c.y - 5.2 * u),
    ];
    p.add(Shape::line(flag, Stroke::new(2.2 * u, blue)));
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t).round() as u8 };
    Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}

// ==================== 总览页 ====================

impl App {
    fn page_overview(&mut self, ui: &mut Ui) {
        let summary = self.summary.clone();
        let range = self.range;

        // 顶部标题 + 范围筛选
        let now = Local::now();
        let wd = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"]
            [now.weekday().num_days_from_monday() as usize];
        let date_text = format!("{} · {} · 实时同步本地播放与 ListenBrainz 数据", now.format("%Y年%m月%d日"), wd);
        ui.horizontal(|ui| {
            page_heading(ui, "OVERVIEW", "总览", &date_text);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                for (r, label) in [
                    (Range::All, "全部"),
                    (Range::Month, "近30天"),
                    (Range::Week, "近7天"),
                    (Range::Today, "今日"),
                ] {
                    if pill(ui, label, range_matches(range, r)) {
                        self.range = r;
                        self.last_refresh = Instant::now() - Duration::from_secs(10);
                    }
                }
            });
        });
        ui.add_space(12.0);

        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // ---- 4 张统计卡片 ----
                let gap = 12.0;
                let total_w = ui.available_width();
                let cw = ((total_w - gap * 3.0) / 4.0).max(120.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    stat_card(ui, cw, "有效播放", &summary.valid_plays.to_string(), "次", accent(), "播");
                    stat_card(
                        ui,
                        cw,
                        "聆听时长",
                        &fmt_hours_minutes(summary.total_ms),
                        "",
                        BLUE,
                        "时",
                    );
                    stat_card(ui, cw, "独立曲目", &summary.tracks.to_string(), "首", PURPLE, "曲");
                    stat_card(ui, cw, "独立艺人", &summary.artists.to_string(), "位", AMBER, "人");
                });
                ui.add_space(12.0);

                // ---- 第二行：正在播放 + 会话统计开关 ----
                let right_w = 340.0;
                let left_w = (ui.available_width() - right_w - gap).max(360.0);
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    ui.allocate_ui_with_layout(
                        vec2(left_w, 190.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_min_width(left_w);
                            self.now_playing_card(ui, left_w);
                        },
                    );
                    ui.allocate_ui_with_layout(
                        vec2(right_w, 190.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_min_width(right_w);
                            self.session_switch_card(ui, right_w);
                        },
                    );
                });
                ui.add_space(12.0);

                // ---- 第三行：趋势图 + ListenBrainz 状态 ----
                let lb_w = 340.0;
                let chart_w = (ui.available_width() - lb_w - gap).max(360.0);
                let daily = self.daily.clone();
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    ui.allocate_ui_with_layout(
                        vec2(chart_w, 232.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_min_width(chart_w);
                            card(ui, |ui| {
                                ui.set_min_size(vec2(chart_w - 32.0, 200.0));
                                let total: i64 = daily.iter().map(|d| d.ms).sum();
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("近 7 天聆听趋势").size(font_size(15.0)).color(TEXT).strong());
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new(format!("总计 {}", util::fmt_ms(total)))
                                                .size(font_size(11.5))
                                                .color(MUTED),
                                        );
                                    });
                                });
                                ui.add_space(8.0);
                                let w = ui.available_width();
                                trend_chart(ui, &daily, w, 158.0);
                            });
                        },
                    );
                    ui.allocate_ui_with_layout(
                        vec2(lb_w, 232.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_min_width(lb_w);
                            self.lb_status_card(ui, lb_w);
                        },
                    );
                });
                ui.add_space(12.0);

                // ---- 第四行：最近播放 ----
                let recent = self.recent.clone();
                card(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("最近播放").size(font_size(15.0)).color(TEXT).strong());
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Label::new(
                                        RichText::new("查看全部 →").size(font_size(11.5)).color(accent()),
                                    )
                                    .sense(Sense::click()),
                                )
                                .clicked()
                            {
                                self.page = Page::History;
                            }
                        });
                    });
                    ui.add_space(8.0);
                    recent_table(ui, &recent, false);
                });
                ui.add_space(16.0);
            });
    }

    fn ensure_icon_textures(
        &mut self,
        ctx: &egui::Context,
        snaps: &[SessionSnapshot],
    ) -> Vec<Option<(egui::TextureId, u32, u32)>> {
        snaps
            .iter()
            .map(|s| {
                s.app_icon.as_ref().map(|img| {
                    let key = format!("{}|{}", s.app_id, Arc::as_ptr(&img.rgba) as usize);
                    let tex = self.app_icon_textures.entry(key).or_insert_with(|| {
                        let color_img = egui::ColorImage::from_rgba_unmultiplied(
                            [img.width as usize, img.height as usize],
                            &img.rgba,
                        );
                        ctx.load_texture("app-icon", color_img, egui::TextureOptions::LINEAR)
                    });
                    (tex.id(), img.width, img.height)
                })
            })
            .collect()
    }

    fn now_playing_card(&mut self, ui: &mut Ui, width: f32) {
        let snaps = self.shared.snapshots();
        let cfg = self.shared.config();
        let current = snaps
            .iter()
            .filter(|s| s.meta.as_ref().map(|m| m.is_valid()).unwrap_or(false))
            .max_by_key(|s| if s.status == PlaybackStatus::Playing { 1 } else { 0 })
            .cloned();

        card(ui, |ui| {
            ui.set_min_size(vec2(width - 32.0, 158.0));
            let Some(s) = current else {
                ui.add_space(30.0);
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    ui.label(RichText::new("♪").size(font_size(30.0)).color(MUTED));
                    ui.vertical(|ui| {
                        ui.label(RichText::new("当前没有正在播放的音乐").size(font_size(15.0)).color(MUTED));
                        ui.label(
                            RichText::new("在任意播放器中播放一首有元数据的歌曲即可开始统计")
                                .size(font_size(11.5))
                                .color(Color32::from_rgb(100, 110, 128)),
                        );
                    });
                });
                return;
            };
            let meta = s.meta.as_ref().unwrap();
            let is_playing = s.status == PlaybackStatus::Playing;
            ui.horizontal(|ui| {
                let (art, _) = ui.allocate_exact_size(vec2(96.0, 96.0), Sense::hover());
                let mut drew_cover = false;
                if let Some(img) = &s.cover {
                    let key = format!(
                        "{}|{}|{}",
                        s.key,
                        meta.key(),
                        Arc::as_ptr(&img.rgba) as usize
                    );
                    if self.cover_key.as_deref() != Some(key.as_str()) {
                        let color_img = egui::ColorImage::from_rgba_unmultiplied(
                            [img.width as usize, img.height as usize],
                            &img.rgba,
                        );
                        self.cover_texture = Some(ui.ctx().load_texture(
                            key.clone(),
                            color_img,
                            egui::TextureOptions::LINEAR,
                        ));
                        self.cover_key = Some(key);
                    }
                    if let Some(tex) = &self.cover_texture {
                        draw_texture_rounded(
                            ui.painter(),
                            art,
                            tex.id(),
                            img.width,
                            img.height,
                            8.0,
                            card_fill(),
                        );
                        drew_cover = true;
                    }
                }
                if !drew_cover {
                    draw_album_placeholder(ui.painter(), art);
                }
                ui.add_space(10.0);
                ui.vertical(|ui| {
                    ui.set_min_width(width - 32.0 - 96.0 - 10.0 - 8.0);
                    ui.horizontal(|ui| {
                        if is_playing {
                            badge(ui, "● 正在播放", accent(), alpha(accent(), 28));
                        } else {
                            badge(ui, "● 已暂停", AMBER, Color32::from_rgba_unmultiplied(251, 191, 36, 24));
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            badge(ui, &s.app_name, MUTED, card2_fill());
                        });
                    });
                    ui.add_space(6.0);
                    ui.add(Label::new(RichText::new(&meta.title).size(font_size(21.0)).color(TEXT).strong()).truncate());
                    let sub = if meta.album.is_empty() {
                        meta.artist.clone()
                    } else {
                        format!("{} · {}", meta.artist, meta.album)
                    };
                    ui.add(Label::new(RichText::new(sub).size(font_size(12.5)).color(MUTED)).truncate());
                    ui.add_space(10.0);

                    let dur = s.duration_ms.max(0);
                    let frac = if dur > 0 {
                        (s.position_ms as f32 / dur as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let thr_frac = if dur > 0 {
                        (config::threshold_ms(dur, cfg.threshold_percent) as f32 / dur as f32)
                            .clamp(0.0, 1.0)
                    } else {
                        0.5
                    };
                    let bar_w = ui.available_width();
                    progress_bar(ui, bar_w, frac, thr_frac, accent());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(util::fmt_ms(s.position_ms)).size(font_size(11.0)).color(MUTED));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(if dur > 0 { util::fmt_ms(dur) } else { "未知".into() })
                                    .size(font_size(11.0))
                                    .color(MUTED),
                            );
                        });
                    });
                });
            });
        });
    }

    fn session_switch_card(&mut self, ui: &mut Ui, width: f32) {
        let snaps = self.shared.snapshots();
        let cfg = self.shared.config();
        let icon_tex = self.ensure_icon_textures(ui.ctx(), &snaps);
        let mut action: Option<(SessionSnapshot, bool)> = None;

        card(ui, |ui| {
            ui.set_min_size(vec2(width - 32.0, 158.0));
            ui.horizontal(|ui| {
                ui.label(RichText::new("会话统计开关").size(font_size(15.0)).color(TEXT).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{} 个会话", snaps.len()))
                            .size(font_size(11.0))
                            .color(MUTED),
                    );
                });
            });
            ui.add_space(4.0);
            if snaps.is_empty() {
                ui.label(RichText::new("暂无 SMTC 会话").size(font_size(12.0)).color(MUTED));
                return;
            }
            for (idx, s) in snaps.iter().take(3).enumerate() {
                let enabled = !cfg.is_disabled(&s.key, &s.app_id, &s.app_name);
                let valid_meta = s.meta.as_ref().map(|m| m.is_valid()).unwrap_or(false);
                let (title, sub) = match &s.meta {
                    Some(m) if valid_meta => (
                        s.app_name.clone(),
                        format!(
                            "{} · {} - {}",
                            if s.status == PlaybackStatus::Playing { "正在播放" } else { s.status.label() },
                            m.artist,
                            m.title
                        ),
                    ),
                    _ => (s.app_name.clone(), "无元数据 · 不统计".to_string()),
                };
                ui.horizontal(|ui| {
                    let (icon, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
                    if let Some((tex_id, w, h)) = icon_tex.get(idx).and_then(|x| *x) {
                        draw_texture_rounded(ui.painter(), icon, tex_id, w, h, 7.0, card_fill());
                    } else {
                        draw_app_letter_icon(ui.painter(), icon, &s.app_name);
                    }
                    ui.add_space(2.0);
                    ui.vertical(|ui| {
                        ui.set_max_width((width - 32.0 - 34.0 - 46.0).max(80.0));
                        ui.add(Label::new(RichText::new(title).size(font_size(12.5)).color(TEXT)).truncate());
                        ui.add(
                            Label::new(RichText::new(sub).size(font_size(10.5)).color(if valid_meta { MUTED } else { Color32::from_rgb(96, 105, 122) }))
                                .truncate(),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if toggle_switch(ui, enabled) {
                            action = Some((s.clone(), !enabled));
                        }
                    });
                });
                ui.add_space(2.0);
            }
        });

        if let Some((s, enabled)) = action {
            self.set_session_enabled(&s, enabled);
        }
    }

    fn lb_status_card(&mut self, ui: &mut Ui, width: f32) {
        let cfg = self.shared.config();
        let has_token = !cfg.token.is_empty();
        let last_err = self.shared.lb_last_error.lock().ok().and_then(|g| g.clone());
        let connected = has_token && last_err.is_none();
        let mut goto = false;

        card(ui, |ui| {
            ui.set_min_size(vec2(width - 32.0, 200.0));
            ui.horizontal(|ui| {
                ui.label(RichText::new("ListenBrainz 上报").size(font_size(15.0)).color(TEXT).strong());
            });
            ui.add_space(6.0);
            ui.vertical_centered(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(44.0, 44.0), Sense::hover());
                let c = r.center();
                let col = if connected { accent() } else if has_token { AMBER } else { MUTED };
                ui.painter().circle_stroke(c, 20.0, Stroke::new(2.0_f32, col));
                if connected {
                    ui.painter().add(Shape::line(
                        vec![
                            pos2(c.x - 8.0, c.y),
                            pos2(c.x - 2.0, c.y + 6.0),
                            pos2(c.x + 9.0, c.y - 6.0),
                        ],
                        Stroke::new(2.2_f32, accent()),
                    ));
                } else {
                    ui.painter().text(
                        c,
                        Align2::CENTER_CENTER,
                        "!",
                        FontId::proportional(font_size(20.0)),
                        col,
                    );
                }
                ui.add_space(4.0);
                ui.label(
                    RichText::new(if connected {
                        "已连接"
                    } else if has_token {
                        "上报异常"
                    } else {
                        "未配置 Token"
                    })
                    .size(font_size(15.0))
                    .color(TEXT)
                    .strong(),
                );
                ui.label(
                    RichText::new(format!("待上报队列 {} 条", self.pending_count))
                        .size(font_size(11.5))
                        .color(MUTED),
                );
                ui.label(
                    RichText::new(format!("今日达标入队 {} 条", self.today_scrobbled))
                        .size(font_size(11.5))
                        .color(MUTED),
                );
                if let Some(err) = &last_err {
                    ui.add(
                        Label::new(RichText::new(err).size(font_size(10.0)).color(RED)).truncate(),
                    );
                } else {
                    ui.label(
                        RichText::new(if has_token { "Token 已配置" } else { "请在设置中配置 Token" })
                            .size(font_size(10.5))
                            .color(Color32::from_rgb(110, 120, 138)),
                    );
                }
                if ui
                    .add(
                        egui::Label::new(RichText::new("查看 ListenBrainz →").size(font_size(11.5)).color(accent()))
                            .sense(Sense::click()),
                    )
                    .clicked()
                {
                    goto = true;
                }
            });
        });
        if goto {
            self.page = Page::ListenBrainz;
        }
    }
}

fn range_matches(a: Range, b: Range) -> bool {
    std::mem::discriminant(&a) == std::mem::discriminant(&b)
}

// ==================== 播放记录页 ====================

impl App {
    fn page_history(&mut self, ui: &mut Ui) {
        let subtitle = format!("最近 {} 条播放段记录（含跳过/进行中）", self.history.len());
        ui.horizontal(|ui| {
            page_heading(ui, "HISTORY", "播放记录", &subtitle);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let db = self.db.clone();
                if pill(ui, "刷新", false) {
                    if let Ok(conn) = db.lock() {
                        let _ = store::cleanup_stale_active(&conn);
                    }
                    self.last_refresh = Instant::now() - Duration::from_secs(10);
                }
            });
        });
        ui.add_space(12.0);
        let history = self.history.clone();
        card(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let cols = table_cols(ui, true);
            recent_table_header(ui, &cols);
            ui.add_space(4.0);
            let _ = ui.separator();
            ui.add_space(4.0);
            let scroll_h = ui.available_height().max(120.0);
            ScrollArea::vertical()
                .id_source("history_rows")
                .auto_shrink([false, false])
                .max_height(scroll_h)
                .show(ui, |ui| {
                    recent_table_rows(ui, &history, &cols);
                });
        });
    }

    fn page_sessions(&mut self, ui: &mut Ui) {
        let snaps = self.shared.snapshots();
        let cfg = self.shared.config();
        let icon_tex = self.ensure_icon_textures(ui.ctx(), &snaps);
        let mut action: Option<(SessionSnapshot, bool)> = None;

        page_heading(
            ui,
            "SESSIONS",
            "会话管理",
            "系统中所有 SMTC 会话；每个会话可按 App ID 单独开启/关闭统计，修改立即生效",
        );
        ui.add_space(12.0);
        ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            card(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    cell(ui, 250.0, "应用", 12.0, MUTED, true);
                    cell(ui, 300.0, "App ID", 12.0, MUTED, true);
                    cell(ui, 90.0, "状态", 12.0, MUTED, true);
                    cell(ui, 380.0, "当前元数据", 12.0, MUTED, true);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new("统计开关").size(font_size(12.0)).color(MUTED));
                    });
                });
                ui.add_space(6.0);
                let _ = ui.separator();
                ui.add_space(4.0);
                if snaps.is_empty() {
                    ui.label(RichText::new("当前没有 SMTC 会话").size(font_size(13.0)).color(MUTED));
                }
                for (idx, s) in snaps.iter().enumerate() {
                    let enabled = !cfg.is_disabled(&s.key, &s.app_id, &s.app_name);
                    let valid = s.meta.as_ref().map(|m| m.is_valid()).unwrap_or(false);
                    ui.horizontal(|ui| {
                        ui.allocate_ui_with_layout(
                            vec2(250.0, 22.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.set_min_width(250.0);
                                ui.set_max_width(250.0);
                                if let Some((tex_id, w, h)) =
                                    icon_tex.get(idx).and_then(|x| *x)
                                {
                                    let (icon, _) =
                                        ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
                                    draw_texture_rounded(
                                        ui.painter(),
                                        icon,
                                        tex_id,
                                        w,
                                        h,
                                        5.0,
                                        card_fill(),
                                    );
                                    ui.add_space(4.0);
                                }
                                ui.add(
                                    Label::new(RichText::new(&s.app_name).size(font_size(13.0)).color(TEXT))
                                        .truncate(),
                                );
                            },
                        );
                        cell(ui, 300.0, if s.app_id.is_empty() { &s.key } else { &s.app_id }, 11.5, MUTED, false);
                        let sc = if s.status == PlaybackStatus::Playing { accent() } else { MUTED };
                        cell(ui, 90.0, s.status.label(), 12.0, sc, false);
                        let meta_txt = match &s.meta {
                            Some(m) if valid => format!("{} - {} 《{}》", m.artist, m.title, m.album),
                            _ => "无有效元数据（不统计）".to_string(),
                        };
                        cell(ui, 380.0, &meta_txt, 12.0, if valid { TEXT } else { Color32::from_rgb(105, 114, 132) }, false);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if toggle_switch(ui, enabled) {
                                action = Some((s.clone(), !enabled));
                            }
                        });
                    });
                    ui.add_space(8.0);
                    ui.add_space(-4.0);
                    let _ = ui.separator();
                    ui.add_space(4.0);
                }
            });
        });

        if let Some((s, enabled)) = action {
            self.set_session_enabled(&s, enabled);
        }
    }
}

// ==================== 上报队列页 ====================

impl App {
    fn page_outbox(&mut self, ui: &mut Ui) {
        let rows = self.outbox.clone();
        let mut retry = false;

        ui.horizontal(|ui| {
            page_heading(
                ui,
                "OUTBOX",
                "上报队列",
                "待发送到 ListenBrainz 的 playing_now / single 记录，断网时自动排队重试",
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if pill(ui, "立即重试全部", false) {
                    retry = true;
                }
            });
        });
        ui.add_space(12.0);
        if retry {
            let db = self.db.clone();
            let result = match db.lock() {
                Ok(conn) => store::retry_all_outbox(&conn),
                Err(_) => Err(anyhow::anyhow!("数据库锁不可用")),
            };
            match result {
                Ok(_) => self.toast("已重置全部待上报记录的重试时间"),
                Err(e) => self.toast(format!("操作失败: {e:#}")),
            }
            self.last_refresh = Instant::now() - Duration::from_secs(10);
        }

        ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            card(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    cell(ui, 50.0, "ID", 12.0, MUTED, true);
                    cell(ui, 100.0, "类型", 12.0, MUTED, true);
                    cell(ui, 360.0, "记录内容", 12.0, MUTED, true);
                    cell(ui, 150.0, "入队时间", 12.0, MUTED, true);
                    cell(ui, 70.0, "重试", 12.0, MUTED, true);
                    cell(ui, 180.0, "最后错误", 12.0, MUTED, true);
                });
                ui.add_space(6.0);
                let _ = ui.separator();
                ui.add_space(4.0);
                if rows.is_empty() {
                    ui.label(RichText::new("队列为空，所有记录均已上报").size(font_size(13.0)).color(MUTED));
                }
                for r in &rows {
                    ui.horizontal(|ui| {
                        cell(ui, 50.0, &r.id.to_string(), 12.0, MUTED, false);
                        let (col, label): (Color32, &str) = if r.listen_type == "single" {
                            (accent(), "single")
                        } else {
                            (BLUE, "playing_now")
                        };
                        ui.allocate_ui_with_layout(vec2(100.0, 20.0), Layout::left_to_right(Align::Center), |ui| {
                            ui.set_min_width(100.0);
                            badge(ui, label, col, Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 26));
                        });
                        cell(ui, 360.0, &r.summary, 12.0, TEXT, false);
                        cell(ui, 150.0, &util::fmt_ts_local(r.created_at), 11.5, MUTED, false);
                        cell(ui, 70.0, &r.attempts.to_string(), 12.0, MUTED, false);
                        let err = r.last_error.clone().unwrap_or_else(|| "-".into());
                        cell(ui, 180.0, &err, 11.0, if r.last_error.is_some() { AMBER } else { Color32::from_rgb(95, 104, 120) }, false);
                    });
                    ui.add_space(8.0);
                    let _ = ui.separator();
                    ui.add_space(4.0);
                }
            });
        });
    }
}

// ==================== ListenBrainz 页 ====================

impl App {
    fn page_listenbrainz(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            page_heading(
                ui,
                "LISTENBRAINZ STATS",
                "ListenBrainz",
                "参考 ListenBrainz 统计页适配的完整数据面板（数据缓存到本地，刷新时先显示上次数据）",
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if pill(ui, "刷新数据", false) && !self.lb_loading {
                    self.start_lb_fetch();
                }
                for (r, label) in [
                    ("all_time", "全部"),
                    ("this_year", "今年"),
                    ("this_month", "本月"),
                    ("this_week", "本周"),
                ] {
                    if pill(ui, label, self.lb_range == r) {
                        if self.lb_range != r {
                            self.lb_range = r;
                            self.lb_auto_loaded = true;
                            self.persist_username();
                            self.start_lb_fetch();
                        }
                    }
                }
                ui.label(RichText::new("范围").size(font_size(12.0)).color(MUTED));
            });
        });
        ui.add_space(12.0);

        // 用户名输入行
        ui.horizontal(|ui| {
            ui.label(RichText::new("ListenBrainz 用户名").size(font_size(12.5)).color(MUTED));
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.username_input)
                    .desired_width(220.0)
                    .hint_text(
                        RichText::new("例如：rob").color(Color32::from_rgb(92, 102, 120)),
                    ),
            );
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !self.lb_loading {
                self.lb_auto_loaded = true;
                self.persist_username();
                self.start_lb_fetch();
            }
            if ui.add(egui::Button::new(RichText::new("查询").size(font_size(12.0)))).clicked() && !self.lb_loading {
                self.lb_auto_loaded = true;
                self.persist_username();
                self.start_lb_fetch();
            }
            if self.username_input.trim().is_empty() {
                ui.label(RichText::new("用户名会保存在设置中").size(font_size(11.0)).color(Color32::from_rgb(100, 110, 128)));
            }
        });
        ui.add_space(8.0);

        // 数据获取时间 / 刷新状态说明
        if self.lb_fetched_at.is_some() || self.lb_loading || self.lb_error.is_some() {
            ui.horizontal(|ui| {
                if let Some(ts) = self.lb_fetched_at {
                    ui.label(
                        RichText::new(format!("当前展示数据获取时间：{}", util::fmt_ts_local(ts)))
                            .size(font_size(11.5))
                            .color(MUTED),
                    );
                }
                if self.lb_loading {
                    ui.spinner();
                    let txt = if self.lb_fetched_at.is_some() {
                        "正在获取最新数据，暂显示本地缓存数据 ..."
                    } else {
                        "正在从 ListenBrainz 获取统计数据 ..."
                    };
                    ui.label(RichText::new(txt).size(font_size(11.5)).color(MUTED));
                } else if self.lb_error.is_some() && self.lb_stats.is_some() {
                    ui.label(
                        RichText::new("· 刷新失败，暂显示本地缓存数据")
                            .size(font_size(11.5))
                            .color(AMBER),
                    );
                }
            });
            ui.add_space(8.0);
        }

        if let Some(err) = self.lb_error.clone() {
            card(ui, |ui| {
                ui.colored_label(AMBER, format!("获取失败: {err}"));
                if err.contains("用户名") {
                    ui.label(RichText::new("请在上方填写你的 ListenBrainz 用户名后点击「查询」。").size(font_size(12.0)).color(MUTED));
                }
            });
            ui.add_space(10.0);
        }
        if self.lb_stats.is_none() {
            if self.lb_loading || self.lb_error.is_some() {
                return;
            }
            card(ui, |ui| {
                ui.label(RichText::new("填写 ListenBrainz 用户名并点击「查询」，即可查看该账号的收听统计。").size(font_size(13.0)).color(MUTED));
            });
            return;
        }
        let Some(stats) = self.lb_stats.clone() else {
            return;
        };

        ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let total_w = ui.available_width();
            let gap = 12.0;

            // ---------- 概览指标 ----------
            let range_listens = stats
                .range_listens
                .or_else(|| {
                    if stats.activity.is_empty() {
                        None
                    } else {
                        Some(stats.activity.iter().map(|(_, c)| *c).sum())
                    }
                })
                .unwrap_or(0);
            let range_days = stats.range_days.unwrap_or(0).max(1);
            let avg = range_listens as f64 / range_days as f64;
            let duration_str = stats
                .range_listening_ms
                .map(fmt_hours_minutes)
                .unwrap_or_else(|| "—".into());
            let breadth = match (
                stats.unique_artists,
                stats.unique_albums,
                stats.unique_recordings,
            ) {
                (a, b, c) if a.is_some() || b.is_some() || c.is_some() => format!(
                    "{} / {} / {}",
                    a.map(|n| group_thousands(n)).unwrap_or_else(|| "—".into()),
                    b.map(|n| group_thousands(n)).unwrap_or_else(|| "—".into()),
                    c.map(|n| group_thousands(n)).unwrap_or_else(|| "—".into()),
                ),
                _ => "— / — / —".into(),
            };

            // 宽窗口 4 列一行；较窄窗口（例如 1120 逻辑像素）改为 2×2，避免卡片内数值被挤压/截断
            let kpi_cols = if total_w >= 1040.0 { 4 } else { 2 };
            let kpi_w = (total_w - gap * (kpi_cols as f32 - 1.0)) / kpi_cols as f32;
            let kpi_items: Vec<(String, String, &'static str)> = vec![
                (
                    "总收听（全部时间）".to_string(),
                    stats
                        .total_listens
                        .map(group_thousands)
                        .unwrap_or_else(|| "-".into()),
                    "次",
                ),
                (
                    format!("所选范围收听 · 日均 {:.1} 次", avg),
                    group_thousands(range_listens),
                    "次",
                ),
                (
                    "累计聆听时长（按曲长）".to_string(),
                    duration_str.clone(),
                    "",
                ),
                (
                    "独立艺人 / 专辑 / 曲目".to_string(),
                    breadth.clone(),
                    "位/张/首",
                ),
            ];
            let kpi_rows = kpi_items.chunks(kpi_cols).count();
            for (row_idx, chunk) in kpi_items.chunks(kpi_cols).enumerate() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for (title, value, unit) in chunk {
                        stat_card(ui, kpi_w, title, value, unit, accent(), "");
                    }
                });
                if row_idx + 1 < kpi_rows {
                    ui.add_space(12.0);
                }
            }
            ui.add_space(12.0);

            // ---------- 收听活跃度 + 专辑拼贴 ----------
            // 严格按可用宽度分配，不设置会导致整行溢出的最小宽度
            let act_w = (total_w - gap) * 0.65;
            let collage_w = total_w - gap - act_w;
            let top_h = 318.0;
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.allocate_ui_with_layout(vec2(act_w, top_h), Layout::top_down(Align::Min), |ui| {
                    ui.set_min_width(act_w);
                    card(ui, |ui| {
                        ui.set_min_size(vec2(act_w - 32.0, top_h - 32.0));
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("收听活跃度").size(font_size(15.0)).color(TEXT).strong());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "范围: {} · {} 个时间段",
                                        range_label(stats.range.as_str()),
                                        stats.activity.len()
                                    ))
                                    .size(font_size(11.0))
                                    .color(MUTED),
                                );
                            });
                        });
                        ui.add_space(6.0);
                        lb_activity_chart(
                            ui,
                            &stats.activity,
                            stats.range.as_str(),
                            act_w - 32.0,
                            166.0,
                        );
                        ui.add_space(6.0);
                        let active_days = stats.activity.iter().filter(|(_, c)| *c > 0).count();
                        ui.horizontal(|ui| {
                            lb_chip(ui, "范围收听", &format!("{} 次", group_thousands(range_listens)), accent());
                            lb_chip(ui, "活跃天数", &format!("{active_days} 天"), BLUE);
                            lb_chip(ui, "日均", &format!("{:.1} 次", avg), PURPLE);
                        });
                    });
                });
                ui.allocate_ui_with_layout(vec2(collage_w, top_h), Layout::top_down(Align::Min), |ui| {
                    ui.set_min_width(collage_w);
                    card(ui, |ui| {
                        ui.set_min_size(vec2(collage_w - 32.0, top_h - 32.0));
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("专辑拼贴").size(font_size(15.0)).color(TEXT).strong());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(RichText::new("Top 6").size(font_size(11.0)).color(MUTED));
                            });
                        });
                        ui.add_space(8.0);
                        lb_album_collage(ui, &stats.top_albums, collage_w - 32.0);
                    });
                });
            });
            ui.add_space(12.0);

            // ---------- 热门艺人 / 热门专辑 / 热门曲目 ----------
            let card_w = (total_w - gap * 2.0) / 3.0;
            let list_h = 390.0;
            let artist_rows: Vec<(String, String, i64)> = stats
                .top_artists
                .iter()
                .map(|(name, count)| (name.clone(), String::new(), *count))
                .collect();
            let album_rows: Vec<(String, String, i64)> = stats
                .top_albums
                .iter()
                .map(|a| (a.name.clone(), a.artist.clone(), a.listen_count))
                .collect();
            let track_rows: Vec<(String, String, i64)> = stats
                .top_recordings
                .iter()
                .map(|(track, artist, count)| (track.clone(), artist.clone(), *count))
                .collect();
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                lb_rank_card(ui, card_w, list_h, "热门艺人 Top 10", &artist_rows, "该范围内暂无艺人数据");
                lb_rank_card(ui, card_w, list_h, "热门专辑 Top 10", &album_rows, "该范围内暂无专辑数据");
                lb_rank_card(ui, card_w, list_h, "热门曲目 Top 10", &track_rows, "该范围内暂无曲目数据");
            });
            ui.add_space(12.0);

            // ---------- 每日时段热力图 ----------
            card(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("收听时段热力图").size(font_size(15.0)).color(TEXT).strong());
                    ui.label(RichText::new("周一至周日 × 0–23 时（本地时间）").size(font_size(11.0)).color(MUTED));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new("少 → 多").size(font_size(10.5)).color(MUTED));
                        let (r2, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                        ui.painter().rect_filled(r2, Rounding::same(3.0), accent());
                        let (r1, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                        ui.painter().rect_filled(r1, Rounding::same(3.0), Color32::from_rgb(40, 56, 60));
                    });
                });
                ui.add_space(8.0);
                lb_daily_heatmap(ui, &stats.daily_activity);
            });
            ui.add_space(12.0);

            // ---------- 音乐年代分布 + 艺人来源地区 ----------
            let half_w = (total_w - gap) / 2.0;
            let chart_h = 318.0;
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.allocate_ui_with_layout(vec2(half_w, chart_h), Layout::top_down(Align::Min), |ui| {
                    ui.set_min_width(half_w);
                    card(ui, |ui| {
                        ui.set_min_size(vec2(half_w - 32.0, chart_h - 32.0));
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("音乐年代分布").size(font_size(15.0)).color(TEXT).strong());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if let Some((y, c)) = stats.eras.iter().max_by_key(|(_, c)| *c) {
                                    ui.label(
                                        RichText::new(format!("最常听年份：{y} 年 · {c} 次"))
                                            .size(font_size(11.0))
                                            .color(MUTED),
                                    );
                                }
                            });
                        });
                        ui.add_space(8.0);
                        lb_decade_chart(ui, &stats.eras, half_w - 32.0, 190.0);
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("按歌曲发行年份汇总为年代（MusicBrainz 数据）")
                                .size(font_size(10.5))
                                .color(Color32::from_rgb(105, 114, 132)),
                        );
                    });
                });
                ui.allocate_ui_with_layout(vec2(half_w, chart_h), Layout::top_down(Align::Min), |ui| {
                    ui.set_min_width(half_w);
                    card(ui, |ui| {
                        ui.set_min_size(vec2(half_w - 32.0, chart_h - 32.0));
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("艺人来源地区").size(font_size(15.0)).color(TEXT).strong());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(RichText::new("MusicBrainz 地区代码").size(font_size(11.0)).color(MUTED));
                            });
                        });
                        ui.add_space(8.0);
                        lb_country_bars(ui, &stats.countries, half_w - 32.0);
                    });
                });
            });
            ui.add_space(12.0);

            // ---------- 曲风分布 + 曲风时段分布 ----------
            let genre_w = (total_w - gap) * 0.36;
            let genre_chart_w = total_w - gap - genre_w;
            let genre_h = 330.0;
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.allocate_ui_with_layout(vec2(genre_w, genre_h), Layout::top_down(Align::Min), |ui| {
                    ui.set_min_width(genre_w);
                    card(ui, |ui| {
                        ui.set_min_size(vec2(genre_w - 32.0, genre_h - 32.0));
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("曲风分布").size(font_size(15.0)).color(TEXT).strong());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(RichText::new("Top 8").size(font_size(11.0)).color(MUTED));
                            });
                        });
                        ui.add_space(8.0);
                        lb_genre_bars(ui, &stats.top_genres, genre_w - 32.0);
                    });
                });
                ui.allocate_ui_with_layout(vec2(genre_chart_w, genre_h), Layout::top_down(Align::Min), |ui| {
                    ui.set_min_width(genre_chart_w);
                    card(ui, |ui| {
                        ui.set_min_size(vec2(genre_chart_w - 32.0, genre_h - 32.0));
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("曲风时段分布").size(font_size(15.0)).color(TEXT).strong());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(RichText::new("0–23 时 × Top 曲风").size(font_size(11.0)).color(MUTED));
                            });
                        });
                        ui.add_space(8.0);
                        lb_genre_hours_chart(
                            ui,
                            &stats.genre_hours,
                            &stats.top_genres,
                            genre_chart_w - 32.0,
                            230.0,
                        );
                    });
                });
            });
            ui.add_space(12.0);

            // ---------- 常听艺人演变 ----------
            card(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("常听艺人演变").size(font_size(15.0)).color(TEXT).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new("所选范围内 Top 艺人的每日收听分布")
                                .size(font_size(11.0))
                                .color(MUTED),
                        );
                    });
                });
                ui.add_space(8.0);
                // card 内部可用宽度 = total_w - 左右内边距 32，避免图表把卡片撑出可视区域
                lb_evolution_chart(ui, &stats.artist_evolution, (total_w - 32.0).max(120.0), 264.0);
            });
            ui.add_space(16.0);
        });
    }
}

fn lb_chip(ui: &mut Ui, label: &str, value: &str, color: Color32) {
    egui::Frame::none()
        .fill(card2_fill())
        .rounding(Rounding::same(8.0))
        .inner_margin(Margin::symmetric(10.0, 6.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(label).size(font_size(10.5)).color(MUTED));
                ui.label(RichText::new(value).size(font_size(12.0)).color(color).strong());
            });
        });
}

fn lb_rank_card(
    ui: &mut Ui,
    w: f32,
    h: f32,
    title: &str,
    rows: &[(String, String, i64)],
    empty: &str,
) {
    ui.allocate_ui_with_layout(vec2(w, h), Layout::top_down(Align::Min), |ui| {
        ui.set_min_width(w);
        card(ui, |ui| {
            ui.set_min_size(vec2(w - 32.0, h - 32.0));
            ui.label(RichText::new(title).size(font_size(15.0)).color(TEXT).strong());
            ui.add_space(8.0);
            if rows.is_empty() {
                ui.label(RichText::new(empty).size(font_size(12.0)).color(MUTED));
                return;
            }
            let max_count = rows.iter().map(|r| r.2).max().unwrap_or(1).max(1);
            for (i, (main, sub, count)) in rows.iter().take(10).enumerate() {
                lb_rank_row(ui, i, main, sub, *count, max_count, w - 32.0);
            }
        });
    });
}

fn lb_rank_row(
    ui: &mut Ui,
    index: usize,
    main: &str,
    sub: &str,
    count: i64,
    max_count: i64,
    width: f32,
) {
    ui.horizontal(|ui| {
        let num_color = if index < 3 { accent() } else { MUTED };
        ui.allocate_ui_with_layout(vec2(20.0, 18.0), Layout::left_to_right(Align::Center), |ui| {
            ui.set_min_width(20.0);
            ui.label(RichText::new(format!("{}", index + 1)).size(font_size(11.5)).color(num_color).strong());
        });
        let text_w = (width - 20.0 - 64.0).max(80.0);
        if sub.is_empty() {
            cell(ui, text_w, main, 12.0, TEXT, false);
        } else {
            let t = format!("{main} · {sub}");
            cell(ui, text_w, &t, 12.0, TEXT, false);
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new(format!("{} 次", group_thousands(count))).size(font_size(11.0)).color(MUTED));
        });
    });
    let (rect, _) = ui.allocate_exact_size(vec2(width.max(60.0), 3.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(1.5), Color32::from_rgb(29, 35, 44));
    let frac = if max_count > 0 {
        (count as f32 / max_count as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    if frac > 0.0 {
        p.rect_filled(
            Rect::from_min_size(rect.min, vec2(rect.width() * frac, rect.height())),
            Rounding::same(1.5),
            alpha(accent(), 180),
        );
    }
    ui.add_space(3.0);
}

fn lb_activity_chart(
    ui: &mut Ui,
    activity: &[(String, i64)],
    range: &str,
    width: f32,
    height: f32,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    if activity.is_empty() {
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            "该范围内暂无收听活跃度数据",
            FontId::proportional(font_size(12.0)),
            MUTED,
        );
        return;
    }
    // 按范围取合适数量的时间段：本周 7 天、本月最近 30 天、今年 12 个月、全部最近 16 年
    let take = match range {
        "week" | "this_week" => 7,
        "month" | "this_month" => 30,
        "year" | "this_year" => 12,
        _ => 16,
    };
    let start = activity.len().saturating_sub(take);
    let data = &activity[start..];
    let max = data.iter().map(|d| d.1).max().unwrap_or(0).max(1);
    let p = ui.painter();
    let plot = Rect::from_min_max(
        pos2(rect.left(), rect.top() + 16.0),
        pos2(rect.right(), rect.bottom() - 24.0),
    );
    for i in 0..=3 {
        let y = plot.top() + plot.height() * i as f32 / 3.0;
        p.line_segment(
            [pos2(plot.left(), y), pos2(plot.right(), y)],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 10)),
        );
    }
    let n = data.len().max(1);
    let slot = plot.width() / n as f32;
    let bar_w = (slot * 0.5).clamp(4.0, 28.0);
    let label_step = (((n as f32 * 48.0) / plot.width().max(1.0)).ceil() as usize).max(1);
    // 让最后一个时间段始终带刻度，同时向前按步长等距排布，避免「12-28 12-30」这类相邻刻度重叠
    let first_label = (n - 1) % label_step;
    for (i, (label, count)) in data.iter().enumerate() {
        let cx = plot.left() + slot * (i as f32 + 0.5);
        let h = (*count as f32 / max as f32) * (plot.height() - 16.0);
        let top = plot.bottom() - h;
        let is_last = i == data.len() - 1;
        let col = if is_last {
            accent()
        } else {
            alpha(accent(), 110)
        };
        if h > 0.5 {
            p.rect_filled(
                Rect::from_min_max(pos2(cx - bar_w / 2.0, top), pos2(cx + bar_w / 2.0, plot.bottom())),
                Rounding::same(4.0),
                col,
            );
        }
        if i % label_step == first_label {
            let short: String = label.chars().take(7).collect();
            p.text(
                pos2(cx, rect.bottom() - 10.0),
                Align2::CENTER_CENTER,
                short,
                FontId::proportional(font_size(10.0)),
                MUTED,
            );
        }
        if n <= 8 || is_last || *count == max {
            if *count > 0 {
                p.text(
                    pos2(cx, top - 4.0),
                    Align2::CENTER_BOTTOM,
                    group_thousands(*count),
                    FontId::proportional(font_size(10.5)),
                    TEXT,
                );
            }
        }
    }
}

fn lb_album_collage(ui: &mut Ui, albums: &[crate::listenbrainz::LbAlbum], width: f32) {
    if albums.is_empty() {
        ui.label(RichText::new("该范围内暂无专辑数据").size(font_size(12.0)).color(MUTED));
        return;
    }
    let gap = 8.0;
    let cell_w = ((width - gap * 2.0) / 3.0).max(60.0);
    let palette = [
        accent(),
        BLUE,
        PURPLE,
        AMBER,
        Color32::from_rgb(244, 114, 182),
        Color32::from_rgb(45, 212, 191),
    ];
    for chunk in albums.iter().take(6).collect::<Vec<_>>().chunks(3) {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for a in chunk {
                ui.allocate_ui_with_layout(vec2(cell_w, 112.0), Layout::top_down(Align::Min), |ui| {
                    ui.set_min_width(cell_w);
                    ui.set_max_width(cell_w);
                    let tile_h = 84.0;
                    let (rect, resp) = ui.allocate_exact_size(vec2(cell_w, tile_h), Sense::hover());
                    let hash = a
                        .name
                        .bytes()
                        .fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
                    let c1 = palette[(hash as usize) % palette.len()];
                    let c2 = palette[((hash as usize / 7) + 2) % palette.len()];
                    let p = ui.painter();
                    let steps = 20;
                    for i in 0..steps {
                        let t = i as f32 / (steps - 1) as f32;
                        let col = lerp_color(c1, c2, t);
                        let x0 = rect.left() + rect.width() * i as f32 / steps as f32;
                        let x1 = rect.left() + rect.width() * (i + 1) as f32 / steps as f32 + 0.5;
                        p.rect_filled(
                            Rect::from_min_max(pos2(x0, rect.top()), pos2(x1, rect.bottom())),
                            Rounding::ZERO,
                            col,
                        );
                    }
                    let ch = a
                        .name
                        .chars()
                        .find(|c| c.is_alphanumeric())
                        .unwrap_or('♪')
                        .to_uppercase()
                        .to_string();
                    p.text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        ch,
                        FontId::proportional(font_size(28.0)),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 210),
                    );
                    p.rect_stroke(
                        rect,
                        Rounding::same(8.0),
                        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 36)),
                    );
                    clip_rounded_corners(p, rect, 8.0, card_fill());
                    resp.on_hover_text(format!(
                        "{}\n{} · {} 次",
                        a.name,
                        if a.artist.is_empty() { "未知艺人" } else { &a.artist },
                        a.listen_count
                    ));
                    ui.add_space(3.0);
                    ui.add(
                        Label::new(RichText::new(&a.name).size(font_size(10.5)).color(TEXT)).truncate(),
                    );
                    ui.add(
                        Label::new(
                            RichText::new(if a.artist.is_empty() { "—" } else { &a.artist })
                                .size(font_size(9.5))
                                .color(MUTED),
                        )
                        .truncate(),
                    );
                });
            }
        });
        ui.add_space(6.0);
    }
}

fn lb_daily_heatmap(ui: &mut Ui, rows: &[Vec<i64>]) {
    if rows.len() != 7 || rows.iter().any(|r| r.len() != 24) {
        ui.label(RichText::new("该范围暂无每日时段分布数据").size(font_size(12.0)).color(MUTED));
        return;
    }
    let max = rows.iter().flatten().copied().max().unwrap_or(0).max(1);
    let avail = ui.available_width();
    let label_w = 44.0;
    let gap = 3.0;
    let cell_w = ((avail - label_w - gap * 23.0) / 24.0).max(6.0);
    let cell_h = 17.0;
    let days = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
    let avg: Vec<f64> = (0..24)
        .map(|h| (0..7).map(|d| rows[d][h] as f64).sum::<f64>() / 7.0)
        .collect();
    let old_spacing = ui.spacing().item_spacing;
    ui.spacing_mut().item_spacing = vec2(gap, 4.0);
    for r in 0..8 {
        ui.horizontal(|ui| {
            ui.add_sized(
                [label_w, cell_h],
                Label::new(
                    RichText::new(if r == 0 { "日均" } else { days[r - 1] })
                        .size(font_size(10.5))
                        .color(MUTED),
                ),
            );
            for h in 0..24 {
                let (rect, resp) = ui.allocate_exact_size(vec2(cell_w, cell_h), Sense::hover());
                let val = if r == 0 {
                    avg[h]
                } else {
                    rows[r - 1][h] as f64
                };
                let col = if val <= 0.0 {
                    Color32::from_rgb(26, 31, 39)
                } else {
                    let t = (val / max as f64).sqrt().clamp(0.0, 1.0) as f32;
                    lerp_color(Color32::from_rgb(31, 43, 52), accent(), 0.25 + 0.75 * t)
                };
                ui.painter().rect_filled(rect, Rounding::same(3.0), col);
                let tip = if r == 0 {
                    format!("日均 · {:02}:00 — {:.1} 次", h, val)
                } else {
                    format!("{} · {:02}:00 — {} 次", days[r - 1], h, val as i64)
                };
                resp.on_hover_text(tip);
            }
        });
    }
    // 横轴小时标签：使用与色块相同的固定列宽，居中绘制在每个小时列下方
    ui.horizontal(|ui| {
        ui.add_space(label_w);
        for h in 0..24 {
            let (r, _) = ui.allocate_exact_size(vec2(cell_w, 16.0), Sense::hover());
            if h % 2 == 0 {
                ui.painter().text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    format!("{h}"),
                    FontId::proportional(font_size(9.5)),
                    MUTED,
                );
            }
        }
    });
    ui.spacing_mut().item_spacing = old_spacing;
    let mut best = (0usize, 0usize, 0i64);
    for d in 0..7 {
        for h in 0..24 {
            if rows[d][h] > best.2 {
                best = (d, h, rows[d][h]);
            }
        }
    }
    ui.add_space(4.0);
    if best.2 > 0 {
        ui.label(
            RichText::new(format!(
                "最活跃时段：{} · {:02}:00（{} 次）",
                days[best.0], best.1, best.2
            ))
            .size(font_size(11.0))
            .color(MUTED),
        );
    } else {
        ui.label(RichText::new("该范围暂无按小时分布数据").size(font_size(11.0)).color(MUTED));
    }
}

fn lb_decade_chart(ui: &mut Ui, eras: &[(i64, i64)], width: f32, height: f32) {
    let mut decades: std::collections::BTreeMap<i64, i64> = std::collections::BTreeMap::new();
    for (year, count) in eras {
        if *count > 0 {
            *decades.entry((year / 10) * 10).or_default() += *count;
        }
    }
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    if decades.is_empty() {
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            "该范围暂无年代分布数据",
            FontId::proportional(font_size(12.0)),
            MUTED,
        );
        return;
    }
    let data: Vec<(i64, i64)> = decades.into_iter().collect();
    let max = data.iter().map(|d| d.1).max().unwrap_or(1).max(1);
    let p = ui.painter();
    let plot = Rect::from_min_max(
        pos2(rect.left(), rect.top() + 18.0),
        pos2(rect.right(), rect.bottom() - 26.0),
    );
    for i in 0..=3 {
        let y = plot.top() + plot.height() * i as f32 / 3.0;
        p.line_segment(
            [pos2(plot.left(), y), pos2(plot.right(), y)],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 10)),
        );
    }
    let n = data.len().max(1);
    let slot = plot.width() / n as f32;
    let bar_w = (slot * 0.42).clamp(8.0, 42.0);
    for (i, (decade, count)) in data.iter().enumerate() {
        let cx = plot.left() + slot * (i as f32 + 0.5);
        let h = (*count as f32 / max as f32) * (plot.height() - 16.0);
        let top = plot.bottom() - h;
        p.rect_filled(
            Rect::from_min_max(pos2(cx - bar_w / 2.0, top), pos2(cx + bar_w / 2.0, plot.bottom())),
            Rounding::same(4.0),
            alpha(accent(), if i + 1 == n { 255 } else { 150 }),
        );
        p.text(
            pos2(cx, rect.bottom() - 12.0),
            Align2::CENTER_CENTER,
            format!("{decade}s"),
            FontId::proportional(font_size(10.5)),
            MUTED,
        );
        if *count > 0 {
            p.text(
                pos2(cx, top - 4.0),
                Align2::CENTER_BOTTOM,
                format!("{count}"),
                FontId::proportional(font_size(10.5)),
                TEXT,
            );
        }
    }
}

fn lb_country_bars(ui: &mut Ui, countries: &[crate::listenbrainz::LbCountry], width: f32) {
    if countries.is_empty() {
        ui.label(RichText::new("该范围暂无艺人来源地区数据").size(font_size(12.0)).color(MUTED));
        return;
    }
    let max = countries
        .iter()
        .map(|c| c.listen_count)
        .max()
        .unwrap_or(1)
        .max(1);
    for c in countries.iter().take(8) {
        let artists = if c.artists.is_empty() {
            "未知艺人".to_string()
        } else {
            c.artists
                .iter()
                .take(2)
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>()
                .join("、")
        };
        let label = format!("{} ({})", region_label(&c.code), c.code);
        let (rect, resp) = ui.allocate_exact_size(vec2(width.max(60.0), 24.0), Sense::hover());
        let p = ui.painter();
        p.text(
            pos2(rect.left(), rect.center().y),
            Align2::LEFT_CENTER,
            &label,
            FontId::proportional(font_size(12.0)),
            TEXT,
        );
        p.text(
            pos2(rect.right(), rect.center().y),
            Align2::RIGHT_CENTER,
            format!("{} 次 · {} 位艺人", group_thousands(c.listen_count), c.artist_count),
            FontId::proportional(font_size(11.0)),
            MUTED,
        );
        resp.on_hover_text(format!("{}：{}", label, artists));
        let (bar, _) = ui.allocate_exact_size(vec2(width.max(60.0), 3.0), Sense::hover());
        ui.painter().rect_filled(bar, Rounding::same(1.5), Color32::from_rgb(29, 35, 44));
        let frac = (c.listen_count as f32 / max as f32).clamp(0.0, 1.0);
        if frac > 0.0 {
            ui.painter().rect_filled(
                Rect::from_min_size(bar.min, vec2(bar.width() * frac, bar.height())),
                Rounding::same(1.5),
                alpha(accent(), 180),
            );
        }
        ui.add_space(5.0);
    }
}

fn lb_genre_bars(ui: &mut Ui, genres: &[(String, i64)], width: f32) {
    if genres.is_empty() {
        ui.label(
            RichText::new("该范围暂无曲风数据（ListenBrainz 曲风统计由曲目标签生成，部分账号或范围可能为空）")
                .size(font_size(12.0))
                .color(MUTED),
        );
        return;
    }
    let max = genres.iter().map(|g| g.1).max().unwrap_or(1).max(1);
    for (i, (genre, count)) in genres.iter().take(8).enumerate() {
        let col = lb_series_color(i);
        let (rect, resp) = ui.allocate_exact_size(vec2(width.max(60.0), 24.0), Sense::hover());
        let p = ui.painter();
        p.text(
            pos2(rect.left(), rect.center().y),
            Align2::LEFT_CENTER,
            genre,
            FontId::proportional(font_size(12.0)),
            TEXT,
        );
        p.text(
            pos2(rect.right(), rect.center().y),
            Align2::RIGHT_CENTER,
            format!("{} 次", group_thousands(*count)),
            FontId::proportional(font_size(11.0)),
            MUTED,
        );
        resp.on_hover_text(format!("{genre}：{count} 次"));
        let (bar, _) = ui.allocate_exact_size(vec2(width.max(60.0), 3.0), Sense::hover());
        ui.painter().rect_filled(bar, Rounding::same(1.5), Color32::from_rgb(29, 35, 44));
        let frac = (*count as f32 / max as f32).clamp(0.0, 1.0);
        ui.painter().rect_filled(
            Rect::from_min_size(bar.min, vec2(bar.width() * frac, bar.height())),
            Rounding::same(1.5),
            alpha(col, 200),
        );
        ui.add_space(5.0);
    }
}

fn lb_series_color(i: usize) -> Color32 {
    let palette = [
        accent(),
        BLUE,
        PURPLE,
        AMBER,
        Color32::from_rgb(244, 114, 182),
        Color32::from_rgb(45, 212, 191),
        Color32::from_rgb(251, 146, 60),
        Color32::from_rgb(148, 163, 184),
    ];
    palette[i % palette.len()]
}

fn lb_genre_hours_chart(
    ui: &mut Ui,
    hours: &[crate::listenbrainz::LbGenreHour],
    top_genres: &[(String, i64)],
    width: f32,
    height: f32,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    if hours.is_empty() || top_genres.is_empty() {
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            "该范围暂无曲风时段分布数据",
            FontId::proportional(font_size(12.0)),
            MUTED,
        );
        return;
    }
    let top: Vec<String> = top_genres.iter().take(6).map(|(g, _)| g.clone()).collect();
    let mut series: Vec<(String, Color32, [i64; 24])> = top
        .iter()
        .enumerate()
        .map(|(i, g)| (g.clone(), lb_series_color(i), [0i64; 24]))
        .collect();
    let mut other_name: Vec<String> = Vec::new();
    let mut other = [0i64; 24];
    for h in hours {
        let hour = (h.hour as usize).min(23);
        if let Some(idx) = top.iter().position(|g| g == &h.genre) {
            series[idx].2[hour] += h.listen_count;
        } else {
            if !other_name.iter().any(|n| n == &h.genre) {
                other_name.push(h.genre.clone());
            }
            other[hour] += h.listen_count;
        }
    }
    if other.iter().any(|v| *v > 0) {
        series.push(("其他".to_string(), lb_series_color(7), other));
    }
    let totals: Vec<i64> = (0..24)
        .map(|h| series.iter().map(|(_, _, arr)| arr[h]).sum())
        .collect();
    let max = totals.iter().copied().max().unwrap_or(1).max(1);
    let p = ui.painter();
    let plot = Rect::from_min_max(
        pos2(rect.left(), rect.top() + 12.0),
        pos2(rect.right(), rect.bottom() - 52.0),
    );
    for i in 0..=3 {
        let y = plot.top() + plot.height() * i as f32 / 3.0;
        p.line_segment(
            [pos2(plot.left(), y), pos2(plot.right(), y)],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 10)),
        );
    }
    let slot = plot.width() / 24.0;
    let bar_w = (slot * 0.58).clamp(3.0, 16.0);
    for h in 0..24 {
        let cx = plot.left() + slot * (h as f32 + 0.5);
        let mut y = plot.bottom();
        for (_, col, arr) in &series {
            let v = arr[h];
            if v <= 0 {
                continue;
            }
            let seg = (v as f32 / max as f32) * plot.height();
            p.rect_filled(
                Rect::from_min_max(pos2(cx - bar_w / 2.0, y - seg), pos2(cx + bar_w / 2.0, y)),
                Rounding::ZERO,
                *col,
            );
            y -= seg;
        }
        if h % 3 == 0 {
            p.text(
                pos2(cx, plot.bottom() + 9.0),
                Align2::CENTER_CENTER,
                format!("{h}"),
                FontId::proportional(font_size(9.5)),
                MUTED,
            );
        }
    }
    p.text(
        pos2(plot.right(), plot.bottom() + 20.0),
        Align2::RIGHT_CENTER,
        "时",
        FontId::proportional(font_size(9.5)),
        MUTED,
    );
    // 图例（最多两行，每行 4 项）
    let legend_y1 = rect.bottom() - 16.0;
    let legend_y2 = rect.bottom() - 3.0;
    let col_w = rect.width() / 4.0;
    for (i, (name, col, _)) in series.iter().take(8).enumerate() {
        let row = i / 4;
        let col_i = i % 4;
        let x = rect.left() + col_w * col_i as f32;
        let y = if row == 0 { legend_y1 } else { legend_y2 };
        p.rect_filled(
            Rect::from_min_size(pos2(x, y - 4.0), vec2(8.0, 8.0)),
            Rounding::same(2.0),
            *col,
        );
        let short: String = name.chars().take(14).collect();
        p.text(
            pos2(x + 12.0, y),
            Align2::LEFT_CENTER,
            short,
            FontId::proportional(font_size(10.0)),
            MUTED,
        );
    }
}

fn lb_evolution_chart(
    ui: &mut Ui,
    entries: &[crate::listenbrainz::LbArtistEvolution],
    width: f32,
    height: f32,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    if entries.is_empty() {
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            "该范围暂无艺人演变数据",
            FontId::proportional(font_size(12.0)),
            MUTED,
        );
        return;
    }
    let mut totals: HashMap<&str, i64> = HashMap::new();
    let mut units: Vec<i64> = Vec::new();
    let mut unit_labels: HashMap<i64, String> = HashMap::new();
    for e in entries {
        *totals.entry(e.artist.as_str()).or_default() += e.listen_count;
        if !units.contains(&e.time_unit) {
            units.push(e.time_unit);
        }
        if !e.label.is_empty() {
            unit_labels
                .entry(e.time_unit)
                .or_insert_with(|| e.label.clone());
        }
    }
    let has_labels = !unit_labels.is_empty();
    units.sort_unstable();
    let mut artists: Vec<(&str, i64)> = totals.into_iter().collect();
    artists.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    artists.truncate(8);
    let series: Vec<(String, Color32, HashMap<i64, i64>)> = artists
        .iter()
        .enumerate()
        .map(|(i, (name, _))| {
            let mut m = HashMap::new();
            for e in entries {
                if e.artist == *name {
                    *m.entry(e.time_unit).or_default() += e.listen_count;
                }
            }
            (name.to_string(), lb_series_color(i), m)
        })
        .collect();
    let totals_per_unit: Vec<i64> = units
        .iter()
        .map(|u| series.iter().map(|(_, _, m)| *m.get(u).unwrap_or(&0)).sum())
        .collect();
    let max = totals_per_unit.iter().copied().max().unwrap_or(1).max(1);
    let p = ui.painter();
    let plot = Rect::from_min_max(
        pos2(rect.left(), rect.top() + 12.0),
        pos2(rect.right(), rect.bottom() - 92.0),
    );
    for i in 0..=3 {
        let y = plot.top() + plot.height() * i as f32 / 3.0;
        p.line_segment(
            [pos2(plot.left(), y), pos2(plot.right(), y)],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 10)),
        );
    }
    let n = units.len().max(1);
    let slot = plot.width() / n as f32;
    let bar_w = (slot * 0.55).clamp(4.0, 28.0);
    for (i, unit) in units.iter().enumerate() {
        let cx = plot.left() + slot * (i as f32 + 0.5);
        let mut y = plot.bottom();
        for (_, col, m) in &series {
            let v = *m.get(unit).unwrap_or(&0);
            if v <= 0 {
                continue;
            }
            let seg = (v as f32 / max as f32) * plot.height();
            p.rect_filled(
                Rect::from_min_max(pos2(cx - bar_w / 2.0, y - seg), pos2(cx + bar_w / 2.0, y)),
                Rounding::ZERO,
                *col,
            );
            y -= seg;
        }
        if n <= 16 || i % ((n / 8).max(1)) == 0 || i + 1 == n {
            let axis_label = unit_labels
                .get(unit)
                .cloned()
                .unwrap_or_else(|| format!("{unit}"));
            p.text(
                pos2(cx, plot.bottom() + 9.0),
                Align2::CENTER_CENTER,
                axis_label,
                FontId::proportional(font_size(9.5)),
                MUTED,
            );
        }
    }
    p.text(
        pos2(plot.right(), plot.bottom() + 30.0),
        Align2::RIGHT_CENTER,
        if has_labels {
            "日期（本地时间）"
        } else {
            "时间单元（通常为日）"
        },
        FontId::proportional(font_size(9.5)),
        MUTED,
    );
    // 图例固定两行，行距按放大后的字号留足，避免上下行重叠
    let legend_y1 = rect.bottom() - 34.0;
    let legend_y2 = rect.bottom() - 12.0;
    let col_w = rect.width() / 4.0;
    for (i, (name, col, _)) in series.iter().take(8).enumerate() {
        let row = i / 4;
        let col_i = i % 4;
        let x = rect.left() + col_w * col_i as f32;
        let y = if row == 0 { legend_y1 } else { legend_y2 };
        p.rect_filled(
            Rect::from_min_size(pos2(x, y - 4.0), vec2(8.0, 8.0)),
            Rounding::same(2.0),
            *col,
        );
        let short: String = name.chars().take(14).collect();
        p.text(
            pos2(x + 12.0, y),
            Align2::LEFT_CENTER,
            short,
            FontId::proportional(font_size(10.0)),
            MUTED,
        );
    }
}

fn region_label(code: &str) -> String {
    match code {
        "CHN" => "中国大陆",
        "HKG" => "中国香港",
        "TWN" => "中国台湾",
        "MAC" => "中国澳门",
        "USA" => "美国",
        "GBR" => "英国",
        "JPN" => "日本",
        "KOR" => "韩国",
        "FRA" => "法国",
        "DEU" => "德国",
        "CAN" => "加拿大",
        "AUS" => "澳大利亚",
        "SGP" => "新加坡",
        "MYS" => "马来西亚",
        "SWE" => "瑞典",
        "NOR" => "挪威",
        "FIN" => "芬兰",
        "DNK" => "丹麦",
        "ISL" => "冰岛",
        "NLD" => "荷兰",
        "ITA" => "意大利",
        "ESP" => "西班牙",
        "RUS" => "俄罗斯",
        "IND" => "印度",
        "BRA" => "巴西",
        "MEX" => "墨西哥",
        "IRL" => "爱尔兰",
        "NZL" => "新西兰",
        "CHE" => "瑞士",
        "AUT" => "奥地利",
        "BEL" => "比利时",
        "POL" => "波兰",
        "ARG" => "阿根廷",
        _ => return code.to_string(),
    }
    .to_string()
}

// ==================== 设置页 ====================

impl App {
fn page_settings(&mut self, ui: &mut Ui) {
        let cfg = self.shared.config();
        if !self.settings_initialized {
            self.username_input = cfg.username.clone();
            self.playing_now = cfg.playing_now;
            self.threshold_percent = cfg.threshold_percent;
            self.autostart_enabled = autostart::is_enabled();
            self.accent_edit =
                config::parse_hex_rgb(&cfg.accent_color).unwrap_or([52, 211, 153]);
            self.settings_initialized = true;
        }

        page_heading(ui, "PREFERENCES", "设置", "外观、上报规则、窗口行为与数据文件；修改后立即生效");
        ui.add_space(12.0);

        ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let w = ui.available_width().min(920.0);
            ui.set_width(w);

            // ---- 外观与窗口行为（WinUI 设置卡片：图标 + 标题/说明 + 右侧开关） ----
            let mut toggle_transparency = false;
            let mut toggle_tray: Option<bool> = None;
            let mut toggle_autostart = false;
            settings_card(ui, |ui| {
                if setting_row_toggle(
                    ui,
                    SetIcon::Transparency,
                    "透明效果",
                    "窗口和表面使用半透明磨砂亚克力材质（Windows 11 Acrylic）",
                    self.transparency,
                ) {
                    toggle_transparency = true;
                }
                settings_divider(ui);
                let close_to_tray = cfg.close_to_tray();
                if setting_row_toggle(
                    ui,
                    SetIcon::Window,
                    "关闭窗口时最小化到系统托盘",
                    "关闭后继续后台统计，可从托盘恢复或退出；关闭此项则直接退出应用",
                    close_to_tray,
                ) {
                    toggle_tray = Some(!close_to_tray);
                }
                settings_divider(ui);
                if setting_row_toggle(
                    ui,
                    SetIcon::Power,
                    "开机自启",
                    "登录 Windows 后自动启动本程序（写入当前用户启动项）",
                    self.autostart_enabled,
                ) {
                    toggle_autostart = true;
                }
                if let Some(err) = &self.tray_error {
                    ui.add_space(2.0);
                    ui.label(RichText::new(err).size(font_size(11.0)).color(AMBER));
                    ui.add_space(4.0);
                }
            });
            if toggle_transparency {
                let target = !self.transparency;
                self.apply_transparency(target);
                ui.ctx().request_repaint();
            }
            if let Some(to_tray) = toggle_tray {
                let mut new_cfg = self.shared.config();
                new_cfg.close_action = if to_tray {
                    config::CLOSE_ACTION_TRAY.to_string()
                } else {
                    config::CLOSE_ACTION_QUIT.to_string()
                };
                self.save_config(
                    new_cfg,
                    Some(if to_tray {
                        "关闭窗口时将最小化到系统托盘"
                    } else {
                        "关闭窗口时将直接退出应用"
                    }),
                );
            }
            if toggle_autostart {
                let target = !self.autostart_enabled;
                match autostart::set_enabled(target) {
                    Ok(()) => {
                        self.autostart_enabled = autostart::is_enabled();
                        self.toast(if target { "已开启开机自启" } else { "已关闭开机自启" });
                    }
                    Err(e) => self.toast(format!("设置开机自启失败: {e:#}")),
                }
            }
            ui.add_space(14.0);

            // ---- 主题色（WinUI 颜色选择网格） ----
            settings_card(ui, |ui| {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let (ir, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
                    draw_setting_icon(ui.painter(), ir, SetIcon::Theme, Color32::from_rgb(214, 220, 232));
                    ui.add_space(12.0);
                    ui.vertical(|ui| {
                        ui.label(RichText::new("主题色").size(font_size(14.0)).color(TEXT));
                        ui.label(
                            RichText::new("实时应用到按钮、开关、导航高亮与统计图表")
                                .size(font_size(11.5))
                                .color(MUTED),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        badge(
                            ui,
                            &config::rgb_to_hex(self.accent_edit),
                            accent(),
                            alpha(accent(), 28),
                        );
                    });
                });
                ui.add_space(10.0);
                settings_divider(ui);
                ui.add_space(10.0);
                ui.label(RichText::new("Windows 颜色").size(font_size(12.0)).color(MUTED));
                ui.add_space(6.0);
                let mut clicked: Option<[u8; 3]> = None;
                let sw = 40.0;
                let sgap = 6.0;
                let cols = 6usize;
                for chunk in THEME_PRESETS.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = sgap;
                        ui.add_space(22.0);
                        for (name, rgb) in chunk {
                            let selected = self.accent_edit == *rgb;
                            let col = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                            let (rect, resp) = ui.allocate_exact_size(vec2(sw, sw), Sense::click());
                            ui.painter().rect_filled(rect, Rounding::same(4.0), col);
                            if selected {
                                // WinUI 取色器选中态：白色描边 + 白色对勾
                                ui.painter().rect_stroke(
                                    rect.expand(2.0),
                                    Rounding::same(5.0),
                                    Stroke::new(2.0_f32, Color32::WHITE),
                                );
                                let c = rect.center();
                                ui.painter().add(Shape::line(
                                    vec![
                                        pos2(c.x - 7.0, c.y),
                                        pos2(c.x - 2.0, c.y + 5.0),
                                        pos2(c.x + 8.0, c.y - 6.0),
                                    ],
                                    Stroke::new(2.0_f32, Color32::WHITE),
                                ));
                            } else if resp.hovered() {
                                ui.painter().rect_stroke(
                                    rect.expand(1.5),
                                    Rounding::same(5.0),
                                    Stroke::new(1.0_f32, alpha(Color32::WHITE, 140)),
                                );
                            }
                            let resp = resp.on_hover_text(format!("{name} {}", config::rgb_to_hex(*rgb)));
                            if resp.clicked() {
                                clicked = Some(*rgb);
                            }
                        }
                    });
                    ui.add_space(sgap);
                }
                if let Some(rgb) = clicked {
                    self.apply_accent_color(rgb, Some("主题色已更新并保存"));
                }
                ui.add_space(4.0);
                settings_divider(ui);
                ui.add_space(10.0);
                ui.label(RichText::new("自定义颜色").size(font_size(12.0)).color(MUTED));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    let mut edit = self.accent_edit;
                    let mut changed = false;
                    for (label, idx) in [("R", 0usize), ("G", 1), ("B", 2)] {
                        ui.label(RichText::new(label).size(font_size(11.5)).color(MUTED));
                        ui.style_mut().spacing.slider_width = 92.0;
                        if ui
                            .add(egui::Slider::new(&mut edit[idx], 0..=255).show_value(true))
                            .changed()
                        {
                            changed = true;
                        }
                        ui.add_space(6.0);
                    }
                    let col = Color32::from_rgb(edit[0], edit[1], edit[2]);
                    let (swatch, _) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::hover());
                    ui.painter().rect_filled(swatch, Rounding::same(4.0), col);
                    ui.painter().rect_stroke(
                        swatch,
                        Rounding::same(4.0),
                        Stroke::new(1.0_f32, alpha(Color32::WHITE, 90)),
                    );
                    ui.add_space(6.0);
                    ui.label(RichText::new(config::rgb_to_hex(edit)).size(font_size(12.0)).color(TEXT));
                    ui.add_space(8.0);
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("保存自定义颜色")
                                    .size(font_size(12.5))
                                    .color(on_accent()),
                            )
                            .fill(accent())
                            .rounding(Rounding::same(4.0)),
                        )
                        .clicked()
                    {
                        self.apply_accent_color(edit, Some("自定义主题色已保存"));
                    }
                    if changed {
                        self.accent_edit = edit;
                        set_accent(col);
                    }
                });
                ui.add_space(10.0);
            });
            ui.add_space(14.0);

            // ---- 上报规则 ----
            settings_card(ui, |ui| {
                if setting_row_toggle(
                    ui,
                    SetIcon::Signal,
                    "正在播放",
                    "曲目开始时向 ListenBrainz 发送 playing_now",
                    self.playing_now,
                ) {
                    self.playing_now = !self.playing_now;
                }
                settings_divider(ui);
                let row_h = 68.0;
                ui.allocate_ui_with_layout(
                    vec2(ui.available_width(), row_h),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        let (ir, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
                        draw_setting_icon(
                            ui.painter(),
                            ir,
                            SetIcon::Rule,
                            Color32::from_rgb(214, 220, 232),
                        );
                        ui.add_space(12.0);
                        ui.vertical(|ui| {
                            ui.label(RichText::new("记录门槛").size(font_size(14.0)).color(TEXT));
                            ui.label(
                                RichText::new("门槛 = min(曲长 × 百分比, 4 分钟)；当前百分比")
                                    .size(font_size(11.5))
                                    .color(MUTED),
                            );
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.style_mut().spacing.slider_width = 220.0;
                            ui.add(
                                egui::Slider::new(&mut self.threshold_percent, 1.0..=100.0)
                                    .suffix("%")
                                    .fixed_decimals(0),
                            );
                        });
                    },
                );
                settings_divider(ui);
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.add_space(6.0);
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("保存设置").size(font_size(13.0)).color(on_accent()).strong(),
                            )
                            .fill(accent())
                            .rounding(Rounding::same(4.0))
                            .min_size(vec2(112.0, 32.0)),
                        )
                        .clicked()
                    {
                        let mut new_cfg = self.shared.config();
                        new_cfg.playing_now = self.playing_now;
                        new_cfg.threshold_percent = self.threshold_percent;
                        new_cfg.username = self.username_input.trim().to_string();
                        self.save_config(new_cfg, Some("设置已保存，约 1 秒内生效"));
                    }
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("保存上报规则与 ListenBrainz 用户名")
                            .size(font_size(11.5))
                            .color(MUTED),
                    );
                });
                ui.add_space(8.0);
            });
            ui.add_space(14.0);

            // ---- ListenBrainz 账户 ----
            settings_card(ui, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let (ir, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
                    draw_setting_icon(ui.painter(), ir, SetIcon::Signal, Color32::from_rgb(214, 220, 232));
                    ui.add_space(12.0);
                    ui.vertical(|ui| {
                        ui.label(RichText::new("ListenBrainz 账户").size(font_size(14.0)).color(TEXT));
                        ui.label(
                            RichText::new("User Token 仅保存在本机 config.toml，不会上传到其他服务")
                                .size(font_size(11.5))
                                .color(MUTED),
                        );
                    });
                });
                ui.add_space(8.0);
                settings_divider(ui);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [110.0, 22.0],
                        Label::new(RichText::new("User Token").size(font_size(12.5)).color(MUTED)),
                    );
                    if cfg.token.is_empty() {
                        badge(ui, "未配置", AMBER, Color32::from_rgba_unmultiplied(251, 191, 36, 24));
                    } else {
                        badge(ui, &mask_token(&cfg.token), accent(), alpha(accent(), 26));
                    }
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [110.0, 22.0],
                        Label::new(RichText::new("设置新 Token").size(font_size(12.5)).color(MUTED)),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.token_input)
                            .password(true)
                            .desired_width(380.0)
                            .hint_text(
                                RichText::new("粘贴 ListenBrainz → Settings → Access token")
                                    .color(Color32::from_rgb(120, 128, 144)),
                            ),
                    );
                    let btn_text = if self.token_checking { "校验中..." } else { "校验并保存" };
                    if ui
                        .add_enabled(
                            !self.token_checking,
                            egui::Button::new(RichText::new(btn_text).size(font_size(12.5))),
                        )
                        .clicked()
                    {
                        self.start_token_check();
                    }
                });
                if let Some((col, msg)) = &self.token_status {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.add_space(110.0);
                        ui.add(Label::new(RichText::new(msg).size(font_size(11.5)).color(*col)).truncate());
                    });
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [110.0, 22.0],
                        Label::new(RichText::new("用户名").size(font_size(12.5)).color(MUTED)),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.username_input)
                            .desired_width(240.0)
                            .hint_text(
                                RichText::new("用于 ListenBrainz 页面查看公开统计")
                                    .color(Color32::from_rgb(120, 128, 144)),
                            ),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("保存后生效")
                            .size(font_size(11.5))
                            .color(MUTED),
                    );
                });
                ui.add_space(8.0);
            });
            ui.add_space(14.0);

            // ---- 数据与日志 ----
            settings_card(ui, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let (ir, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
                    draw_setting_icon(ui.painter(), ir, SetIcon::Storage, Color32::from_rgb(214, 220, 232));
                    ui.add_space(12.0);
                    ui.vertical(|ui| {
                        ui.label(RichText::new("数据与日志").size(font_size(14.0)).color(TEXT));
                        ui.label(
                            RichText::new(format!(
                                "windows-listenbrainz-smtc v{} · 数据均保存在项目目录中",
                                env!("CARGO_PKG_VERSION")
                            ))
                            .size(font_size(11.5))
                            .color(MUTED),
                        );
                    });
                });
                ui.add_space(8.0);
                settings_divider(ui);
                ui.add_space(8.0);
                for (k, p) in [
                    ("配置文件", config::config_path()),
                    ("播放历史 / 上报队列", config::db_path()),
                    ("运行日志", config::log_path()),
                ] {
                    ui.horizontal(|ui| {
                        ui.add_sized(
                            [150.0, 20.0],
                            Label::new(RichText::new(k).size(font_size(12.0)).color(MUTED)),
                        );
                        ui.add(
                            Label::new(RichText::new(p.display().to_string()).size(font_size(12.0)).color(TEXT))
                                .truncate(),
                        );
                    });
                }
                ui.add_space(8.0);
            });
            ui.add_space(20.0);
        });
    }
}

#[derive(Clone, Copy)]
enum SetIcon {
    Transparency,
    Window,
    Power,
    Theme,
    Signal,
    Rule,
    Storage,
}

/// WinUI 风格设置行图标：简约线性图形（28×28 区域内绘制）
fn draw_setting_icon(p: &Painter, rect: Rect, icon: SetIcon, color: Color32) {
    let s = Stroke::new(1.6_f32, color);
    let r = rect.shrink(4.0);
    let c = r.center();
    match icon {
        SetIcon::Transparency => {
            // 两块错位叠放的圆角面板，表达半透明材质
            let back = Rect::from_min_size(pos2(r.left(), r.top() + 4.0), vec2(13.0, 13.0));
            let front = Rect::from_min_size(pos2(r.left() + 5.0, r.top()), vec2(13.0, 13.0));
            p.rect_stroke(back, Rounding::same(3.0), s);
            p.rect_filled(front, Rounding::same(3.0), card_fill());
            p.rect_stroke(front, Rounding::same(3.0), s);
        }
        SetIcon::Window => {
            p.rect_stroke(r, Rounding::same(2.5), s);
            p.line_segment(
                [pos2(r.left(), r.top() + 5.5), pos2(r.right(), r.top() + 5.5)],
                s,
            );
            p.line_segment(
                [pos2(r.left() + 4.0, r.top() + 2.8), pos2(r.left() + 5.0, r.top() + 2.8)],
                Stroke::new(2.0_f32, color),
            );
        }
        SetIcon::Power => {
            p.circle_stroke(c, 7.0, s);
            p.line_segment([pos2(c.x, c.y - 8.5), pos2(c.x, c.y - 1.0)], s);
        }
        SetIcon::Theme => {
            p.circle_stroke(c, 7.0, s);
            p.circle_filled(pos2(c.x - 2.8, c.y - 2.0), 1.6, color);
            p.circle_filled(pos2(c.x + 2.8, c.y - 2.0), 1.6, color);
            p.circle_filled(pos2(c.x, c.y + 3.0), 1.6, color);
        }
        SetIcon::Signal => {
            for (i, h) in [6.0f32, 12.0, 8.0, 14.0, 7.0].iter().enumerate() {
                let x = r.left() + 2.0 + i as f32 * 4.6;
                p.line_segment(
                    [pos2(x, c.y + 7.0 - h), pos2(x, c.y + 7.0)],
                    Stroke::new(2.0_f32, color),
                );
            }
        }
        SetIcon::Rule => {
            for (i, y) in [0.22f32, 0.5, 0.78].iter().enumerate() {
                let cy = r.top() + r.height() * y;
                p.line_segment([pos2(r.left(), cy), pos2(r.right(), cy)], s);
                let kx = if i == 1 { r.left() + r.width() * 0.34 } else { r.left() + r.width() * 0.68 };
                p.circle_filled(pos2(kx, cy), 2.4, color);
            }
        }
        SetIcon::Storage => {
            for y in [0.25f32, 0.5, 0.75].iter() {
                let cy = r.top() + r.height() * y;
                p.rect_stroke(
                    Rect::from_min_max(pos2(r.left(), cy - 2.5), pos2(r.right(), cy + 3.5)),
                    Rounding::same(1.5),
                    s,
                );
            }
        }
    }
}

fn settings_card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::none()
        .fill(card_fill())
        .stroke(Stroke::new(1.0_f32, border_soft()))
        .rounding(Rounding::same(4.0))
        .inner_margin(Margin::symmetric(10.0, 8.0))
        .show(ui, add)
        .inner
}

fn settings_divider(ui: &mut Ui) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, 1.0), Sense::hover());
    ui.painter().rect_filled(
        rect,
        Rounding::ZERO,
        Color32::from_rgba_unmultiplied(255, 255, 255, 14),
    );
}

/// WinUI 设置行：左侧图标 + 标题/副标题，右侧「开/关」文字 + ToggleSwitch
fn setting_row_toggle(
    ui: &mut Ui,
    icon: SetIcon,
    title: &str,
    subtitle: &str,
    on: bool,
) -> bool {
    let full = ui.available_width();
    let mut toggled = false;
    ui.allocate_ui_with_layout(vec2(full, 68.0), Layout::left_to_right(Align::Center), |ui| {
        ui.set_min_width(full);
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(4.0);
        let (ir, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
        draw_setting_icon(ui.painter(), ir, icon, Color32::from_rgb(214, 220, 232));
        ui.add_space(12.0);
        let text_w = (full - 4.0 - 28.0 - 12.0 - 118.0).max(120.0);
        ui.allocate_ui_with_layout(vec2(text_w, 68.0), Layout::top_down(Align::Min), |ui| {
            ui.add_space(12.0);
            ui.add(Label::new(RichText::new(title).size(font_size(14.0)).color(TEXT)).truncate());
            ui.add_space(3.0);
            ui.add(Label::new(RichText::new(subtitle).size(font_size(11.5)).color(MUTED)).truncate());
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if toggle_switch(ui, on) {
                toggled = true;
            }
            ui.add_space(10.0);
            ui.label(
                RichText::new(if on { "开" } else { "关" })
                    .size(font_size(12.0))
                    .color(if on { accent() } else { MUTED }),
            );
        });
    });
    toggled
}

// ==================== 复用绘制辅助 ====================

fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::none()
        .fill(card_fill())
        .stroke(Stroke::new(1.0_f32, border_soft()))
        .rounding(Rounding::same(4.0))
        .inner_margin(Margin::same(16.0))
        .show(ui, add)
        .inner
}

fn badge(ui: &mut Ui, text: &str, fg: Color32, bg: Color32) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::proportional(font_size(10.5)), fg);
    let size = vec2(galley.size().x + 12.0, galley.size().y + 5.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, Rounding::same(4.0), bg);
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, fg);
}

fn pill(ui: &mut Ui, text: &str, active: bool) -> bool {
    let fg = if active { accent() } else { MUTED };
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::proportional(font_size(12.5)), fg);
    let size = vec2(galley.size().x + 24.0, 30.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let p = ui.painter();
    if active {
        // WinUI subtle button 选中态：浅主题色底 + 细描边，避免大块实心胶囊
        p.rect_filled(rect, Rounding::same(4.0), alpha(accent(), 28));
        p.rect_stroke(rect, Rounding::same(4.0), Stroke::new(1.0_f32, alpha(accent(), 150)));
    } else {
        let fill = if resp.hovered() {
            Color32::from_rgba_unmultiplied(255, 255, 255, 12)
        } else {
            card_fill()
        };
        p.rect_filled(rect, Rounding::same(4.0), fill);
        p.rect_stroke(rect, Rounding::same(4.0), Stroke::new(1.0_f32, Color32::from_rgb(80, 87, 102)));
    }
    let text_color = if active { accent() } else if resp.hovered() { TEXT } else { Color32::from_rgb(205, 210, 220) };
    p.galley(rect.center() - galley.size() / 2.0, galley, text_color);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn toggle_switch(ui: &mut Ui, on: bool) -> bool {
    // WinUI 3 ToggleSwitch：40×20 轨道、12px 圆形滑块、关闭态描边空心
    let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 20.0), Sense::click());
    let p = ui.painter();
    if on {
        p.rect_filled(rect, Rounding::same(10.0), accent());
    } else {
        p.rect_filled(rect, Rounding::same(10.0), Color32::from_rgba_unmultiplied(255, 255, 255, 14));
        p.rect_stroke(
            rect,
            Rounding::same(10.0),
            Stroke::new(1.0_f32, Color32::from_rgb(138, 146, 162)),
        );
    }
    let cx = if on { rect.right() - 10.0 } else { rect.left() + 10.0 };
    let thumb = if on { Color32::WHITE } else { Color32::from_rgb(190, 196, 208) };
    p.circle_filled(pos2(cx, rect.center().y), 5.5, thumb);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn stat_card(ui: &mut Ui, w: f32, title: &str, value: &str, unit: &str, _accent: Color32, _glyph: &str) {
    let inner_w = (w - 32.0).max(60.0);
    let unit_size = font_size(12.0);
    let unit_w = if unit.is_empty() {
        0.0
    } else {
        ui.painter()
            .layout_no_wrap(unit.to_string(), FontId::proportional(unit_size), MUTED)
            .size()
            .x
            + 4.0
    };
    let max_val_w = (inner_w - unit_w).max(24.0);
    // 根据实际字形宽度自动收缩数值字号，避免「9 小时 57 分钟」「100 / 115 / 134」被截断成省略号
    let mut val_size = font_size(28.0);
    let min_val_size = 16.0;
    while val_size > min_val_size {
        let g = ui
            .painter()
            .layout_no_wrap(value.to_string(), FontId::proportional(val_size), TEXT);
        if g.size().x <= max_val_w {
            break;
        }
        val_size -= 0.5;
    }
    ui.allocate_ui_with_layout(vec2(w, 104.0), Layout::top_down(Align::Min), |ui| {
        ui.set_max_width(w);
        let frame = egui::Frame::none()
            .fill(card_fill())
            .stroke(Stroke::new(1.0_f32, border_soft()))
            .rounding(Rounding::same(4.0))
            .inner_margin(Margin::same(16.0));
        frame.show(ui, |ui| {
            ui.set_min_size(vec2(inner_w, 72.0));
            ui.set_max_width(inner_w);
            ui.add(Label::new(RichText::new(title).size(font_size(12.0)).color(MUTED)).truncate());
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.add(
                    Label::new(RichText::new(value).size(val_size).color(TEXT).strong())
                        .truncate(),
                );
                if !unit.is_empty() {
                    ui.add(Label::new(RichText::new(unit).size(unit_size).color(MUTED)));
                }
            });
        });
    });
}

fn cell(ui: &mut Ui, width: f32, text: &str, size: f32, color: Color32, strong: bool) {
    ui.allocate_ui_with_layout(vec2(width, 24.0), Layout::left_to_right(Align::Center), |ui| {
        ui.set_min_width(width);
        ui.set_max_width(width);
        let mut rt = RichText::new(text).size(font_size(size)).color(color);
        if strong {
            rt = rt.strong();
        }
        ui.add(Label::new(rt).truncate());
    });
}

fn draw_texture_rounded(
    p: &Painter,
    rect: Rect,
    tex: egui::TextureId,
    img_w: u32,
    img_h: u32,
    radius: f32,
    bg: Color32,
) {
    // 先铺一层圆角底色（透明图标或图片圆角外不会露出脏底）
    p.rect_filled(rect, Rounding::same(radius), card2_fill());
    let target_aspect = rect.width() / rect.height().max(1.0);
    let img_aspect = img_w as f32 / img_h.max(1) as f32;
    let (mut u0, mut v0, mut u1, mut v1) = (0.0f32, 0.0f32, 1.0f32, 1.0f32);
    if img_aspect > target_aspect {
        let visible = target_aspect / img_aspect;
        u0 = (1.0 - visible) / 2.0;
        u1 = 1.0 - u0;
    } else if img_aspect < target_aspect {
        let visible = img_aspect / target_aspect;
        v0 = (1.0 - visible) / 2.0;
        v1 = 1.0 - v0;
    }
    p.image(
        tex,
        rect,
        Rect::from_min_max(pos2(u0, v0), pos2(u1, v1)),
        Color32::WHITE,
    );
    p.rect_stroke(
        rect,
        Rounding::same(radius),
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 36)),
    );
    clip_rounded_corners(p, rect, radius, bg);
}

fn draw_app_letter_icon(p: &Painter, rect: Rect, name: &str) {
    let palette = [
        (accent(), alpha(accent(), 34)),
        (Color32::from_rgb(96, 165, 250), Color32::from_rgba_unmultiplied(96, 165, 250, 34)),
        (Color32::from_rgb(251, 146, 60), Color32::from_rgba_unmultiplied(251, 146, 60, 34)),
        (Color32::from_rgb(167, 139, 250), Color32::from_rgba_unmultiplied(167, 139, 250, 34)),
    ];
    let hash = name.bytes().fold(0u32, |a, b| a.wrapping_add(b as u32));
    let (fg, bg) = palette[(hash as usize) % palette.len()];
    p.rect_filled(rect, Rounding::same(8.0), bg);
    let ch = name.chars().find(|c| c.is_alphanumeric()).unwrap_or('♪').to_uppercase().to_string();
    p.text(rect.center(), Align2::CENTER_CENTER, ch, FontId::proportional(font_size(13.0)), fg);
}

fn draw_album_placeholder(p: &Painter, rect: Rect) {
    let steps = 28;
    for i in 0..steps {
        let t = i as f32 / (steps - 1) as f32;
        let col = lerp_color(Color32::from_rgb(251, 146, 60), Color32::from_rgb(139, 92, 246), t);
        let x0 = rect.left() + rect.width() * i as f32 / steps as f32;
        let x1 = rect.left() + rect.width() * (i + 1) as f32 / steps as f32 + 0.5;
        p.rect_filled(
            Rect::from_min_max(pos2(x0, rect.top()), pos2(x1, rect.bottom())),
            Rounding::ZERO,
            col,
        );
    }
    let c = rect.center();
    p.circle_stroke(
        c,
        rect.width() * 0.30,
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 70)),
    );
    p.circle_filled(c, rect.width() * 0.11, Color32::from_rgba_unmultiplied(255, 255, 255, 110));
    p.rect_stroke(
        rect,
        Rounding::same(8.0),
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 36)),
    );
    // 用卡片底色遮出圆角（与卡片背景一致）
    clip_rounded_corners(p, rect, 8.0, card_fill());
}

/// 用背景色多边形覆盖四角，模拟圆角裁剪
fn clip_rounded_corners(p: &Painter, rect: Rect, radius: f32, bg: Color32) {
    let r = radius.min(rect.width() / 2.0).min(rect.height() / 2.0);
    let steps = 6;
    let corners = [
        (rect.left_top(), 180.0f32, 270.0f32),  // 左上
        (rect.right_top(), 270.0, 360.0),        // 右上
        (rect.right_bottom(), 0.0, 90.0),        // 右下
        (rect.left_bottom(), 90.0, 180.0),       // 左下
    ];
    for (corner, a0, a1) in corners {
        let cx = if corner.x == rect.left() { rect.left() + r } else { rect.right() - r };
        let cy = if corner.y == rect.top() { rect.top() + r } else { rect.bottom() - r };
        let mut pts = vec![corner];
        for i in 0..=steps {
            let a = (a0 + (a1 - a0) * i as f32 / steps as f32).to_radians();
            pts.push(pos2(cx + r * a.cos(), cy + r * a.sin()));
        }
        p.add(Shape::convex_polygon(pts, bg, Stroke::NONE));
    }
}

fn progress_bar(ui: &mut Ui, width: f32, frac: f32, threshold_frac: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 22.0), Sense::hover());
    let p = ui.painter();
    let bar = Rect::from_min_max(
        pos2(rect.left(), rect.center().y - 3.0),
        pos2(rect.right(), rect.center().y + 3.0),
    );
    p.rect_filled(bar, Rounding::same(3.0), card2_fill());
    let fill_w = bar.width() * frac.clamp(0.0, 1.0);
    if fill_w > 1.0 {
        p.rect_filled(
            Rect::from_min_size(bar.min, vec2(fill_w, bar.height())),
            Rounding::same(3.0),
            color,
        );
    }
    if threshold_frac > 0.0 && threshold_frac < 1.0 {
        let x = bar.left() + bar.width() * threshold_frac;
        p.line_segment(
            [pos2(x, bar.top() - 3.0), pos2(x, bar.bottom() + 3.0)],
            Stroke::new(1.5_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 190)),
        );
        p.text(
            pos2(x, bar.bottom() + 4.0),
            Align2::CENTER_TOP,
            "门槛",
            FontId::proportional(font_size(10.0)),
            MUTED,
        );
    }
}

fn trend_chart(ui: &mut Ui, daily: &[DayBar], width: f32, height: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let p = ui.painter();
    if daily.is_empty() {
        return;
    }
    let max = daily.iter().map(|d| d.ms).max().unwrap_or(0).max(1);
    let plot = Rect::from_min_max(
        pos2(rect.left(), rect.top() + 18.0),
        pos2(rect.right(), rect.bottom() - 22.0),
    );
    for i in 0..=3 {
        let y = plot.top() + plot.height() * i as f32 / 3.0;
        p.line_segment(
            [pos2(plot.left(), y), pos2(plot.right(), y)],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 10)),
        );
    }
    let n = daily.len().max(1);
    let slot = plot.width() / n as f32;
    let bar_w = (slot * 0.32).clamp(10.0, 36.0);
    let mut points: Vec<Pos2> = Vec::new();
    for (i, d) in daily.iter().enumerate() {
        let cx = plot.left() + slot * (i as f32 + 0.5);
        let h = (d.ms as f32 / max as f32) * (plot.height() - 18.0);
        let top = plot.bottom() - h;
        let is_last = i == daily.len() - 1;
        let col = if is_last {
            accent()
        } else {
            alpha(accent(), 105)
        };
        p.rect_filled(
            Rect::from_min_max(pos2(cx - bar_w / 2.0, top), pos2(cx + bar_w / 2.0, plot.bottom())),
            Rounding::same(5.0),
            col,
        );
        p.text(
            pos2(cx, rect.bottom() - 8.0),
            Align2::CENTER_CENTER,
            &d.label,
            FontId::proportional(font_size(10.5)),
            MUTED,
        );
        points.push(pos2(cx, top));
        if d.ms > 0 && (is_last || d.ms == max) {
            p.text(
                pos2(cx, top - 3.0),
                Align2::CENTER_BOTTOM,
                util::fmt_ms(d.ms),
                FontId::proportional(font_size(10.5)),
                TEXT,
            );
        }
    }
    if points.len() > 1 {
        p.add(Shape::line(
            points,
            Stroke::new(1.5_f32, alpha(accent(), 150)),
        ));
    }
}

#[derive(Clone, Copy)]
struct TableCols {
    show_wide: bool,
    w_time: f32,
    w_track: f32,
    w_album: f32,
    w_src: f32,
    w_dur: f32,
    w_state: f32,
}

fn table_cols(ui: &Ui, wide: bool) -> TableCols {
    let avail = ui.available_width();
    let spacing = ui.spacing().item_spacing.x;
    let usable = (avail - spacing * 5.0).max(300.0);
    let show_wide = wide && usable >= 860.0;
    if show_wide {
        let time = 160.0;
        let src = 150.0;
        let dur = 110.0;
        let state = 72.0;
        let rest = (usable - time - src - dur - state).max(240.0);
        let track = rest * 0.54;
        let album = rest - track;
        TableCols {
            show_wide,
            w_time: time,
            w_track: track,
            w_album: album,
            w_src: src,
            w_dur: dur,
            w_state: state,
        }
    } else {
        let time = 82.0;
        let src = 100.0;
        let dur = 90.0;
        let state = 68.0;
        let track = (usable - time - src - dur - state).max(120.0);
        TableCols {
            show_wide,
            w_time: time,
            w_track: track,
            w_album: 0.0,
            w_src: src,
            w_dur: dur,
            w_state: state,
        }
    }
}

fn recent_table_header(ui: &mut Ui, cols: &TableCols) {
    ui.horizontal(|ui| {
        cell(ui, cols.w_time, "时间", 11.0, MUTED, false);
        cell(ui, cols.w_track, "曲目", 11.0, MUTED, false);
        if cols.show_wide {
            cell(ui, cols.w_album, "专辑", 11.0, MUTED, false);
        }
        cell(ui, cols.w_src, "来源", 11.0, MUTED, false);
        cell(ui, cols.w_dur, "收听/门槛", 11.0, MUTED, false);
        right_cell(ui, cols.w_state, "状态", 11.0, MUTED);
    });
}

fn recent_table_rows(ui: &mut Ui, rows: &[RecentPlay], cols: &TableCols) {
    if rows.is_empty() {
        ui.label(RichText::new("暂无播放记录").size(font_size(12.5)).color(MUTED));
        return;
    }
    for r in rows {
        ui.horizontal(|ui| {
            let time = util::fmt_ts_local(r.started_at);
            let short_time = time.chars().skip(11).collect::<String>(); // HH:MM:SS
            let t = if cols.show_wide { time.clone() } else { short_time };
            cell(ui, cols.w_time, &t, 11.5, MUTED, false);
            let track = format!("{} - {}", r.artist, r.title);
            cell(ui, cols.w_track, &track, 12.5, TEXT, false);
            if cols.show_wide {
                cell(
                    ui,
                    cols.w_album,
                    if r.album.is_empty() { "-" } else { &r.album },
                    11.5,
                    MUTED,
                    false,
                );
            }
            let src = short_app(&r.app_name);
            cell(ui, cols.w_src, &src, 11.5, MUTED, false);
            let dur = format!("{}/{}", util::fmt_ms(r.listened_ms), util::fmt_ms(r.threshold_ms));
            cell(ui, cols.w_dur, &dur, 11.5, MUTED, false);
            let state = r.status_label();
            let col = match state {
                "已完成" | "已上报" => accent(),
                "跳过" | "未达标" => AMBER,
                "进行中" => BLUE,
                _ => MUTED,
            };
            ui.allocate_ui_with_layout(
                vec2(cols.w_state, 24.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    badge(
                        ui,
                        state,
                        col,
                        Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 26),
                    );
                },
            );
        });
        ui.add_space(7.0);
    }
}

/// 总览页内嵌的简洁表格（表头 + 行一起渲染）；播放记录页使用固定表头 + 独立滚动区域。
fn recent_table(ui: &mut Ui, rows: &[RecentPlay], wide: bool) {
    let cols = table_cols(ui, wide);
    recent_table_header(ui, &cols);
    ui.add_space(4.0);
    let _ = ui.separator();
    ui.add_space(4.0);
    recent_table_rows(ui, rows, &cols);
}

/// 把过长的 AUMID 风格应用名缩短为易读形式
fn short_app(name: &str) -> String {
    let n = name.strip_suffix(".windows").unwrap_or(name);
    let parts: Vec<&str> = n.split('.').collect();
    if parts.len() >= 3 && matches!(parts[0], "com" | "cn" | "org" | "io" | "net") {
        parts[1..].join(".")
    } else {
        n.to_string()
    }
}

fn right_cell(ui: &mut Ui, width: f32, text: &str, size: f32, color: Color32) {
    ui.allocate_ui_with_layout(vec2(width, 24.0), Layout::right_to_left(Align::Center), |ui| {
        ui.set_min_width(width);
        ui.set_max_width(width);
        ui.add(Label::new(RichText::new(text).size(font_size(size)).color(color)).truncate());
    });
}

fn fmt_hours_minutes(ms: i64) -> String {
    let total_min = ms.max(0) / 60_000;
    let h = total_min / 60;
    let m = total_min % 60;
    if h > 0 {
        format!("{h} 小时 {m} 分")
    } else {
        format!("{m} 分钟")
    }
}

fn group_thousands(n: i64) -> String {
    let s = n.abs().to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

fn mask_token(t: &str) -> String {
    let chars: Vec<char> = t.chars().collect();
    if chars.len() <= 8 {
        format!("{}****", chars.first().copied().unwrap_or('*'))
    } else {
        let head: String = chars[..4].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}••••{tail}")
    }
}

fn range_label(r: &str) -> &'static str {
    match r {
        "week" | "this_week" => "本周",
        "month" | "this_month" => "本月",
        "year" | "this_year" => "今年",
        "all_time" => "全部",
        "day" => "今日",
        _ => "自定义",
    }
}

/// 生成磨砂亚克力背景纹理（Windows 11 Acrylic 风格）：
/// 读取当前桌面壁纸并大幅缩小/模糊，叠加细颗粒磨砂噪声；透明模式下铺在窗口底层，
/// 侧栏与内容区共用同一份背景，卡片再以半透明磨砂表面叠加其上。
/// 读取失败时使用冷灰蓝柔和渐变兜底。
fn build_acrylic_texture(ctx: &egui::Context) -> egui::TextureHandle {
    let (w, h) = (384usize, 240usize);
    let mut rgba = wallpaper_small(w, h).unwrap_or_else(|| {
        // 柔和冷灰蓝渐变 + 低饱和色晕，避免纯黑背景显得生硬
        let mut data = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let u = x as f32 / (w - 1) as f32;
                let v = y as f32 / (h - 1) as f32;
                let mut r = 22.0 + 20.0 * u + 6.0 * v;
                let mut g = 27.0 + 22.0 * u + 9.0 * v;
                let mut b = 38.0 + 32.0 * u + 14.0 * v;
                let blob = |cx: f32, cy: f32, sx: f32, sy: f32| -> f32 {
                    let dx = (u - cx) / sx;
                    let dy = (v - cy) / sy;
                    (-(dx * dx + dy * dy)).exp()
                };
                let b1 = blob(0.22, 0.30, 0.34, 0.42);
                let b2 = blob(0.80, 0.72, 0.42, 0.50);
                r += b1 * 16.0 + b2 * 26.0;
                g += b1 * 22.0 + b2 * 18.0;
                b += b1 * 36.0 + b2 * 34.0;
                let i = (y * w + x) * 4;
                data[i] = r.clamp(0.0, 255.0) as u8;
                data[i + 1] = g.clamp(0.0, 255.0) as u8;
                data[i + 2] = b.clamp(0.0, 255.0) as u8;
                data[i + 3] = 255;
            }
        }
        data
    });
    box_blur_rgba(&mut rgba, w, h, 7, 2);
    add_frost_noise(&mut rgba);
    let image = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
    ctx.load_texture("acrylic_wallpaper", image, egui::TextureOptions::LINEAR)
}

/// 亚克力材质的细颗粒磨砂噪声：对每个像素叠加确定性的低幅度亮度扰动。
fn add_frost_noise(data: &mut [u8]) {
    let mut seed = 0x9E37_79B9u32;
    for px in data.chunks_exact_mut(4) {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let n = ((seed >> 24) as i32 - 128) / 28; // 约 -4..+4 的细颗粒扰动
        for c in 0..3 {
            px[c] = (px[c] as i32 + n).clamp(0, 255) as u8;
        }
        px[3] = 255;
    }
}

fn wallpaper_small(w: usize, h: usize) -> Option<Vec<u8>> {
    #[cfg(target_os = "windows")]
    let path: String = {
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let key = hkcu.open_subkey("Control Panel\\Desktop").ok()?;
        key.get_value("WallPaper").ok()?
    };
    #[cfg(not(target_os = "windows"))]
    let path: String = String::new();
    if path.trim().is_empty() || !std::path::Path::new(&path).exists() {
        return None;
    }
    let img = image::open(&path).ok()?.to_rgba8();
    let small = image::imageops::resize(
        &img,
        w as u32,
        h as u32,
        image::imageops::FilterType::Triangle,
    );
    Some(small.into_raw())
}

fn box_blur_rgba(data: &mut [u8], w: usize, h: usize, radius: usize, passes: usize) {
    let mut tmp = vec![0u8; data.len()];
    for _ in 0..passes {
        // 横向
        for y in 0..h {
            for x in 0..w {
                let (mut sr, mut sg, mut sb) = (0u32, 0u32, 0u32);
                let mut n = 0u32;
                let x0 = x.saturating_sub(radius);
                let x1 = (x + radius).min(w - 1);
                for xx in x0..=x1 {
                    let i = (y * w + xx) * 4;
                    sr += data[i] as u32;
                    sg += data[i + 1] as u32;
                    sb += data[i + 2] as u32;
                    n += 1;
                }
                let i = (y * w + x) * 4;
                tmp[i] = (sr / n) as u8;
                tmp[i + 1] = (sg / n) as u8;
                tmp[i + 2] = (sb / n) as u8;
                tmp[i + 3] = 255;
            }
        }
        // 纵向
        for y in 0..h {
            let y0 = y.saturating_sub(radius);
            let y1 = (y + radius).min(h - 1);
            for x in 0..w {
                let (mut sr, mut sg, mut sb) = (0u32, 0u32, 0u32);
                let mut n = 0u32;
                for yy in y0..=y1 {
                    let i = (yy * w + x) * 4;
                    sr += tmp[i] as u32;
                    sg += tmp[i + 1] as u32;
                    sb += tmp[i + 2] as u32;
                    n += 1;
                }
                let i = (y * w + x) * 4;
                data[i] = (sr / n) as u8;
                data[i + 1] = (sg / n) as u8;
                data[i + 2] = (sb / n) as u8;
                data[i + 3] = 255;
            }
        }
    }
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    // WinUI 3 字体栈：拉丁字符优先 Segoe UI Variable（Windows 11 系统字体），中文回退微软雅黑 UI
    let mut latin_name: Option<String> = None;
    for path in [
        "C:\\Windows\\Fonts\\SegUIVar.ttf",
        "C:\\Windows\\Fonts\\segoeui.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("winui_latin".to_owned(), FontData::from_owned(bytes));
            latin_name = Some("winui_latin".to_owned());
            break;
        }
    }
    let mut cjk_name: Option<String> = None;
    for path in [
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\msyh.ttf",
        "C:\\Windows\\Fonts\\Deng.ttf",
        "C:\\Windows\\Fonts\\simhei.ttf",
        "C:\\Windows\\Fonts\\simsun.ttc",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts.font_data.insert("cjk".to_owned(), FontData::from_owned(bytes));
            cjk_name = Some("cjk".to_owned());
            break;
        }
    }
    if let Some(fam) = fonts.families.get_mut(&FontFamily::Proportional) {
        if let Some(cjk) = &cjk_name {
            fam.insert(0, cjk.clone());
        }
        if let Some(latin) = &latin_name {
            fam.insert(0, latin.clone());
        }
    }
    if let Some(fam) = fonts.families.get_mut(&FontFamily::Monospace) {
        if let Some(cjk) = &cjk_name {
            fam.push(cjk.clone());
        }
    }
    ctx.set_fonts(fonts);
}

fn install_visuals(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = background();
    v.window_fill = card_fill();
    v.extreme_bg_color = Color32::from_rgb(24, 28, 35);
    v.faint_bg_color = Color32::from_rgb(36, 41, 50);
    v.override_text_color = Some(TEXT);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, border_soft());
    v.widgets.noninteractive.rounding = Rounding::same(4.0);
    for w in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.rounding = Rounding::same(4.0);
        w.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(76, 83, 98));
    }
    v.widgets.inactive.bg_fill = Color32::from_rgb(49, 54, 65);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(49, 54, 65);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    v.widgets.hovered.bg_fill = Color32::from_rgb(60, 67, 80);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(60, 67, 80);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(92, 100, 116));
    v.widgets.active.bg_fill = Color32::from_rgb(68, 76, 91);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(68, 76, 91);
    v.selection.bg_fill = alpha(accent(), 70);
    v.selection.stroke = Stroke::new(1.0_f32, accent());
    ctx.set_visuals(v);
    // 同步放大 egui 默认控件文字样式（按钮、输入框、滑块等未单独指定字号的部分）
    ctx.style_mut(|style| {
        style.text_styles.insert(TextStyle::Body, FontId::proportional(font_size(13.5)));
        style.text_styles.insert(TextStyle::Button, FontId::proportional(font_size(13.0)));
        style.text_styles.insert(TextStyle::Small, FontId::proportional(font_size(11.0)));
        style.text_styles.insert(TextStyle::Monospace, FontId::monospace(font_size(12.5)));
        style.text_styles.insert(TextStyle::Heading, FontId::proportional(font_size(20.0)));
        style.spacing.interact_size.y = 24.0;
        style.spacing.button_padding = vec2(10.0, 5.0);
    });
}

fn apply_accent_visuals(ctx: &egui::Context) {
    let a = accent();
    ctx.style_mut(|style| {
        style.visuals.selection.bg_fill = alpha(a, 70);
        style.visuals.selection.stroke = Stroke::new(1.0_f32, a);
        style.visuals.hyperlink_color = a;
        style.visuals.panel_fill = background();
        style.visuals.window_fill = card_fill();
        style.visuals.faint_bg_color = if transparency_on() {
            Color32::from_rgba_unmultiplied(85, 93, 110, 110)
        } else {
            Color32::from_rgb(36, 41, 50)
        };
    });
}

fn pos2(x: f32, y: f32) -> Pos2 {
    Pos2::new(x, y)
}

fn vec2(x: f32, y: f32) -> Vec2 {
    Vec2::new(x, y)
}

/// 托盘事件监听线程：窗口隐藏到托盘后不再依赖 egui 重绘循环，
/// 通过 Win32 API 直接恢复窗口或请求退出。
fn spawn_tray_listener(exit_requested: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new()
        .name("tray-listener".into())
        .spawn(move || {
            let mut hwnd: Option<usize> = None;
            loop {
                if hwnd.is_none() {
                    hwnd = find_main_window_ptr();
                }
                while let Ok(event) = tray_icon::menu::MenuEvent::receiver().try_recv() {
                    match event.id.0.as_str() {
                        "show" => {
                            if hwnd.is_none() {
                                hwnd = find_main_window_ptr();
                            }
                            if let Some(h) = hwnd {
                                show_main_window_native(h);
                            }
                        }
                        "quit" => {
                            exit_requested.store(true, Ordering::SeqCst);
                            if hwnd.is_none() {
                                hwnd = find_main_window_ptr();
                            }
                            if let Some(h) = hwnd {
                                request_app_exit_native(h);
                            }
                        }
                        _ => {}
                    }
                }
                while let Ok(event) = tray_icon::TrayIconEvent::receiver().try_recv() {
                    use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};
                    match event {
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        }
                        | TrayIconEvent::DoubleClick {
                            button: MouseButton::Left,
                            ..
                        } => {
                            if hwnd.is_none() {
                                hwnd = find_main_window_ptr();
                            }
                            if let Some(h) = hwnd {
                                show_main_window_native(h);
                            }
                        }
                        _ => {}
                    }
                }
                std::thread::sleep(Duration::from_millis(40));
            }
        });
}

/// 按当前进程与窗口标题查找主窗口句柄（以 usize 形式跨线程保存）
fn find_main_window_ptr() -> Option<usize> {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, GetWindowThreadProcessId,
    };

    struct Search {
        pid: u32,
        found: Option<usize>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let search = &mut *(lparam.0 as *mut Search);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == search.pid {
            let mut buf = [0u16; 128];
            let len = GetWindowTextW(hwnd, &mut buf);
            if len > 0 {
                let title = String::from_utf16_lossy(&buf[..len as usize]);
                if title.contains("听歌统计") {
                    search.found = Some(hwnd.0 as usize);
                    return BOOL(0);
                }
            }
        }
        BOOL(1)
    }

    let mut search = Search {
        pid: std::process::id(),
        found: None,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut search as *mut _ as isize));
    }
    search.found
}

fn show_main_window_native(hwnd_ptr: usize) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{InvalidateRect, UpdateWindow};
    use windows::Win32::UI::WindowsAndMessaging::{
        IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
    };

    let hwnd = HWND(hwnd_ptr as *mut std::ffi::c_void);
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let _ = InvalidateRect(Some(hwnd), None, true);
        let _ = UpdateWindow(hwnd);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn request_app_exit_native(hwnd_ptr: usize) {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        IsWindowVisible, PostMessageW, SetWindowPos, ShowWindow, SWP_NOACTIVATE, SWP_NOSIZE,
        SWP_NOZORDER, SW_SHOWNOACTIVATE, WM_CLOSE,
    };

    let hwnd = HWND(hwnd_ptr as *mut std::ffi::c_void);
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            // 隐藏窗口不会收到重绘事件；先移到屏幕外并显示，让 egui 处理关闭事件并正常退出
            let _ = SetWindowPos(
                hwnd,
                None,
                -32000,
                -32000,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

/// 创建系统托盘图标与右键菜单
fn build_tray_icon() -> anyhow::Result<tray_icon::TrayIcon> {
    let app_icon = build_app_icon();
    let icon = tray_icon::Icon::from_rgba(app_icon.rgba, app_icon.width, app_icon.height)
        .map_err(|e| anyhow::anyhow!("图标数据无效: {e}"))?;
    let menu = tray_icon::menu::Menu::new();
    let show_item = tray_icon::menu::MenuItem::with_id("show", "显示主窗口", true, None);
    let quit_item = tray_icon::menu::MenuItem::with_id("quit", "退出", true, None);
    menu.append_items(&[&show_item, &quit_item])?;
    let tray = tray_icon::TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("听歌统计 · ListenBrainz SMTC")
        .with_icon(icon)
        .with_menu_on_left_click(false)
        .build()?;
    Ok(tray)
}

/// 程序化生成 64×64 窗口图标：黑底圆角方形 + 青蓝紫渐变音柱与音符
fn build_app_icon() -> egui::IconData {
    let size = 64u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let mut set = |x: i32, y: i32, c: Color32, a: f32| {
        if x < 0 || y < 0 || x >= size as i32 || y >= size as i32 {
            return;
        }
        let idx = ((y as u32 * size + x as u32) * 4) as usize;
        let old_a = rgba[idx + 3] as f32 / 255.0;
        let new_a = a + old_a * (1.0 - a);
        if new_a <= 0.0 {
            return;
        }
        let blend = |nc: u8, oc: u8| -> u8 {
            (((nc as f32) * a + (oc as f32) * old_a * (1.0 - a)) / new_a).round() as u8
        };
        rgba[idx] = blend(c.r(), rgba[idx]);
        rgba[idx + 1] = blend(c.g(), rgba[idx + 1]);
        rgba[idx + 2] = blend(c.b(), rgba[idx + 2]);
        rgba[idx + 3] = (new_a * 255.0).round() as u8;
    };

    let cyan = Color32::from_rgb(34, 211, 238);
    let blue = Color32::from_rgb(59, 130, 246);
    let purple = Color32::from_rgb(168, 85, 247);

    for y in 0..size as i32 {
        for x in 0..size as i32 {
            // 圆角方形蒙版（半径 14）
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let r = 14.0f32;
            let dx = ((fx - r).max(0.0)).powi(2) + ((fx - (size as f32 - r)).max(0.0)).powi(2);
            let dy = ((fy - r).max(0.0)).powi(2) + ((fy - (size as f32 - r)).max(0.0)).powi(2);
            let inside = if (fx < r || fx > size as f32 - r) && (fy < r || fy > size as f32 - r) {
                dx + dy <= r * r
            } else {
                true
            };
            if inside {
                // 背景近黑
                set(x, y, Color32::from_rgb(8, 9, 12), 1.0);
            }
        }
    }

    // 圆角矩形状绘制辅助
    let mut rounded_rect = |x0: f32, y0: f32, w: f32, h: f32, rad: f32, col: Color32| {
        for y in 0..size as i32 {
            for x in 0..size as i32 {
                let fx = x as f32 + 0.5;
                let fy = y as f32 + 0.5;
                if fx < x0 || fx > x0 + w || fy < y0 || fy > y0 + h {
                    continue;
                }
                let cx = fx.clamp(x0 + rad, x0 + w - rad);
                let cy = fy.clamp(y0 + rad, y0 + h - rad);
                if (fx - cx).powi(2) + (fy - cy).powi(2) <= rad * rad + 0.5 {
                    set(x, y, col, 1.0);
                }
            }
        }
    };

    // 两根音柱
    rounded_rect(18.0, 34.0, 7.0, 16.0, 3.0, cyan);
    rounded_rect(28.0, 24.0, 7.0, 26.0, 3.0, blue);

    // 音符头
    for y in 0..size as i32 {
        for x in 0..size as i32 {
            let dx = x as f32 + 0.5 - 43.0;
            let dy = y as f32 + 0.5 - 45.0;
            if dx * dx + dy * dy <= 7.2 * 7.2 {
                set(x, y, purple, 1.0);
            }
        }
    }
    // 音符竖杆（紫→蓝渐变）
    for y in 0..size as i32 {
        for x in 0..size as i32 {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            if fx >= 45.0 && fx <= 50.0 && fy >= 16.0 && fy <= 45.0 {
                let t = ((fy - 16.0) / 29.0).clamp(0.0, 1.0);
                set(x, y, lerp_color(blue, purple, t), 1.0);
            }
        }
    }
    // 音符旗
    for y in 0..size as i32 {
        for x in 0..size as i32 {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let dx = fx - 48.0;
            let dy = fy - 19.0;
            if dx >= 0.0 && dx <= 11.0 && dy >= -4.0 && dy <= 6.0 {
                let curve = 19.0 - (dx * 0.20) + (dy * 0.25);
                if (fy - curve).abs() <= 2.6 {
                    set(x, y, blue, 1.0);
                }
            }
        }
    }

    egui::IconData {
        rgba,
        width: size,
        height: size,
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bottom_up_frame_measures_height_above_status() {
        let rects = Arc::new(std::sync::Mutex::new((Rect::NOTHING, Rect::NOTHING)));
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 600.0)));
        let r2 = rects.clone();
        let _ = ctx.run(input, |ctx| {
            egui::SidePanel::left("t").exact_width(228.0).show(ctx, |ui| {
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    let (s, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
                    ui.add_space(6.0);
                    let resp = egui::Frame::none().inner_margin(Margin::same(10.0)).show(ui, |ui| {
                        ui.set_width(184.0);
                        ui.label(RichText::new("标题").size(font_size(12.5)));
                        ui.label(RichText::new("艺人").size(font_size(10.5)));
                        ui.label(RichText::new("正在播放").size(font_size(9.5)));
                        let _ = ui.allocate_exact_size(vec2(100.0, 3.0), Sense::hover());
                    });
                    *r2.lock().unwrap() = (s, resp.response.rect);
                });
            });
        });
        let (status, card) = *rects.lock().unwrap();
        assert!(card.bottom() <= status.top() + 0.5, "card bottom {} overlaps status top {}", card.bottom(), status.top());
        assert!(card.bottom() > status.top() - 20.0, "unexpected gap");
    }

    #[test]
    fn msyh_font_loads_and_lays_out() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0)));
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.label(RichText::new("听歌统计 ListenBrainz").size(font_size(28.0)));
            });
        });
    }
}
