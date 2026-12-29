//! 统计查询与终端报表输出。

use anyhow::Result;
use chrono::{Local, TimeZone};
use rusqlite::{params, Connection};

use crate::util;

#[derive(Clone, Copy, Debug)]
pub enum Range {
    Today,
    Week,
    Month,
    All,
}

impl Range {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "today" | "今日" | "今天" => Some(Self::Today),
            "week" | "7d" | "近7天" | "本周" => Some(Self::Week),
            "month" | "30d" | "近30天" | "本月" => Some(Self::Month),
            "all" | "全部" | "总" => Some(Self::All),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Today => "今日",
            Self::Week => "近 7 天",
            Self::Month => "近 30 天",
            Self::All => "全部",
        }
    }

    pub fn start_ts(&self) -> i64 {
        let now = Local::now();
        match self {
            Self::Today => now
                .date_naive()
                .and_hms_opt(0, 0, 0)
                .and_then(|dt| Local.from_local_datetime(&dt).single())
                .map(|d| d.timestamp())
                .unwrap_or_else(|| now.timestamp() - now.timestamp().rem_euclid(86_400)),
            Self::Week => now.timestamp() - 7 * 86_400,
            Self::Month => now.timestamp() - 30 * 86_400,
            Self::All => 0,
        }
    }
}

/// 有效播放条件：聆听时长达到该曲门槛
const VALID: &str = "listened_ms >= threshold_ms AND threshold_ms > 0";

