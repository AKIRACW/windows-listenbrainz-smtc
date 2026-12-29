//! Windows SMTC（GlobalSystemMediaTransportControls）监听层。
//!
//! 线程模型：在 STA 线程上初始化 COM/WinRT，主循环持续 `pump_messages()` 派发
//! 事件回调，并每 250ms 调用 `poll()` 轮询 `GetSessions()` 中的全部会话。
//! 每个会话注册 `MediaPropertiesChanged` 仅用于置脏标记（回调里不做任何 WinRT 调用），
//! 元数据获取用轮询等待 + 消息泵实现，避免在 STA 上同步阻塞导致死锁。

use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::ApplicationModel::AppInfo;
use windows::core::{HSTRING, PWSTR};
use windows::Foundation::{AsyncStatus, IAsyncOperation, Size, TypedEventHandler};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as SessionManager,
    MediaPropertiesChangedEventArgs,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as RawStatus,
};
use windows::Storage::Streams::{DataReader, IRandomAccessStreamWithContentType};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Graphics::Gdi::{
    BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, ReleaseDC, HGDIOBJ,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::ProcessStatus::EnumProcesses;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, DispatchMessageW, GetIconInfo, PeekMessageW, PrivateExtractIconsW, TranslateMessage,
    HICON, ICONINFO, MSG, PM_REMOVE,
};

/// 派发当前线程（STA）的消息队列，WinRT 事件回调经由它被调用。
pub fn pump_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

pub fn init_apartment() -> Result<()> {
    // 已初始化过其他模式时会返回 RPC_E_CHANGED_MODE；此处忽略，后续 WinRT 调用自行报错。
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    Ok(())
}

