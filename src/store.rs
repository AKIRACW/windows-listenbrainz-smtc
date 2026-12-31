//! SQLite 持久化：本地播放历史 `plays` 与 ListenBrainz 待上报队列 `outbox`。

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub type Db = Arc<Mutex<Connection>>;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS plays (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  app_id TEXT NOT NULL,
  app_name TEXT NOT NULL DEFAULT '',
  title TEXT NOT NULL,
  artist TEXT NOT NULL,
  album TEXT NOT NULL DEFAULT '',
  album_artist TEXT NOT NULL DEFAULT '',
  genres TEXT NOT NULL DEFAULT '',
  duration_ms INTEGER NOT NULL DEFAULT 0,
  started_at INTEGER NOT NULL,
  ended_at INTEGER,
  listened_ms INTEGER NOT NULL DEFAULT 0,
  threshold_ms INTEGER NOT NULL DEFAULT 0,
  skipped INTEGER,
  scrobbled INTEGER NOT NULL DEFAULT 0,
  scrobble_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_plays_started ON plays(started_at);
CREATE INDEX IF NOT EXISTS idx_plays_artist ON plays(artist);

CREATE TABLE IF NOT EXISTS outbox (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  listen_type TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  next_attempt_at INTEGER NOT NULL DEFAULT 0,
  last_error TEXT
);

CREATE TABLE IF NOT EXISTS lb_cache (
  username TEXT NOT NULL,
  range TEXT NOT NULL,
  fetched_at INTEGER NOT NULL,
  payload_json TEXT NOT NULL,
  PRIMARY KEY (username, range)
);
"#;

pub fn open() -> Result<Db> {
    std::fs::create_dir_all(crate::config::data_dir())?;
    let path = crate::config::db_path();
    let conn = Connection::open(&path).with_context(|| format!("打开数据库失败: {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    // 页缓存上限 512KB（默认约 2MB）；本应用查询量小，足够且省常驻内存
    conn.pragma_update(None, "cache_size", -512)?;
    conn.execute_batch(SCHEMA)?;
    Ok(Arc::new(Mutex::new(conn)))
}

pub struct NewPlay<'a> {
    pub app_id: &'a str,
    pub app_name: &'a str,
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    pub album_artist: &'a str,
    pub genres: &'a str,
    pub duration_ms: i64,
    pub started_at: i64,
    pub threshold_ms: i64,
}

pub fn insert_play(conn: &Connection, p: &NewPlay) -> Result<i64> {
    conn.execute(
        "INSERT INTO plays (app_id, app_name, title, artist, album, album_artist, genres,
                            duration_ms, started_at, threshold_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            p.app_id,
            p.app_name,
            p.title,
            p.artist,
            p.album,
            p.album_artist,
            p.genres,
            p.duration_ms,
            p.started_at,
            p.threshold_ms
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn update_progress(conn: &Connection, id: i64, listened_ms: i64) -> Result<()> {
    conn.execute(
        "UPDATE plays SET listened_ms = ?2 WHERE id = ?1",
        params![id, listened_ms],
    )?;
    Ok(())
}

pub fn update_duration(conn: &Connection, id: i64, duration_ms: i64, threshold_ms: i64) -> Result<()> {
    conn.execute(
        "UPDATE plays SET duration_ms = ?2, threshold_ms = ?3 WHERE id = ?1",
        params![id, duration_ms, threshold_ms],
    )?;
    Ok(())
}

pub fn mark_scrobbled(conn: &Connection, id: i64, ts: i64) -> Result<()> {
    conn.execute(
        "UPDATE plays SET scrobbled = 1, scrobble_at = ?2 WHERE id = ?1",
        params![id, ts],
    )?;
    Ok(())
}

pub fn finalize_play(
    conn: &Connection,
    id: i64,
    ended_at: i64,
    listened_ms: i64,
    skipped: bool,
) -> Result<()> {
    conn.execute(
        "UPDATE plays SET ended_at = ?2, listened_ms = ?3, skipped = ?4 WHERE id = ?1",
        params![id, ended_at, listened_ms, skipped as i64],
    )?;
    Ok(())
}

/// 启动时清理上次异常退出（未走到 finalize）遗留的活跃记录。
pub fn cleanup_stale_active(conn: &Connection) -> Result<usize> {
    let n = conn.execute(
        "UPDATE plays
            SET ended_at = started_at + listened_ms / 1000,
                skipped = CASE WHEN listened_ms < threshold_ms THEN 1 ELSE 0 END
          WHERE ended_at IS NULL",
        [],
    )?;
    Ok(n)
}

// ---------------- outbox ----------------

pub struct OutboxRow {
    pub id: i64,
    pub listen_type: String,
    pub payload_json: String,
    pub created_at: i64,
    pub attempts: i64,
}

pub fn enqueue_outbox(
    conn: &Connection,
    listen_type: &str,
    payload_json: &str,
    created_at: i64,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO outbox (listen_type, payload_json, created_at, next_attempt_at)
         VALUES (?1, ?2, ?3, 0)",
        params![listen_type, payload_json, created_at],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn pending_outbox(conn: &Connection, now: i64) -> Result<Vec<OutboxRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, listen_type, payload_json, created_at, attempts
           FROM outbox
          WHERE next_attempt_at <= ?1
          ORDER BY id ASC
          LIMIT 20",
    )?;
    let rows = stmt
        .query_map(params![now], |r| {
            Ok(OutboxRow {
                id: r.get(0)?,
                listen_type: r.get(1)?,
                payload_json: r.get(2)?,
                created_at: r.get(3)?,
                attempts: r.get(4)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn delete_outbox(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM outbox WHERE id = ?1", params![id])?;
    Ok(())
}

pub fn fail_outbox(
    conn: &Connection,
    id: i64,
    attempts: i64,
    next_attempt_at: i64,
    last_error: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE outbox SET attempts = ?2, next_attempt_at = ?3, last_error = ?4 WHERE id = ?1",
        params![id, attempts, next_attempt_at, last_error],
    )?;
    Ok(())
}

pub fn outbox_count(conn: &Connection) -> Result<i64> {
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0))?;
    Ok(n)
}

/// 今日已入队上报的播放次数（scrobbled = 1 且 scrobble_at >= 当日起点）
pub fn scrobbled_since(conn: &Connection, start_ts: i64) -> Result<i64> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM plays WHERE scrobbled = 1 AND scrobble_at >= ?1",
        params![start_ts],
        |r| r.get(0),
    )?;
    Ok(n)
}

/// GUI 展示用的 outbox 明细
#[derive(Clone, Debug)]
pub struct OutboxDetail {
    pub id: i64,
    pub listen_type: String,
    pub summary: String,
    pub created_at: i64,
    pub attempts: i64,
    pub next_attempt_at: i64,
    pub last_error: Option<String>,
}

pub fn outbox_details(conn: &Connection) -> Result<Vec<OutboxDetail>> {
    let mut stmt = conn.prepare(
        "SELECT id, listen_type, payload_json, created_at, attempts, next_attempt_at, last_error
           FROM outbox
          ORDER BY id DESC
          LIMIT 100",
    )?;
    let rows = stmt
        .query_map([], |r| {
            let id: i64 = r.get(0)?;
            let listen_type: String = r.get(1)?;
            let payload_json: String = r.get(2)?;
            let created_at: i64 = r.get(3)?;
            let attempts: i64 = r.get(4)?;
            let next_attempt_at: i64 = r.get(5)?;
            let last_error: Option<String> = r.get(6)?;
            Ok(OutboxDetail {
                id,
                listen_type,
                summary: summarize_payload(&payload_json),
                created_at,
                attempts,
                next_attempt_at,
                last_error,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn summarize_payload(payload_json: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(payload_json) else {
        return String::new();
    };
    let Some(item) = v.get("payload").and_then(|p| p.as_array()).and_then(|a| a.first()) else {
        return String::new();
    };
    let Some(tm) = item.get("track_metadata") else {
        return String::new();
    };
    let artist = tm.get("artist_name").and_then(|x| x.as_str()).unwrap_or("");
    let title = tm.get("track_name").and_then(|x| x.as_str()).unwrap_or("");
    if artist.is_empty() && title.is_empty() {
        String::new()
    } else {
        format!("{artist} - {title}")
    }
}

/// 将所有待上报记录的下次重试时间重置为立即
pub fn retry_all_outbox(conn: &Connection) -> Result<usize> {
    let n = conn.execute("UPDATE outbox SET next_attempt_at = 0", [])?;
    Ok(n)
}

// ---------------- ListenBrainz 统计缓存 ----------------

fn lb_cache_username(username: &str) -> String {
    username.trim().to_ascii_lowercase()
}

/// 读取本地缓存的 ListenBrainz 统计：(获取时间 Unix 秒, JSON 文本)
pub fn lb_cache_get(
    conn: &Connection,
    username: &str,
    range: &str,
) -> Result<Option<(i64, String)>> {
    let mut stmt = conn.prepare(
        "SELECT fetched_at, payload_json FROM lb_cache WHERE username = ?1 AND range = ?2",
    )?;
    let user = lb_cache_username(username);
    let mut rows = stmt.query(params![user, range])?;
    if let Some(row) = rows.next()? {
        Ok(Some((row.get(0)?, row.get(1)?)))
    } else {
        Ok(None)
    }
}

/// 保存 ListenBrainz 统计数据到本地缓存（按用户名 + 范围覆盖）
pub fn lb_cache_save(
    conn: &Connection,
    username: &str,
    range: &str,
    fetched_at: i64,
    payload_json: &str,
) -> Result<()> {
    let user = lb_cache_username(username);
    conn.execute(
        "INSERT INTO lb_cache (username, range, fetched_at, payload_json)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(username, range) DO UPDATE SET
             fetched_at = excluded.fetched_at,
             payload_json = excluded.payload_json",
        params![user, range, fetched_at, payload_json],
    )?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    fn mem_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn
    }

    #[test]
    fn lb_cache_roundtrip_and_overwrite() {
        let conn = mem_db();
        assert!(lb_cache_get(&conn, "aznehc", "this_month").unwrap().is_none());
        lb_cache_save(&conn, "AZNehc", "this_month", 100, r#"{"range":"this_month"}"#).unwrap();
        let (ts, json) = lb_cache_get(&conn, " aznehc ", "this_month").unwrap().unwrap();
        assert_eq!(ts, 100);
        assert_eq!(json, r#"{"range":"this_month"}"#);
        lb_cache_save(&conn, "aznehc", "this_month", 200, r#"{"range":"this_month","n":2}"#).unwrap();
        let (ts2, json2) = lb_cache_get(&conn, "aznehc", "this_month").unwrap().unwrap();
        assert_eq!(ts2, 200);
        assert_eq!(json2, r#"{"range":"this_month","n":2}"#);
        assert!(lb_cache_get(&conn, "aznehc", "this_week").unwrap().is_none());
    }
}