pub fn print_report(conn: &Connection, range: Range) -> Result<()> {
    let start = range.start_ts();
    let today = Local::now().format("%Y-%m-%d").to_string();
    let title = if matches!(range, Range::Today) {
        format!("{}（{}）", range.label(), today)
    } else {
        range.label().to_string()
    };
    println!("\n════════ 音乐播放统计 · {title} ════════");

    let (rows, total_ms, valid, skipped, artists, tracks): (i64, i64, i64, i64, i64, i64) = conn.query_row(
        &format!(
            "SELECT COUNT(*), COALESCE(SUM(listened_ms), 0),
                    COALESCE(SUM(CASE WHEN {VALID} THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN skipped = 1 THEN 1 ELSE 0 END), 0),
                    COUNT(DISTINCT CASE WHEN {VALID} THEN artist END),
                    COUNT(DISTINCT CASE WHEN {VALID} THEN artist || char(31) || title END)
               FROM plays WHERE started_at >= ?1"
        ),
        params![start],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        },
    )?;
    let pending: i64 = conn
        .query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0))
        .unwrap_or(0);

    println!("  有效播放 : {valid} 次（另跳过 {skipped} 次，记录段共 {rows} 条）");
    println!("  聆听时长 : {}", util::fmt_ms(total_ms));
    println!("  独立曲目 : {tracks} 首    独立艺人 : {artists} 位");
    println!("  待上报   : {pending} 条");

    // ---- 热门曲目 ----
    println!("\n— 热门曲目 Top 10（按有效播放次数）");
    let mut stmt = conn.prepare(&format!(
        "SELECT artist, title, COUNT(*) AS c, COALESCE(SUM(listened_ms), 0) AS ms
           FROM plays
          WHERE started_at >= ?1 AND {VALID}
          GROUP BY artist, title
          ORDER BY c DESC, ms DESC
          LIMIT 10"
    ))?;
    let track_rows: Vec<(String, String, i64, i64)> = stmt
        .query_map(params![start], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<std::result::Result<_, _>>()?;
    if track_rows.is_empty() {
        println!("  （暂无数据）");
    } else {
        println!("  {}  {}  {}  {}", pad("#", 3), pad("次数", 6), pad("时长", 9), "曲目");
        for (i, (artist, title, c, ms)) in track_rows.iter().enumerate() {
            println!(
                "  {}  {}  {}  {} - {}",
                pad(&(i + 1).to_string(), 3),
                pad(&c.to_string(), 6),
                pad(&util::fmt_ms(*ms), 9),
                artist,
                title
            );
        }
    }

    // ---- 热门艺人 ----
    println!("\n— 热门艺人 Top 10");
    let mut stmt = conn.prepare(&format!(
        "SELECT artist, COUNT(*) AS c, COALESCE(SUM(listened_ms), 0) AS ms,
                COUNT(DISTINCT title) AS t
           FROM plays
          WHERE started_at >= ?1 AND {VALID}
          GROUP BY artist
          ORDER BY c DESC, ms DESC
          LIMIT 10"
    ))?;
    let artist_rows: Vec<(String, i64, i64, i64)> = stmt
        .query_map(params![start], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<std::result::Result<_, _>>()?;
    if artist_rows.is_empty() {
        println!("  （暂无数据）");
    } else {
        println!(
            "  {}  {}  {}  {}  {}",
            pad("#", 3),
            pad("次数", 6),
            pad("时长", 9),
            pad("曲目", 6),
            "艺人"
        );
        for (i, (artist, c, ms, t)) in artist_rows.iter().enumerate() {
            println!(
                "  {}  {}  {}  {}  {}",
                pad(&(i + 1).to_string(), 3),
                pad(&c.to_string(), 6),
                pad(&util::fmt_ms(*ms), 9),
                pad(&t.to_string(), 6),
                artist
            );
        }
    }

    // ---- 热门专辑 ----
    println!("\n— 热门专辑 Top 10");
    let mut stmt = conn.prepare(&format!(
        "SELECT album, artist, COUNT(*) AS c, COALESCE(SUM(listened_ms), 0) AS ms
           FROM plays
          WHERE started_at >= ?1 AND {VALID} AND album <> ''
          GROUP BY album, artist
          ORDER BY c DESC, ms DESC
          LIMIT 10"
    ))?;
    let album_rows: Vec<(String, String, i64, i64)> = stmt
        .query_map(params![start], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<std::result::Result<_, _>>()?;
    if album_rows.is_empty() {
        println!("  （暂无数据）");
    } else {
        println!("  {}  {}  {}  {}", pad("#", 3), pad("次数", 6), pad("时长", 9), "专辑");
        for (i, (album, artist, c, ms)) in album_rows.iter().enumerate() {
            println!(
                "  {}  {}  {}  {} — {}",
                pad(&(i + 1).to_string(), 3),
                pad(&c.to_string(), 6),
                pad(&util::fmt_ms(*ms), 9),
                album,
                artist
            );
        }
    }

    // ---- 按来源应用 ----
    println!("\n— 按来源应用");
    let mut stmt = conn.prepare(&format!(
        "SELECT app_name, app_id,
                COUNT(*) AS total,
                COALESCE(SUM(CASE WHEN {VALID} THEN 1 ELSE 0 END), 0) AS valid,
                COALESCE(SUM(CASE WHEN skipped = 1 THEN 1 ELSE 0 END), 0) AS skipped,
                COALESCE(SUM(listened_ms), 0) AS ms
           FROM plays
          WHERE started_at >= ?1
          GROUP BY app_id, app_name
          ORDER BY total DESC"
    ))?;
    let app_rows: Vec<(String, String, i64, i64, i64, i64)> = stmt
        .query_map(params![start], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    if app_rows.is_empty() {
        println!("  （暂无数据）");
    } else {
        println!(
            "  {}  {}  {}  {}  {}  {}",
            pad("应用", 22),
            pad("有效", 6),
            pad("跳过", 6),
            pad("总段", 6),
            pad("时长", 9),
            "App ID"
        );
        for (name, id, total, valid_n, skipped_n, ms) in &app_rows {
            println!(
                "  {}  {}  {}  {}  {}  {}",
                pad(name, 22),
                pad(&valid_n.to_string(), 6),
                pad(&skipped_n.to_string(), 6),
                pad(&total.to_string(), 6),
                pad(&util::fmt_ms(*ms), 9),
                id
            );
        }
    }
    println!();
    Ok(())
}

pub fn print_recent(conn: &Connection, limit: i64) -> Result<()> {
    let limit = limit.clamp(1, 200);
    let mut stmt = conn.prepare(
        "SELECT started_at, app_name, artist, title, listened_ms, threshold_ms,
                skipped, scrobbled, ended_at
           FROM plays
          ORDER BY started_at DESC, id DESC
          LIMIT ?1",
    )?;
    type RecentRow = (i64, String, String, String, i64, i64, Option<i64>, i64, Option<i64>);
    let rows: Vec<RecentRow> = stmt
        .query_map(params![limit], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            ))
        })?
        .collect::<std::result::Result<_, _>>()?;
    println!("\n════════ 最近 {limit} 条播放记录 ════════");
    if rows.is_empty() {
        println!("  （暂无记录）");
        return Ok(());
    }
    println!(
        "  {}  {}  {}  {}  {}",
        pad("开始时间", 19),
        pad("状态", 8),
        pad("收听/门槛", 14),
        pad("来源", 20),
        "曲目"
    );
    for (started, app, artist, title, listened, threshold, skipped, scrobbled, ended_at) in rows {
        let state = if ended_at.is_none() {
            "进行中"
        } else if skipped == Some(1) {
            "跳过"
        } else if scrobbled == 1 {
            "已上报"
        } else if listened >= threshold && threshold > 0 {
            "已完成"
        } else {
            "未达标"
        };
        println!(
            "  {}  {}  {}  {}  {} - {}",
            util::fmt_ts_local(started),
            pad(state, 8),
            pad(&format!("{}/{}", util::fmt_ms(listened), util::fmt_ms(threshold)), 14),
            pad(&app, 20),
            artist,
            title
        );
    }
    println!();
    Ok(())
}