/// 轮询等待 IAsyncOperation 完成，期间持续泵消息，避免 STA 死锁。
fn wait_op<T: windows::core::RuntimeType + 'static>(op: &IAsyncOperation<T>) -> Result<T> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        pump_messages();
        let status = op.Status()?;
        if status == AsyncStatus::Completed {
            return Ok(op.GetResults()?);
        }
        if status == AsyncStatus::Canceled {
            bail!("WinRT 异步操作被取消");
        }
        if status == AsyncStatus::Error {
            let hr = op.ErrorCode()?;
            bail!("WinRT 异步操作失败: HRESULT 0x{:08X}", hr.0 as u32);
        }
        if Instant::now() >= deadline {
            bail!("WinRT 异步操作超时");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackStatus {
    Closed,
    Opened,
    Changing,
    Stopped,
    Playing,
    Paused,
    Other(i32),
}

impl PlaybackStatus {
    fn from_raw(s: RawStatus) -> Self {
        match s {
            RawStatus::Closed => Self::Closed,
            RawStatus::Opened => Self::Opened,
            RawStatus::Changing => Self::Changing,
            RawStatus::Stopped => Self::Stopped,
            RawStatus::Playing => Self::Playing,
            RawStatus::Paused => Self::Paused,
            other => Self::Other(other.0),
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Closed => "Closed",
            Self::Opened => "Opened",
            Self::Changing => "Changing",
            Self::Stopped => "Stopped",
            Self::Playing => "Playing",
            Self::Paused => "Paused",
            Self::Other(_) => "Unknown",
        }
    }
}

/// 解码后的 RGBA 位图（专辑封面或应用图标），供 GUI 创建纹理使用。
#[derive(Clone, Debug)]
pub struct ImageData {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<Vec<u8>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackMeta {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub genres: Vec<String>,
}

impl TrackMeta {
    /// 仅标题+艺人齐全才视为有效音乐元数据（用户要求：无元数据的会话不统计）
    pub fn is_valid(&self) -> bool {
        !self.title.trim().is_empty() && !self.artist.trim().is_empty()
    }

    /// 用于判断是否切歌的稳定键
    pub fn key(&self) -> String {
        format!(
            "{}\u{1f}{}\u{1f}{}",
            self.title.trim(),
            self.artist.trim(),
            self.album.trim()
        )
    }
}

/// 一次轮询得到的单个会话快照
#[derive(Clone, Debug)]
pub struct SessionSnapshot {
    /// 会话逻辑键（默认等于 App ID/AUMID；同 AUMID 多会话时追加 #2、#3）
    pub key: String,
    pub app_id: String,
    pub app_name: String,
    pub status: PlaybackStatus,
    /// 当前进度（毫秒），未知为 0
    pub position_ms: i64,
    /// 曲目总时长（毫秒），未知为 0
    pub duration_ms: i64,
    pub meta: Option<TrackMeta>,
    /// 当前曲目专辑封面（SMTC 缩略图，未知为 None）
    pub cover: Option<ImageData>,
    /// 会话对应应用图标（未知为 None）
    pub app_icon: Option<ImageData>,
}

struct Entry {
    session: Session,
    key: String,
    app_id: String,
    app_name: String,
    token: i64,
    dirty: Arc<AtomicBool>,
    meta: Option<TrackMeta>,
    last_fetch: Option<Instant>,
    cover: Option<ImageData>,
    cover_key: Option<String>,
    last_cover_try: Option<Instant>,
    app_icon: Option<ImageData>,
    icon_attempts: u8,
    last_icon_try: Option<Instant>,
}

pub struct SmtcMonitor {
    manager: SessionManager,
    entries: HashMap<String, Entry>,
}

impl SmtcMonitor {
    pub fn new() -> Result<Self> {
        init_apartment()?;
        let op = SessionManager::RequestAsync()?;
        let manager = wait_op(&op)?;
        Ok(Self {
            manager,
            entries: HashMap::new(),
        })
    }

    /// 轮询所有 SMTC 会话：发现新会话（注册事件+读元数据）、清理消失会话、返回快照。
    pub fn poll(&mut self) -> Result<Vec<SessionSnapshot>> {
        let list = self.manager.GetSessions()?;
        let count = list.Size()?;
        let mut raw: Vec<Session> = Vec::with_capacity(count as usize);
        for i in 0..count {
            if let Ok(s) = list.GetAt(i) {
                raw.push(s);
            }
        }

        // 1) 发现新会话 / 计算唯一 key
        let mut present_keys: HashSet<String> = HashSet::new();
        let mut used: HashSet<String> = HashSet::new();
        for session in raw {
            let app_id = session
                .SourceAppUserModelId()
                .map(|h| h.to_string_lossy().trim().to_string())
                .unwrap_or_default();
            let base_key = if app_id.is_empty() || app_id == "-" {
                "unknown".to_string()
            } else {
                app_id.clone()
            };
            let mut key = base_key.clone();
            let mut n = 2;
            while used.contains(&key) {
                key = format!("{base_key}#{n}");
                n += 1;
            }
            used.insert(key.clone());
            present_keys.insert(key.clone());

            if let Some(entry) = self.entries.get_mut(&key) {
                // 刷新底层会话对象（同一 key 的会话重新打开场景）
                entry.session = session;
            } else {
                let app_name = resolve_app_display_name(&app_id)
                    .unwrap_or_else(|| "未知应用".to_string());
                let dirty = Arc::new(AtomicBool::new(true));
                let flag = dirty.clone();
                let handler = TypedEventHandler::<Session, MediaPropertiesChangedEventArgs>::new(
                    move |_sender, _args| {
                    flag.store(true, Ordering::Release);
                    Ok(())
                });
                let token = session.MediaPropertiesChanged(&handler).unwrap_or(0);
                let app_icon = fetch_app_icon(&app_id);
                self.entries.insert(
                    key.clone(),
                    Entry {
                        session,
                        key: key.clone(),
                        app_id: app_id.clone(),
                        app_name,
                        token,
                        dirty,
                        meta: None,
                        last_fetch: None,
                        cover: None,
                        cover_key: None,
                        last_cover_try: None,
                        app_icon,
                        icon_attempts: 1,
                        last_icon_try: Some(Instant::now()),
                    },
                );
            }
        }

        // 2) 清理已消失的会话（注销事件回调）
        let stale: Vec<String> = self
            .entries
            .keys()
            .filter(|k| !present_keys.contains(*k))
            .cloned()
            .collect();
        for k in stale {
            if let Some(e) = self.entries.remove(&k) {
                if e.token != 0 {
                    let _ = e.session.RemoveMediaPropertiesChanged(e.token);
                }
            }
        }

        // 3) 生成快照
        let now = Instant::now();
        let keys: Vec<String> = self.entries.keys().cloned().collect();
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            let entry = match self.entries.get_mut(&key) {
                Some(e) => e,
                None => continue,
            };

            let status = entry
                .session
                .GetPlaybackInfo()
                .ok()
                .and_then(|i| i.PlaybackStatus().ok())
                .map(PlaybackStatus::from_raw)
                .unwrap_or(PlaybackStatus::Other(-1));

            let (position_ms, duration_ms) = match entry.session.GetTimelineProperties() {
                Ok(t) => {
                    let pos = t.Position().map(|ts| ts.Duration / 10_000).unwrap_or(0);
                    let start = t.StartTime().map(|ts| ts.Duration).unwrap_or(0);
                    let end = t.EndTime().map(|ts| ts.Duration).unwrap_or(0);
                    let dur = if end > start { (end - start) / 10_000 } else { 0 };
                    (pos.max(0), dur.max(0))
                }
                Err(_) => (0, 0),
            };

            let dirty = entry.dirty.swap(false, Ordering::AcqRel);
            let st = status;
            let periodic = entry
                .last_fetch
                .map(|t| now.duration_since(t) >= Duration::from_secs(3))
                .unwrap_or(true);
            let should_fetch = entry.meta.is_none() || dirty || (st == PlaybackStatus::Playing && periodic);
            if should_fetch {
                entry.last_fetch = Some(now);
                if let Ok(meta) = fetch_meta(&entry.session) {
                    let changed = entry
                        .meta
                        .as_ref()
                        .map(|m| m.key())
                        .as_deref()
                        != Some(meta.key().as_str());
                    if changed {
                        entry.meta = Some(meta);
                        entry.cover = None;
                        entry.cover_key = None;
                        entry.last_cover_try = None;
                    }
                }
            }

            // 专辑封面：切歌后抓取；无封面时每 20 秒重试一次（有些播放器的封面晚于元数据就绪）
            if let Some(meta) = entry.meta.as_ref() {
                if meta.is_valid() {
                    let mkey = meta.key();
                    let need_cover = entry.cover.is_none()
                        && match (&entry.cover_key, entry.last_cover_try) {
                            (Some(k), Some(t)) => {
                                k != &mkey || now.duration_since(t) >= Duration::from_secs(20)
                            }
                            _ => true,
                        };
                    if need_cover {
                        entry.last_cover_try = Some(now);
                        entry.cover_key = Some(mkey);
                        if let Some(img) = fetch_cover(&entry.session) {
                            entry.cover = Some(img);
                        }
                    }
                } else {
                    entry.cover = None;
                    entry.cover_key = None;
                }
            } else {
                entry.cover = None;
                entry.cover_key = None;
            }

            // 应用图标：首次解析失败时最多再重试 2 次（例如播放器进程/窗口刚启动）
            if entry.app_icon.is_none() && entry.icon_attempts < 3 {
                let due = entry
                    .last_icon_try
                    .map(|t| now.duration_since(t) >= Duration::from_secs(5))
                    .unwrap_or(true);
                if due {
                    entry.icon_attempts += 1;
                    entry.last_icon_try = Some(now);
                    entry.app_icon = fetch_app_icon(&entry.app_id);
                }
            }

            out.push(SessionSnapshot {
                key: entry.key.clone(),
                app_id: entry.app_id.clone(),
                app_name: entry.app_name.clone(),
                status,
                position_ms,
                duration_ms,
                meta: entry.meta.clone(),
                cover: entry.cover.clone(),
                app_icon: entry.app_icon.clone(),
            });
        }
        Ok(out)
    }
}

fn fetch_meta(session: &Session) -> Result<TrackMeta> {
    let op = session.TryGetMediaPropertiesAsync()?;
    let props = wait_op(&op)?;
    let genres = props
        .Genres()
        .ok()
        .map(|g| {
            let n = g.Size().unwrap_or(0);
            (0..n)
                .filter_map(|i| g.GetAt(i).ok().map(|h| h.to_string_lossy().trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(TrackMeta {
        title: hstr_to_string(props.Title()),
        artist: hstr_to_string(props.Artist()),
        album: hstr_to_string(props.AlbumTitle()),
        album_artist: hstr_to_string(props.AlbumArtist()),
        genres,
    })
}

fn hstr_to_string(r: windows::core::Result<HSTRING>) -> String {
    r.map(|h| h.to_string_lossy().trim().to_string())
        .unwrap_or_default()
}

/// 解析 AUMID 对应的友好应用名；失败时退化为可执行文件名。
fn resolve_app_display_name(aumid: &str) -> Option<String> {
    if aumid.is_empty() || aumid == "-" {
        return None;
    }
    if let Ok(info) = AppInfo::GetFromAppUserModelId(&HSTRING::from(aumid)) {
        if let Ok(di) = info.DisplayInfo() {
            if let Ok(name) = di.DisplayName() {
                let s = name.to_string_lossy();
                let s = s.trim();
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
        }
    }
    let fname = aumid.rsplit(['\\', '/']).next().unwrap_or(aumid);
    let stem = fname
        .strip_suffix(".exe")
        .or_else(|| fname.strip_suffix(".EXE"))
        .unwrap_or(fname);
    if stem.is_empty() || stem == "-" {
        None
    } else {
        Some(stem.to_string())
    }
}

// ---------------- 专辑封面 / 应用图标 ----------------

fn read_async_stream(op: &IAsyncOperation<IRandomAccessStreamWithContentType>) -> Option<Vec<u8>> {
    let stream = wait_op(op).ok()?;
    let size = stream.Size().ok()?;
    if size == 0 || size > 32 * 1024 * 1024 {
        return None;
    }
    let input = stream.GetInputStreamAt(0).ok()?;
    let reader = DataReader::CreateDataReader(&input).ok()?;
    let load = reader.LoadAsync(size as u32).ok()?;
    let loaded = wait_op(&load).ok()?;
    let mut bytes = vec![0u8; loaded as usize];
    if loaded > 0 {
        reader.ReadBytes(&mut bytes).ok()?;
    }
    let _ = reader.Close();
    Some(bytes)
}

fn decode_image(bytes: &[u8], max_side: u32) -> Option<ImageData> {
    let img = image::load_from_memory(bytes).ok()?;
    let resized = if img.width() > max_side || img.height() > max_side {
        img.thumbnail(max_side, max_side)
    } else {
        img
    };
    let rgba = resized.to_rgba8();
    let (width, height) = rgba.dimensions();
    Some(ImageData {
        width,
        height,
        rgba: Arc::new(rgba.into_raw()),
    })
}

/// 从 SMTC 会话媒体属性读取专辑封面（缩略图），解码并缩放到最长边 320px。
fn fetch_cover(session: &Session) -> Option<ImageData> {
    let op = session.TryGetMediaPropertiesAsync().ok()?;
    let props = wait_op(&op).ok()?;
    let thumb = props.Thumbnail().ok()?;
    let stream_op = thumb.OpenReadAsync().ok()?;
    let bytes = read_async_stream(&stream_op)?;
    decode_image(&bytes, 320)
}

/// 解析会话应用图标：
/// 1. 打包应用（MSIX/AUMID）优先通过 `AppInfo::GetFromAppUserModelId` 获取官方 Logo；
/// 2. 非打包应用则按 AUMID 关键字匹配正在运行的进程，读取 exe 图标资源。
fn fetch_app_icon(app_id: &str) -> Option<ImageData> {
    if app_id.is_empty() || app_id == "-" {
        return None;
    }
    if let Ok(info) = AppInfo::GetFromAppUserModelId(&HSTRING::from(app_id)) {
        if let Ok(di) = info.DisplayInfo() {
            if let Ok(logo) = di.GetLogo(Size {
                Width: 64.0,
                Height: 64.0,
            }) {
                if let Ok(op) = logo.OpenReadAsync() {
                    if let Some(bytes) = read_async_stream(&op) {
                        if let Some(img) = decode_image(&bytes, 96) {
                            return Some(img);
                        }
                    }
                }
            }
        }
    }
    let exe = if Path::new(app_id).is_file() {
        PathBuf::from(app_id)
    } else {
        find_executable_for_aumid(app_id)?
    };
    extract_exe_icon(&exe)
}

fn aumid_tokens(aumid: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "com", "org", "net", "cn", "app", "windows", "win", "win32", "exe", "desktop",
        "client", "application",
    ];
    aumid
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() >= 3 && !STOP.contains(t))
        .map(|t| t.to_string())
        .collect()
}

fn list_process_ids() -> Vec<u32> {
    let mut pids = vec![0u32; 2048];
    let mut needed = 0u32;
    unsafe {
        if EnumProcesses(
            pids.as_mut_ptr(),
            (pids.len() * size_of::<u32>()) as u32,
            &mut needed,
        )
        .is_err()
        {
            return Vec::new();
        }
    }
    let count = (needed as usize / size_of::<u32>()).min(pids.len());
    pids.truncate(count);
    pids
}

fn process_image_path(pid: u32) -> Option<PathBuf> {
    use windows::Win32::System::Threading::PROCESS_NAME_WIN32;
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let res = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(handle);
        res.ok()?;
        if len == 0 {
            return None;
        }
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }
}

fn find_executable_for_aumid(aumid: &str) -> Option<PathBuf> {
    let tokens = aumid_tokens(aumid);
    if tokens.is_empty() {
        return None;
    }
    let joined: String = tokens.join("");
    let mut best: Option<(u32, PathBuf)> = None;
    for pid in list_process_ids() {
        let Some(path) = process_image_path(pid) else {
            continue;
        };
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let stem_norm: String = stem.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let path_lower = path.to_string_lossy().to_ascii_lowercase();
        let mut score = 0u32;
        for tok in &tokens {
            if stem_norm.contains(tok) {
                score += 3;
            } else if path_lower.contains(tok) {
                score += 1;
            }
        }
        if score == 0 {
            continue;
        }
        if !joined.is_empty() && stem_norm.contains(&joined) {
            score += 5;
        }
        if best.as_ref().map(|(s, _)| score > *s).unwrap_or(true) {
            best = Some((score, path));
        }
    }
    best.map(|(_, p)| p)
}

fn extract_exe_icon(path: &Path) -> Option<ImageData> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.is_empty() || wide.len() >= 260 {
        return None;
    }
    let mut file = [0u16; 260];
    file[..wide.len()].copy_from_slice(&wide);
    let mut hicon: HICON = unsafe { std::mem::zeroed() };
    let count = unsafe {
        PrivateExtractIconsW(
            &file,
            0,
            64,
            64,
            Some(std::slice::from_mut(&mut hicon)),
            None,
            0,
        )
    };
    if count == 0 || hicon.0.is_null() {
        return None;
    }
    let img = hicon_to_image(hicon);
    unsafe {
        let _ = DestroyIcon(hicon);
    }
    img
}

fn hicon_to_image(hicon: HICON) -> Option<ImageData> {
    unsafe {
        let mut ii = ICONINFO::default();
        GetIconInfo(hicon, &mut ii).ok()?;
        let color = ii.hbmColor;
        let mask = ii.hbmMask;
        let cleanup = || {
            if !color.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(color.0));
            }
            if !mask.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(mask.0));
            }
        };
        if color.0.is_null() {
            cleanup();
            return None;
        }
        let mut bm = BITMAP::default();
        let got = GetObjectW(
            HGDIOBJ(color.0),
            size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut _ as *mut c_void),
        );
        if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
            cleanup();
            return None;
        }
        let w = bm.bmWidth as u32;
        let h = bm.bmHeight as u32;
        let hdc = GetDC(None);
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = bm.bmWidth;
        bmi.bmiHeader.biHeight = -bm.bmHeight;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB.0;
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(
            hdc,
            color,
            0,
            h,
            Some(bgra.as_mut_ptr() as *mut c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        let _ = ReleaseDC(None, hdc);
        cleanup();
        if lines == 0 {
            return None;
        }
        let has_alpha = bgra.chunks_exact(4).any(|px| px[3] != 0);
        let mut rgba = vec![0u8; bgra.len()];
        for (i, px) in bgra.chunks_exact(4).enumerate() {
            let a = if has_alpha { px[3] } else { 255 };
            rgba[i * 4] = px[2];
            rgba[i * 4 + 1] = px[1];
            rgba[i * 4 + 2] = px[0];
            rgba[i * 4 + 3] = a;
        }
        Some(ImageData {
            width: w,
            height: h,
            rgba: Arc::new(rgba),
        })
    }
}