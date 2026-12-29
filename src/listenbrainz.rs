//! ListenBrainz HTTP 客户端与上报载荷构造。
//!
//! - `POST /1/submit-listens`：`playing_now` / `single` 等
//! - `GET  /1/validate-token`：校验 User Token

use crate::smtc::TrackMeta;
use chrono::{Datelike, Duration as ChronoDuration, Local, NaiveDate, TimeZone, Timelike};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

pub const API_BASE: &str = "https://api.listenbrainz.org";
pub const CLIENT_NAME: &str = "windows-listenbrainz-smtc";
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 上报用的曲目元数据
#[derive(Clone, Debug)]
pub struct ListenMeta {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: i64,
    pub app_name: String,
}

impl ListenMeta {
    pub fn from_track(meta: &TrackMeta, duration_ms: i64, app_name: &str) -> Self {
        Self {
            title: meta.title.clone(),
            artist: meta.artist.clone(),
            album: meta.album.clone(),
            duration_ms: duration_ms.max(0),
            app_name: app_name.to_string(),
        }
    }
}

/// 构造 `/1/submit-listens` 的完整请求体 JSON 字符串。
/// `playing_now` 传 `listened_at = None`；`single` 传曲目开始时间（Unix 秒）。
pub fn build_payload(listen_type: &str, meta: &ListenMeta, listened_at: Option<i64>) -> String {
    let mut track_metadata = Map::new();
    track_metadata.insert("artist_name".into(), json!(meta.artist));
    track_metadata.insert("track_name".into(), json!(meta.title));
    if !meta.album.trim().is_empty() {
        track_metadata.insert("release_name".into(), json!(meta.album));
    }

    let mut additional = Map::new();
    if meta.duration_ms > 0 {
        let secs = ((meta.duration_ms as f64) / 1000.0).round() as i64;
        additional.insert("duration".into(), json!(secs));
    }
    if !meta.app_name.trim().is_empty() {
        additional.insert("media_player".into(), json!(meta.app_name));
    }
    additional.insert("submission_client".into(), json!(CLIENT_NAME));
    additional.insert("submission_client_version".into(), json!(CLIENT_VERSION));
    track_metadata.insert("additional_info".into(), Value::Object(additional));

    let mut item = Map::new();
    if let Some(ts) = listened_at {
        item.insert("listened_at".into(), json!(ts));
    }
    item.insert("track_metadata".into(), Value::Object(track_metadata));

    json!({
        "listen_type": listen_type,
        "payload": [Value::Object(item)],
    })
    .to_string()
}

pub enum ValidateOutcome {
    Valid(String),
    Invalid(String),
    NetworkError(String),
}

/// ListenBrainz 对无效 Token 也可能返回 HTTP 200 + `{"valid": false}`，
/// 因此需要结合 JSON 的 `valid` 字段判断。
fn classify_validate_response(status: u16, body: &str) -> ValidateOutcome {
    if !(200..300).contains(&status) {
        return ValidateOutcome::Invalid(format!("HTTP {status}: {body}"));
    }
    let parsed_valid = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("valid").and_then(|b| b.as_bool()));
    match parsed_valid {
        Some(true) => ValidateOutcome::Valid(body.to_string()),
        Some(false) => ValidateOutcome::Invalid(format!("Token 无效（valid=false）: {body}")),
        None => {
            if body.to_ascii_lowercase().contains("invalid") {
                ValidateOutcome::Invalid(body.to_string())
            } else {
                ValidateOutcome::Valid(body.to_string())
            }
        }
    }
}

pub fn validate_token(token: &str) -> ValidateOutcome {
    let token = token.trim();
    if token.is_empty() {
        return ValidateOutcome::Invalid("Token 为空".into());
    }
    let resp = ureq::get(&format!("{API_BASE}/1/validate-token"))
        .set("Authorization", &format!("Token {token}"))
        .set("Accept", "application/json")
        .timeout(Duration::from_secs(15))
        .call();
    match resp {
        Ok(r) => {
            let status = r.status();
            let body = r.into_string().unwrap_or_default();
            classify_validate_response(status, &body)
        }
        Err(ureq::Error::Status(status, r)) => {
            let body = r.into_string().unwrap_or_default();
            ValidateOutcome::Invalid(format!("HTTP {status}: {body}"))
        }
        Err(e) => ValidateOutcome::NetworkError(e.to_string()),
    }
}

pub struct SubmitOutcome {
    pub ok: bool,
    /// 4xx（除 408/429）视为本轮不可重试，暂停后等待重试时间
    pub fatal: bool,
    pub message: String,
}

pub fn submit_listen(token: &str, body_json: &str) -> SubmitOutcome {
    let resp = ureq::post(&format!("{API_BASE}/1/submit-listens"))
        .set("Authorization", &format!("Token {}", token.trim()))
        .set("Content-Type", "application/json")
        .set("Accept", "application/json")
        .timeout(Duration::from_secs(20))
        .send_string(body_json);
    match resp {
        Ok(r) => {
            let status = r.status();
            SubmitOutcome {
                ok: (200..300).contains(&status),
                fatal: false,
                message: format!("HTTP {status}"),
            }
        }
        Err(ureq::Error::Status(status, r)) => {
            let body = r.into_string().unwrap_or_default();
            let fatal = status == 401 || status == 403;
            SubmitOutcome {
                ok: false,
                fatal,
                message: format!("HTTP {status}: {body}"),
            }
        }
        Err(e) => SubmitOutcome {
            ok: false,
            fatal: false,
            message: e.to_string(),
        },
    }
}