/// 按显示宽度截断（CJK 占 2 列），过长加 `…`
fn fit(s: &str, width: usize) -> String {
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = if is_wide(ch) { 2 } else { 1 };
        if w + cw > width {
            if width >= 1 && w + 1 <= width {
                out.push('…');
            }
            break;
        }
        out.push(ch);
        w += cw;
    }
    out
}

fn display_width(s: &str) -> usize {
    s.chars().map(|c| if is_wide(c) { 2 } else { 1 }).sum()
}

/// 按显示宽度左对齐补空格
fn pad(s: &str, width: usize) -> String {
    let t = fit(s, width);
    let w = display_width(&t);
    format!("{t}{}", " ".repeat(width.saturating_sub(w)))
}

fn is_wide(c: char) -> bool {
    let u = c as u32;
    matches!(u,
        0x1100..=0x115F
        | 0x2E80..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x20000..=0x3FFFD
    )
}

/// 供外部校验范围参数
pub fn require_range(s: &str) -> Result<Range> {
    Range::parse(s).ok_or_else(|| anyhow::anyhow!("未知统计范围「{s}」，可选: today | week | month | all"))
}

// ==================== 供 GUI 使用的结构化查询 ====================

#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub rows: i64,
    pub valid_plays: i64,
    pub skipped: i64,
    pub total_ms: i64,
    pub tracks: i64,
    pub artists: i64,
}

pub fn summary(conn: &Connection, range: Range) -> Result<Summary> {
    let start = range.start_ts();
    let s = conn.query_row(
        &format!(
            "SELECT COUNT(*), COALESCE(SUM(listened_ms), 0),
                    COALESCE(SUM(CASE WHEN {VALID} THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN skipped = 1 THEN 1 ELSE 0 END), 0),
                    COUNT(DISTINCT CASE WHEN {VALID} THEN artist END),
                    COUNT(DISTINCT CASE WHEN {VALID} THEN artist || char(31) || title END)
               FROM plays WHERE started_at >= ?1"
        ),
        params![start],
        |r| {
            Ok(Summary {
                rows: r.get(0)?,
                total_ms: r.get(1)?,
                valid_plays: r.get(2)?,
                skipped: r.get(3)?,
                artists: r.get(4)?,
                tracks: r.get(5)?,
            })
        },
    )?;
    Ok(s)
}

#[derive(Clone, Debug)]
pub struct RecentPlay {
    pub id: i64,
    pub started_at: i64,
    pub app_name: String,
    pub artist: String,
    pub title: String,
    pub album: String,
    pub listened_ms: i64,
    pub threshold_ms: i64,
    pub skipped: Option<i64>,
    pub scrobbled: i64,
    pub ended_at: Option<i64>,
}

impl RecentPlay {
    /// 展示用状态中文
    pub fn status_label(&self) -> &'static str {
        if self.ended_at.is_none() {
            "进行中"
        } else if self.skipped == Some(1) {
            "跳过"
        } else if self.scrobbled == 1 {
            "已上报"
        } else if self.listened_ms >= self.threshold_ms && self.threshold_ms > 0 {
            "已完成"
        } else {
            "未达标"
        }
    }
}

pub fn recent_plays(conn: &Connection, limit: i64) -> Result<Vec<RecentPlay>> {
    let limit = limit.clamp(1, 500);
    let mut stmt = conn.prepare(
        "SELECT id, started_at, app_name, artist, title, album, listened_ms, threshold_ms,
                skipped, scrobbled, ended_at
           FROM plays
          ORDER BY started_at DESC, id DESC
          LIMIT ?1",
    )?;
    let rows = stmt
        .query_map(params![limit], |r| {
            Ok(RecentPlay {
                id: r.get(0)?,
                started_at: r.get(1)?,
                app_name: r.get(2)?,
                artist: r.get(3)?,
                title: r.get(4)?,
                album: r.get(5)?,
                listened_ms: r.get(6)?,
                threshold_ms: r.get(7)?,
                skipped: r.get(8)?,
                scrobbled: r.get(9)?,
                ended_at: r.get(10)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

#[derive(Clone, Debug, Default)]
pub struct DayBar {
    /// 星期标签，如「周三」
    pub label: String,
    /// 日期字符串 MM-DD
    pub date: String,
    pub ms: i64,
}

/// 最近 `days` 天（含今天）每天的聆听时长（按本地时区分组）
pub fn daily_activity(conn: &Connection, days: i64) -> Result<Vec<DayBar>> {
    use chrono::{Datelike, Duration as CDuration, Local};
    let days = days.clamp(1, 31);
    let today = Local::now().date_naive();
    let first = today - CDuration::days(days - 1);
    let start_ts = first
        .and_hms_opt(0, 0, 0)
        .and_then(|dt| Local.from_local_datetime(&dt).single())
        .map(|d| d.timestamp())
        .unwrap_or(0);

    let mut stmt = conn.prepare(
        "SELECT strftime('%Y-%m-%d', started_at, 'unixepoch', 'localtime') AS d,
                COALESCE(SUM(listened_ms), 0)
           FROM plays
          WHERE started_at >= ?1
          GROUP BY d",
    )?;
    let rows = stmt
        .query_map(params![start_ts], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<std::result::Result<std::collections::HashMap<_, _>, _>>()?;

    let mut out = Vec::with_capacity(days as usize);
    for i in 0..days {
        let date = first + CDuration::days(i);
        let key = date.format("%Y-%m-%d").to_string();
        let weekday = match date.weekday().num_days_from_monday() {
            0 => "周一",
            1 => "周二",
            2 => "周三",
            3 => "周四",
            4 => "周五",
            5 => "周六",
            _ => "周日",
        };
        out.push(DayBar {
            label: weekday.to_string(),
            date: date.format("%m-%d").to_string(),
            ms: rows.get(&key).copied().unwrap_or(0),
        });
    }
    Ok(out)
}