// ---------------- ListenBrainz 公开统计数据（用于 GUI 的 ListenBrainz 页面） ----------------

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LbAlbum {
    pub name: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub listen_count: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LbCountry {
    pub code: String,
    #[serde(default)]
    pub listen_count: i64,
    #[serde(default)]
    pub artist_count: i64,
    #[serde(default)]
    pub artists: Vec<(String, i64)>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LbGenreHour {
    pub genre: String,
    #[serde(default)]
    pub hour: u32,
    #[serde(default)]
    pub listen_count: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LbArtistEvolution {
    pub artist: String,
    #[serde(default)]
    pub time_unit: i64,
    #[serde(default)]
    pub listen_count: i64,
    /// 可选的显示标签，例如本地日期 `12-29`；为空时界面回退显示 `time_unit`
    #[serde(default)]
    pub label: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LbStats {
    pub total_listens: Option<i64>,
    pub range: String,
    /// (时间标签, 收听次数)
    pub activity: Vec<(String, i64)>,
    /// (艺人名, 收听次数)
    pub top_artists: Vec<(String, i64)>,
    /// (曲名, 艺人名, 收听次数)
    pub top_recordings: Vec<(String, String, i64)>,
    /// 所选范围热门专辑
    #[serde(default)]
    pub top_albums: Vec<LbAlbum>,
    /// 所选范围曲风分布 (曲风, 收听次数)
    #[serde(default)]
    pub top_genres: Vec<(String, i64)>,
    /// 曲风 × 时段明细
    #[serde(default)]
    pub genre_hours: Vec<LbGenreHour>,
    /// 7 行（周一至周日）× 24 小时收听次数
    #[serde(default)]
    pub daily_activity: Vec<Vec<i64>>,
    /// 艺人来源地区（MusicBrainz 国家/地区代码）
    #[serde(default)]
    pub countries: Vec<LbCountry>,
    /// 歌曲年代分布 (年份, 收听次数)
    #[serde(default)]
    pub eras: Vec<(i64, i64)>,
    /// 常听艺人随时间的演变 (艺人, 时间单元, 收听次数)
    #[serde(default)]
    pub artist_evolution: Vec<LbArtistEvolution>,
    /// 所选范围收听次数
    #[serde(default)]
    pub range_listens: Option<i64>,
    /// 所选范围已过天数（用于计算日均）
    #[serde(default)]
    pub range_days: Option<i64>,
    /// 所选范围累计曲长（毫秒，仅统计有 duration 的记录）
    #[serde(default)]
    pub range_listening_ms: Option<i64>,
    /// 所选范围独立艺人数
    #[serde(default)]
    pub unique_artists: Option<i64>,
    /// 所选范围独立专辑数
    #[serde(default)]
    pub unique_albums: Option<i64>,
    /// 所选范围独立曲目数
    #[serde(default)]
    pub unique_recordings: Option<i64>,
}

/// 小账号（总收听数不超过该值）直接用 `/1/user/{user}/listens` 实时计算所选范围统计，
/// 避免 ListenBrainz 官方统计接口的数据滞后（新上报记录尚未进入 stats）与个别范围返回 204。
const RAW_LISTEN_LIMIT: i64 = 5000;

/// 将范围参数规范化为 ListenBrainz 官方 stats 接口实际支持的取值。
pub fn normalize_range(range: &str) -> &'static str {
    match range {
        "week" | "this_week" | "day" => "this_week",
        "month" | "this_month" => "this_month",
        "year" | "this_year" => "this_year",
        _ => "all_time",
    }
}

#[derive(Clone, Debug)]
struct RawListen {
    ts: i64,
    artist: String,
    track: String,
    album: String,
    duration_ms: i64,
}

fn range_start_ts(range: &str) -> Option<i64> {
    let now = Local::now();
    let date = now.date_naive();
    let start_date = match range {
        "this_week" => {
            let days = date.weekday().num_days_from_monday() as i64;
            date - ChronoDuration::days(days)
        }
        "this_month" => NaiveDate::from_ymd_opt(date.year(), date.month(), 1)?,
        "this_year" => NaiveDate::from_ymd_opt(date.year(), 1, 1)?,
        _ => return None,
    };
    Local
        .from_local_datetime(&start_date.and_hms_opt(0, 0, 0)?)
        .single()
        .map(|dt| dt.timestamp())
}

fn local_date(ts: i64) -> Option<NaiveDate> {
    Local.timestamp_opt(ts, 0).single().map(|dt| dt.date_naive())
}

fn build_activity(range: &str, listens: &[RawListen]) -> Vec<(String, i64)> {
    if listens.is_empty() {
        return Vec::new();
    }
    let today = Local::now().date_naive();
    match range {
        "this_week" => {
            let start = today - ChronoDuration::days(today.weekday().num_days_from_monday() as i64);
            (0..7)
                .map(|i| {
                    let day = start + ChronoDuration::days(i);
                    let count = listens
                        .iter()
                        .filter(|l| local_date(l.ts) == Some(day))
                        .count() as i64;
                    (day.format("%m-%d").to_string(), count)
                })
                .collect()
        }
        "this_month" => {
            let mut map: HashMap<u32, i64> = HashMap::new();
            for l in listens {
                if let Some(d) = local_date(l.ts) {
                    if d.year() == today.year() && d.month() == today.month() {
                        *map.entry(d.day()).or_default() += 1;
                    }
                }
            }
            (1..=today.day())
                .map(|d| {
                    (
                        format!("{:02}-{:02}", today.month(), d),
                        *map.get(&d).unwrap_or(&0),
                    )
                })
                .collect()
        }
        "this_year" => {
            let mut counts = [0i64; 12];
            for l in listens {
                if let Some(d) = local_date(l.ts) {
                    if d.year() == today.year() {
                        counts[(d.month() - 1) as usize] += 1;
                    }
                }
            }
            (1..=12)
                .map(|m| (format!("{m}月"), counts[(m - 1) as usize]))
                .collect()
        }
        _ => {
            let mut map: HashMap<i32, i64> = HashMap::new();
            for l in listens {
                if let Some(d) = local_date(l.ts) {
                    *map.entry(d.year()).or_default() += 1;
                }
            }
            if map.is_empty() {
                return Vec::new();
            }
            let min_y = *map.keys().min().unwrap();
            let max_y = *map.keys().max().unwrap();
            let from = min_y.max(max_y - 15);
            (from..=max_y)
                .map(|y| (y.to_string(), *map.get(&y).unwrap_or(&0)))
                .collect()
        }
    }
}

fn compute_range_days(range: &str, earliest_ts: Option<i64>) -> Option<i64> {
    let today = Local::now().date_naive();
    match range {
        "this_week" => Some(today.weekday().num_days_from_monday() as i64 + 1),
        "this_month" => Some(today.day() as i64),
        "this_year" => Some(today.ordinal() as i64),
        _ => earliest_ts
            .and_then(local_date)
            .map(|d| ((today - d).num_days().max(0)) + 1),
    }
}

fn compute_daily_activity(listens: &[RawListen]) -> Vec<Vec<i64>> {
    let mut rows = vec![vec![0i64; 24]; 7];
    let mut any = false;
    for l in listens {
        if let Some(dt) = Local.timestamp_opt(l.ts, 0).single() {
            rows[dt.weekday().num_days_from_monday() as usize][dt.hour() as usize] += 1;
            any = true;
        }
    }
    if any {
        rows
    } else {
        Vec::new()
    }
}

fn compute_artist_evolution(listens: &[RawListen]) -> Vec<LbArtistEvolution> {
    if listens.is_empty() {
        return Vec::new();
    }
    let mut totals: HashMap<&str, i64> = HashMap::new();
    let mut days: Vec<NaiveDate> = Vec::new();
    for l in listens {
        *totals.entry(l.artist.as_str()).or_default() += 1;
        if let Some(d) = local_date(l.ts) {
            if !days.contains(&d) {
                days.push(d);
            }
        }
    }
    if days.is_empty() {
        return Vec::new();
    }
    days.sort_unstable();
    let mut top: Vec<(&str, i64)> = totals.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    top.truncate(8);
    let keep: HashSet<&str> = top.iter().map(|(n, _)| *n).collect();
    let mut counts: HashMap<(&str, i64), i64> = HashMap::new();
    let mut labels: HashMap<i64, String> = HashMap::new();
    for l in listens {
        if !keep.contains(l.artist.as_str()) {
            continue;
        }
        let Some(d) = local_date(l.ts) else {
            continue;
        };
        let unit = d.year() as i64 * 10000 + d.month() as i64 * 100 + d.day() as i64;
        labels
            .entry(unit)
            .or_insert_with(|| format!("{:02}-{:02}", d.month(), d.day()));
        *counts.entry((l.artist.as_str(), unit)).or_default() += 1;
    }
    let mut entries: Vec<LbArtistEvolution> = counts
        .into_iter()
        .filter(|(_, v)| *v > 0)
        .map(|((artist, unit), count)| LbArtistEvolution {
            artist: artist.to_string(),
            time_unit: unit,
            listen_count: count,
            label: labels.get(&unit).cloned().unwrap_or_default(),
        })
        .collect();
    entries.sort_by(|a, b| {
        a.time_unit
            .cmp(&b.time_unit)
            .then_with(|| a.artist.cmp(&b.artist))
    });
    entries
}

fn compute_stats_from_listens(range: &str, listens: &[RawListen], total: Option<i64>) -> LbStats {
    let start = range_start_ts(range);
    let filtered: Vec<RawListen> = listens
        .iter()
        .filter(|l| start.map(|s| l.ts >= s).unwrap_or(true))
        .cloned()
        .collect();
    let mut stats = LbStats {
        total_listens: total,
        range: range.to_string(),
        range_days: compute_range_days(range, listens.iter().map(|l| l.ts).min()),
        ..Default::default()
    };
    stats.range_listens = Some(filtered.len() as i64);
    if filtered.is_empty() {
        stats.unique_artists = Some(0);
        stats.unique_albums = Some(0);
        stats.unique_recordings = Some(0);
        return stats;
    }
    stats.activity = build_activity(range, &filtered);
    stats.daily_activity = compute_daily_activity(&filtered);
    stats.artist_evolution = compute_artist_evolution(&filtered);

    let mut artists: HashMap<&str, i64> = HashMap::new();
    let mut recs: HashMap<(&str, &str), i64> = HashMap::new();
    let mut albums: HashMap<(&str, &str), i64> = HashMap::new();
    let mut unique_artists: HashSet<&str> = HashSet::new();
    let mut unique_albums: HashSet<&str> = HashSet::new();
    let mut unique_recs: HashSet<(&str, &str)> = HashSet::new();
    let mut duration_sum: i64 = 0;
    let mut has_duration = false;
    for l in &filtered {
        *artists.entry(l.artist.as_str()).or_default() += 1;
        *recs.entry((l.track.as_str(), l.artist.as_str())).or_default() += 1;
        unique_artists.insert(l.artist.as_str());
        unique_recs.insert((l.track.as_str(), l.artist.as_str()));
        if !l.album.trim().is_empty() {
            *albums
                .entry((l.album.as_str(), l.artist.as_str()))
                .or_default() += 1;
            unique_albums.insert(l.album.as_str());
        }
        if l.duration_ms > 0 {
            duration_sum += l.duration_ms;
            has_duration = true;
        }
    }
    stats.unique_artists = Some(unique_artists.len() as i64);
    stats.unique_albums = Some(unique_albums.len() as i64);
    stats.unique_recordings = Some(unique_recs.len() as i64);
    if has_duration {
        stats.range_listening_ms = Some(duration_sum);
    }

    let mut a: Vec<(String, i64)> = artists
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    a.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
    a.truncate(10);
    stats.top_artists = a;

    let mut r: Vec<(String, String, i64)> = recs
        .into_iter()
        .map(|((t, a), v)| (t.to_string(), a.to_string(), v))
        .collect();
    r.sort_by(|x, y| {
        y.2.cmp(&x.2)
            .then_with(|| x.0.cmp(&y.0))
            .then_with(|| x.1.cmp(&y.1))
    });
    r.truncate(10);
    stats.top_recordings = r;

    let mut al: Vec<LbAlbum> = albums
        .into_iter()
        .map(|((name, artist), count)| LbAlbum {
            name: name.to_string(),
            artist: artist.to_string(),
            listen_count: count,
        })
        .collect();
    al.sort_by(|x, y| {
        y.listen_count
            .cmp(&x.listen_count)
            .then_with(|| x.name.cmp(&y.name))
            .then_with(|| x.artist.cmp(&y.artist))
    });
    al.truncate(10);
    stats.top_albums = al;
    stats
}

fn fetch_raw_listens(
    user: &str,
    start_ts: Option<i64>,
    max_listens: usize,
) -> Result<Vec<RawListen>, String> {
    let base = format!("{API_BASE}/1");
    let mut out = Vec::new();
    let mut max_ts: Option<i64> = None;
    for _ in 0..8 {
        let mut url = format!("{base}/user/{user}/listens?count=1000");
        if let Some(m) = max_ts {
            url.push_str(&format!("&max_ts={m}"));
        }
        let Some(v) = get_json(&url)? else {
            break;
        };
        let Some(arr) = v.pointer("/payload/listens").and_then(|x| x.as_array()) else {
            break;
        };
        if arr.is_empty() {
            break;
        }
        let mut oldest: Option<i64> = None;
        for item in arr {
            let ts = item.get("listened_at").and_then(|x| x.as_i64()).unwrap_or(0);
            if ts > 0 {
                oldest = Some(oldest.map(|o| o.min(ts)).unwrap_or(ts));
            }
            if let Some(start) = start_ts {
                if ts < start {
                    continue;
                }
            }
            let Some(tm) = item.get("track_metadata") else {
                continue;
            };
            let artist = tm
                .get("artist_name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let track = tm
                .get("track_name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let album = tm
                .get("release_name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let duration_ms = tm
                .get("additional_info")
                .and_then(|a| a.get("duration"))
                .and_then(|d| {
                    d.as_i64()
                        .or_else(|| d.as_f64().map(|f| f.round() as i64))
                        .or_else(|| d.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                })
                .unwrap_or(0)
                .max(0)
                * 1000;
            if ts <= 0 || artist.is_empty() || track.is_empty() {
                continue;
            }
            out.push(RawListen {
                ts,
                artist,
                track,
                album,
                duration_ms,
            });
            if out.len() >= max_listens {
                break;
            }
        }
        if out.len() >= max_listens {
            break;
        }
        if let Some(start) = start_ts {
            if oldest.map(|o| o < start).unwrap_or(true) {
                break;
            }
        }
        let Some(old) = oldest else { break };
        if arr.len() < 1000 {
            break;
        }
        let next = old - 1;
        if max_ts == Some(next) {
            break;
        }
        max_ts = Some(next);
    }
    Ok(out)
}

/// 官方统计接口的英文时间标签转换为适合图表显示的短标签：
/// `"25 December 2026"` → `"12-25"`，`"Monday 21 December 2026"` → `"12-21"`，
/// `"January 2026"` → `"1月"`，年份原样保留。
fn normalize_activity_label(raw: &str, range: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        return s.to_string();
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%A %d %B %Y") {
        return match range {
            "this_year" => format!("{}月", d.month()),
            _ => d.format("%m-%d").to_string(),
        };
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%d %B %Y") {
        return d.format("%m-%d").to_string();
    }
    if let Ok(d) = NaiveDate::parse_from_str(&format!("1 {s}"), "%d %B %Y") {
        return format!("{}月", d.month());
    }
    s.to_string()
}

fn get_json(url: &str) -> Result<Option<Value>, String> {
    let resp = ureq::get(url)
        .set("Accept", "application/json")
        .set("User-Agent", &format!("{CLIENT_NAME}/{CLIENT_VERSION}"))
        .timeout(Duration::from_secs(15))
        .call();
    match resp {
        Ok(r) => {
            let text = r.into_string().map_err(|e| e.to_string())?;
            if text.trim().is_empty() {
                return Ok(None);
            }
            serde_json::from_str::<Value>(&text)
                .map(Some)
                .map_err(|e| format!("解析响应失败: {e}"))
        }
        Err(ureq::Error::Status(204, _)) => Ok(None),
        Err(ureq::Error::Status(code, r)) => {
            let body = r.into_string().unwrap_or_default();
            if code == 404 {
                Err("用户不存在（请检查 ListenBrainz 用户名）".to_string())
            } else {
                Err(format!("HTTP {code}: {body}"))
            }
        }
        Err(e) => Err(e.to_string()),
    }
}

/// 可选统计接口：失败或暂无数据时返回 None，不影响主统计展示。
fn get_json_optional(url: &str) -> Option<Value> {
    get_json(url).ok().flatten()
}

fn parse_daily_activity(v: &Value) -> Vec<Vec<i64>> {
    let Some(obj) = v
        .pointer("/payload/daily_activity")
        .and_then(|x| x.as_object())
    else {
        return Vec::new();
    };
    let days = [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ];
    let mut rows = vec![vec![0i64; 24]; 7];
    let mut any = false;
    for (i, name) in days.iter().enumerate() {
        if let Some(arr) = obj.get(*name).and_then(|x| x.as_array()) {
            any = true;
            for item in arr {
                let hour = item.get("hour").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                if hour < 24 {
                    rows[i][hour] = item
                        .get("listen_count")
                        .and_then(|x| x.as_i64())
                        .unwrap_or(0);
                }
            }
        }
    }
    if any {
        rows
    } else {
        Vec::new()
    }
}

fn parse_genre_activity(v: &Value) -> (Vec<(String, i64)>, Vec<LbGenreHour>) {
    let Some(arr) = v
        .pointer("/payload/genre_activity")
        .and_then(|x| x.as_array())
    else {
        return (Vec::new(), Vec::new());
    };
    let mut totals: HashMap<String, i64> = HashMap::new();
    let mut hours: Vec<LbGenreHour> = Vec::new();
    for item in arr {
        let genre = item
            .get("genre")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let count = item.get("listen_count").and_then(|x| x.as_i64()).unwrap_or(0);
        if genre.is_empty() || count <= 0 {
            continue;
        }
        let hour = item.get("hour").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
        *totals.entry(genre.clone()).or_default() += count;
        if hours.len() < 2000 {
            hours.push(LbGenreHour {
                genre,
                hour: hour.min(23),
                listen_count: count,
            });
        }
    }
    let mut sorted: Vec<(String, i64)> = totals.into_iter().collect();
    sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    sorted.truncate(10);
    (sorted, hours)
}

fn parse_artist_map(v: &Value) -> Vec<LbCountry> {
    let Some(arr) = v.pointer("/payload/artist_map").and_then(|x| x.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let code = item
            .get("country")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if code.is_empty() {
            continue;
        }
        let mut artists: Vec<(String, i64)> = item
            .get("artists")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| {
                        let name = x.get("artist_name").and_then(|y| y.as_str())?.trim();
                        if name.is_empty() {
                            return None;
                        }
                        Some((
                            name.to_string(),
                            x.get("listen_count").and_then(|y| y.as_i64()).unwrap_or(0),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        artists.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        artists.truncate(5);
        out.push(LbCountry {
            code,
            listen_count: item.get("listen_count").and_then(|x| x.as_i64()).unwrap_or(0),
            artist_count: item
                .get("artist_count")
                .and_then(|x| x.as_i64())
                .unwrap_or(0),
            artists,
        });
    }
    out.sort_by(|a, b| b.listen_count.cmp(&a.listen_count).then_with(|| a.code.cmp(&b.code)));
    out.truncate(12);
    out
}

fn parse_era_activity(v: &Value) -> Vec<(i64, i64)> {
    let Some(arr) = v
        .pointer("/payload/era_activity")
        .and_then(|x| x.as_array())
    else {
        return Vec::new();
    };
    let mut out: Vec<(i64, i64)> = arr
        .iter()
        .filter_map(|item| {
            let year = item.get("year").and_then(|x| x.as_i64())?;
            if year <= 0 {
                return None;
            }
            Some((year, item.get("listen_count").and_then(|x| x.as_i64()).unwrap_or(0)))
        })
        .filter(|(_, c)| *c > 0)
        .collect();
    out.sort_by_key(|(y, _)| *y);
    out
}

fn parse_artist_evolution(v: &Value) -> Vec<LbArtistEvolution> {
    let Some(arr) = v
        .pointer("/payload/artist_evolution_activity")
        .and_then(|x| x.as_array())
    else {
        return Vec::new();
    };
    let mut entries: Vec<LbArtistEvolution> = Vec::new();
    let mut totals: HashMap<String, i64> = HashMap::new();
    for item in arr {
        let artist = item
            .get("artist_name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let count = item.get("listen_count").and_then(|x| x.as_i64()).unwrap_or(0);
        if artist.is_empty() || count <= 0 {
            continue;
        }
        let time_unit = item
            .get("time_unit")
            .and_then(|x| {
                x.as_i64()
                    .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            })
            .unwrap_or(0);
        *totals.entry(artist.clone()).or_default() += count;
        entries.push(LbArtistEvolution {
            artist,
            time_unit,
            listen_count: count,
            label: String::new(),
        });
    }
    let mut top: Vec<(String, i64)> = totals.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top.truncate(10);
    let keep: HashSet<&str> = top.iter().map(|(n, _)| n.as_str()).collect();
    entries.retain(|e| keep.contains(e.artist.as_str()));
    entries.sort_by(|a, b| {
        a.time_unit
            .cmp(&b.time_unit)
            .then_with(|| a.artist.cmp(&b.artist))
    });
    entries
}

fn parse_albums_from_release_groups(v: &Value) -> Vec<LbAlbum> {
    let Some(arr) = v
        .pointer("/payload/release_groups")
        .and_then(|x| x.as_array())
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let name = item
            .get("release_group_name")
            .or_else(|| item.get("release_name"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            continue;
        }
        out.push(LbAlbum {
            name,
            artist: item
                .get("artist_name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string(),
            listen_count: item.get("listen_count").and_then(|x| x.as_i64()).unwrap_or(0),
        });
    }
    out.truncate(10);
    out
}

/// 可选统计模块：曲风、艺人来源地区、年代分布、艺人演变。
fn fill_optional_sections(stats: &mut LbStats, base: &str, user: &str, range: &str) {
    if let Some(v) = get_json_optional(&format!(
        "{base}/stats/user/{user}/genre-activity?range={range}"
    )) {
        let (genres, hours) = parse_genre_activity(&v);
        stats.top_genres = genres;
        stats.genre_hours = hours;
    }
    if let Some(v) = get_json_optional(&format!(
        "{base}/stats/user/{user}/artist-map?range={range}"
    )) {
        stats.countries = parse_artist_map(&v);
    }
    if let Some(v) = get_json_optional(&format!(
        "{base}/stats/user/{user}/era-activity?range={range}"
    )) {
        stats.eras = parse_era_activity(&v);
    }
    if stats.artist_evolution.is_empty() {
        if let Some(v) = get_json_optional(&format!(
            "{base}/stats/user/{user}/artist-evolution-activity?range={range}"
        )) {
            stats.artist_evolution = parse_artist_evolution(&v);
        }
    }
}

/// 拉取 ListenBrainz 公开统计：总收听数、收听活跃度、热门艺人、热门专辑、热门曲目、
/// 曲风分布、时段热力图、艺人来源地区、年代分布与艺人演变。
/// `range`: this_week | this_month | this_year | all_time（兼容旧值 week/month/year）
pub fn fetch_user_stats(username: &str, range: &str) -> Result<LbStats, String> {
    let user = username.trim();
    if user.is_empty() {
        return Err("请先填写 ListenBrainz 用户名".to_string());
    }
    if !user
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err("用户名包含不支持的字符".to_string());
    }
    let range = normalize_range(range);
    let base = format!("{API_BASE}/1");
    let total_listens = match get_json(&format!("{base}/user/{user}/listen-count"))? {
        Some(v) => v.pointer("/payload/count").and_then(|x| x.as_i64()),
        None => None,
    };

    // 小账号：直接基于原始收听记录实时计算，包含刚上报的记录，且不受 stats 接口 204/滞后影响。
    if let Some(total) = total_listens {
        if total <= RAW_LISTEN_LIMIT {
            let start = range_start_ts(range);
            if let Ok(listens) = fetch_raw_listens(user, start, RAW_LISTEN_LIMIT as usize) {
                let mut stats = compute_stats_from_listens(range, &listens, Some(total));
                fill_optional_sections(&mut stats, &base, user, range);
                // 原始记录缺少专辑名时，用官方 Top Albums 补全
                if stats.top_albums.is_empty() {
                    if let Some(v) = get_json_optional(&format!(
                        "{base}/stats/user/{user}/release-groups?range={range}&count=10"
                    )) {
                        stats.top_albums = parse_albums_from_release_groups(&v);
                    }
                }
                return Ok(stats);
            }
        }
    }

    // 大账号（或原始记录接口不可用）：回退官方统计接口，使用正确的 range 参数。
    let mut stats = LbStats {
        range: range.to_string(),
        total_listens,
        ..Default::default()
    };

    if let Some(v) = get_json_optional(&format!(
        "{base}/stats/user/{user}/listening-activity?range={range}"
    )) {
        if let Some(arr) = v
            .pointer("/payload/listening_activity")
            .and_then(|x| x.as_array())
        {
            let mut total = 0i64;
            let mut active_days = 0i64;
            for item in arr {
                let raw_label = item
                    .get("time_range")
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                let label = normalize_activity_label(raw_label, range);
                let count = item.get("listen_count").and_then(|x| x.as_i64()).unwrap_or(0);
                total += count;
                if count > 0 {
                    active_days += 1;
                }
                if !label.is_empty() {
                    stats.activity.push((label, count));
                }
            }
            if !stats.activity.is_empty() {
                stats.range_listens = Some(total);
                stats.range_days = Some(active_days.max(1));
            }
        }
    }

    if let Some(v) = get_json_optional(&format!(
        "{base}/stats/user/{user}/artists?range={range}&count=10"
    )) {
        if let Some(total) = v
            .pointer("/payload/total_artist_count")
            .and_then(|x| x.as_i64())
        {
            stats.unique_artists = Some(total);
        }
        if let Some(arr) = v.pointer("/payload/artists").and_then(|x| x.as_array()) {
            for item in arr {
                let name = item
                    .get("artist_name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let count = item.get("listen_count").and_then(|x| x.as_i64()).unwrap_or(0);
                if !name.is_empty() {
                    stats.top_artists.push((name, count));
                }
            }
        }
    }

    if let Some(v) = get_json_optional(&format!(
        "{base}/stats/user/{user}/release-groups?range={range}&count=10"
    )) {
        if let Some(total) = v
            .pointer("/payload/total_release_group_count")
            .and_then(|x| x.as_i64())
        {
            stats.unique_albums = Some(total);
        }
        stats.top_albums = parse_albums_from_release_groups(&v);
    }

    if let Some(v) = get_json_optional(&format!(
        "{base}/stats/user/{user}/recordings?range={range}&count=10"
    )) {
        if let Some(total) = v
            .pointer("/payload/total_recording_count")
            .and_then(|x| x.as_i64())
        {
            stats.unique_recordings = Some(total);
        }
        if let Some(arr) = v
            .pointer("/payload/recordings")
            .and_then(|x| x.as_array())
        {
            for item in arr {
                let track = item
                    .get("track_name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let artist = item
                    .get("artist_name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let count = item.get("listen_count").and_then(|x| x.as_i64()).unwrap_or(0);
                if !track.is_empty() {
                    stats.top_recordings.push((track, artist, count));
                }
            }
        }
    }

    if let Some(v) = get_json_optional(&format!(
        "{base}/stats/user/{user}/daily-activity?range={range}"
    )) {
        stats.daily_activity = parse_daily_activity(&v);
    }

    fill_optional_sections(&mut stats, &base, user, range);
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_payload_shape() {
        let meta = ListenMeta {
            title: "夜曲".into(),
            artist: "周杰伦".into(),
            album: "十一月的萧邦".into(),
            duration_ms: 231_000,
            app_name: "Salt Player".into(),
        };
        let v: Value = serde_json::from_str(&build_payload("single", &meta, Some(1_700_000_000))).unwrap();
        assert_eq!(v["listen_type"], "single");
        let item = &v["payload"][0];
        assert_eq!(item["listened_at"], 1_700_000_000i64);
        assert_eq!(item["track_metadata"]["artist_name"], "周杰伦");
        assert_eq!(item["track_metadata"]["track_name"], "夜曲");
        assert_eq!(item["track_metadata"]["release_name"], "十一月的萧邦");
        assert_eq!(item["track_metadata"]["additional_info"]["duration"], 231);
        assert_eq!(item["track_metadata"]["additional_info"]["media_player"], "Salt Player");
    }

    #[test]
    fn validate_response_checks_valid_field() {
        // ListenBrainz 实际行为：无效 Token 仍可能返回 HTTP 200
        match classify_validate_response(200, r#"{"code":200,"message":"Token invalid.","valid":false}"#) {
            ValidateOutcome::Invalid(_) => {}
            _ => panic!("valid=false 必须判为无效"),
        }
        match classify_validate_response(200, r#"{"code":200,"message":"Token valid.","valid":true}"#) {
            ValidateOutcome::Valid(_) => {}
            _ => panic!("valid=true 应判为有效"),
        }
        match classify_validate_response(401, "unauthorized") {
            ValidateOutcome::Invalid(_) => {}
            _ => panic!("非 2xx 必须判为无效"),
        }
    }

    #[test]
    fn playing_now_has_no_listened_at() {
        let meta = ListenMeta {
            title: "T".into(),
            artist: "A".into(),
            album: "".into(),
            duration_ms: 0,
            app_name: "App".into(),
        };
        let v: Value = serde_json::from_str(&build_payload("playing_now", &meta, None)).unwrap();
        assert_eq!(v["listen_type"], "playing_now");
        let item = &v["payload"][0];
        assert!(item.get("listened_at").is_none());
        assert!(item["track_metadata"].get("release_name").is_none());
        assert!(item["track_metadata"]["additional_info"].get("duration").is_none());
    }

    #[test]
    fn range_names_match_listenbrainz_api() {
        assert_eq!(normalize_range("week"), "this_week");
        assert_eq!(normalize_range("month"), "this_month");
        assert_eq!(normalize_range("year"), "this_year");
        assert_eq!(normalize_range("all_time"), "all_time");
        assert_eq!(normalize_range("this_month"), "this_month");
    }

    #[test]
    fn activity_labels_are_shortened() {
        assert_eq!(
            normalize_activity_label("25 December 2026", "this_month"),
            "12-25"
        );
        assert_eq!(
            normalize_activity_label("Monday 21 December 2026", "this_week"),
            "12-21"
        );
        assert_eq!(normalize_activity_label("January 2026", "this_year"), "1月");
        assert_eq!(normalize_activity_label("2026", "all_time"), "2026");
    }

    #[test]
    fn raw_listens_compute_stats_for_range() {
        let now = Local::now().timestamp();
        let listens = vec![
            RawListen {
                ts: now - 60,
                artist: "王力宏".into(),
                track: "心中的日月".into(),
                album: "心中的日月".into(),
                duration_ms: 240_000,
            },
            RawListen {
                ts: now - 120,
                artist: "王力宏".into(),
                track: "心中的日月".into(),
                album: "心中的日月".into(),
                duration_ms: 240_000,
            },
            RawListen {
                ts: now - 180,
                artist: "Beyond".into(),
                track: "海闊天空".into(),
                album: "樂與怒".into(),
                duration_ms: 300_000,
            },
        ];
        let stats = compute_stats_from_listens("this_month", &listens, Some(3));
        assert_eq!(stats.total_listens, Some(3));
        assert_eq!(stats.range_listens, Some(3));
        assert_eq!(stats.top_artists[0], ("王力宏".to_string(), 2));
        assert_eq!(stats.top_recordings[0].2, 2);
        assert_eq!(stats.top_albums[0].name, "心中的日月");
        assert_eq!(stats.unique_artists, Some(2));
        assert_eq!(stats.unique_albums, Some(2));
        assert_eq!(stats.range_listening_ms, Some(780_000));
        assert_eq!(stats.daily_activity.len(), 7);
        assert_eq!(stats.daily_activity[0].len(), 24);
        assert!(!stats.activity.is_empty());
        assert_eq!(stats.artist_evolution.len(), 2);
        let wlh = stats
            .artist_evolution
            .iter()
            .find(|e| e.artist == "王力宏")
            .expect("evolution entry for 王力宏");
        assert_eq!(wlh.listen_count, 2);
        assert!(!wlh.label.is_empty());
    }

    #[test]
    fn parse_extra_stats_sections() {
        let genres = serde_json::json!({
            "payload": { "genre_activity": [
                {"genre": "pop", "hour": 10, "listen_count": 2},
                {"genre": "pop", "hour": 22, "listen_count": 1},
                {"genre": "rock", "hour": 10, "listen_count": 1}
            ]}
        });
        let (top, hours) = parse_genre_activity(&genres);
        assert_eq!(top[0], ("pop".to_string(), 3));
        assert_eq!(hours.len(), 3);

        let daily = serde_json::json!({
            "payload": { "daily_activity": {
                "Monday": [{"hour": 0, "listen_count": 0}, {"hour": 1, "listen_count": 2}],
                "Sunday": [{"hour": 23, "listen_count": 5}]
            }}
        });
        let rows = parse_daily_activity(&daily);
        assert_eq!(rows.len(), 7);
        assert_eq!(rows[0][1], 2);
        assert_eq!(rows[6][23], 5);

        let map = serde_json::json!({
            "payload": { "artist_map": [
                {"country": "TWN", "listen_count": 5, "artist_count": 2,
                 "artists": [{"artist_name": "王力宏", "listen_count": 4}]},
                {"country": "CHN", "listen_count": 2, "artist_count": 1, "artists": []}
            ]}
        });
        let countries = parse_artist_map(&map);
        assert_eq!(countries[0].code, "TWN");
        assert_eq!(countries[0].artists[0].0, "王力宏");

        let eras = serde_json::json!({
            "payload": { "era_activity": [
                {"year": 2004, "listen_count": 3}, {"year": 1990, "listen_count": 1}
            ]}
        });
        assert_eq!(parse_era_activity(&eras), vec![(1990, 1), (2004, 3)]);

        let evo = serde_json::json!({
            "payload": { "artist_evolution_activity": [
                {"artist_name": "王力宏", "listen_count": 4, "time_unit": "25"},
                {"artist_name": "Beyond", "listen_count": 2, "time_unit": "25"}
            ]}
        });
        let entries = parse_artist_evolution(&evo);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].time_unit, 25);
    }
}