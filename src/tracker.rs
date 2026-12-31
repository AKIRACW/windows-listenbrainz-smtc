//! 播放会话状态机（纯逻辑 + SQLite 落库）：
//! - 按会话（App ID）独立跟踪当前曲目；
//! - 只在 Playing 状态累计墙钟聆听时长；暂停不累计、不结束；
//! - 达到门槛（曲长 50% 或 4 分钟取早，与 ListenBrainz 规则一致）记为一次有效播放；
//! - 阈值到达时把 `single` 记录写入 outbox；曲目开始时写 `playing_now`（可配置）；
//! - 切歌 / 停止 / 会话消失 / 被关闭统计时结算本段播放（skipped 标记）；
//! - 无有效元数据（标题或艺人为空）的会话不统计；
//! - 循环/重播检测：进度从后段大幅回跳时结算旧段并开启新段。

use crate::config::{threshold_ms, Config};
use crate::listenbrainz::{self, ListenMeta};
use crate::smtc::{PlaybackStatus, SessionSnapshot, TrackMeta};
use crate::store::{self, Db, NewPlay};
use crate::util;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

pub struct Tracker {
    db: Db,
    config: Config,
    states: HashMap<String, TrackState>,
}

struct TrackState {
    play_id: i64,
    meta: TrackMeta,
    app_name: String,
    duration_ms: i64,
    started_at: i64,
    listened_ms: i64,
    threshold_ms: i64,
    /// 是否已到达门槛（避免重复触发日志/入队）
    threshold_hit: bool,
    /// ListenBrainz single 记录是否已入队
    scrobbled: bool,
    last_tick: Instant,
    last_db_update: Instant,
    last_pos_ms: i64,
    was_playing: bool,
}

impl Tracker {
    pub fn new(db: Db, config: Config) -> Self {
        Self {
            db,
            config,
            states: HashMap::new(),
        }
    }

    pub fn set_config(&mut self, config: Config) {
        let pct_changed = (self.config.threshold_percent - config.threshold_percent).abs() > 1e-9;
        self.config = config;
        if pct_changed {
            let pct = self.config.threshold_percent;
            for st in self.states.values_mut() {
                let new_thr = threshold_ms(st.duration_ms, pct);
                if new_thr != st.threshold_ms {
                    st.threshold_ms = new_thr;
                    if let Ok(conn) = self.db.lock() {
                        let _ = store::update_duration(&conn, st.play_id, st.duration_ms, st.threshold_ms);
                    }
                }
            }
        }
    }

    /// 每 250ms 调用一次，处理所有会话快照
    pub fn tick(&mut self, snapshots: &[SessionSnapshot]) {
        let now_i = Instant::now();
        let now_unix = chrono::Local::now().timestamp();
        let mut seen: HashSet<String> = HashSet::with_capacity(snapshots.len());
        for snap in snapshots {
            seen.insert(snap.key.clone());
            self.tick_one(snap, now_i, now_unix);
        }
        // 会话从 SMTC 列表消失
        let gone: Vec<String> = self
            .states
            .keys()
            .filter(|k| !seen.contains(*k))
            .cloned()
            .collect();
        for key in gone {
            self.finalize(&key, now_unix, "会话消失");
        }
    }

    /// 进程退出前结算所有活跃曲目
    pub fn finalize_all(&mut self, reason: &str) {
        let now_unix = chrono::Local::now().timestamp();
        let keys: Vec<String> = self.states.keys().cloned().collect();
        for key in keys {
            self.finalize(&key, now_unix, reason);
        }
    }

    fn tick_one(&mut self, snap: &SessionSnapshot, now_i: Instant, now_unix: i64) {
        let key = snap.key.clone();

        // 被关闭统计的会话：结束已有跟踪，不再开始新记录
        if self
            .config
            .is_disabled(&snap.key, &snap.app_id, &snap.app_name)
        {
            if self.states.contains_key(&key) {
                self.finalize(&key, now_unix, "已关闭统计");
            }
            return;
        }

        // 只统计有元数据的音乐：标题与艺人缺一不可
        let meta = match snap.meta.as_ref().filter(|m| m.is_valid()) {
            Some(m) => m.clone(),
            None => {
                if self.states.contains_key(&key) {
                    self.finalize(&key, now_unix, "无有效元数据");
                }
                return;
            }
        };

        // Stopped / Closed：结算并清空，下一次 Playing 视为新的一次播放
        if matches!(snap.status, PlaybackStatus::Stopped | PlaybackStatus::Closed) {
            if self.states.contains_key(&key) {
                self.finalize(&key, now_unix, "播放结束");
            }
            return;
        }

        // 判断切歌 / 重播（不可变借用仅限此块）
        let (meta_changed, restart) = match self.states.get(&key) {
            Some(st) => {
                if st.meta.key() != meta.key() {
                    (true, false)
                } else {
                    let dur = snap.duration_ms.max(st.duration_ms);
                    let near_end = (dur > 0 && st.last_pos_ms >= dur * 8 / 10)
                        || (st.last_pos_ms >= st.threshold_ms && st.last_pos_ms > 0);
                    let back_jump = snap.position_ms + 3000 < st.last_pos_ms;
                    let is_restart = snap.status == PlaybackStatus::Playing
                        && st.was_playing
                        && near_end
                        && back_jump;
                    (false, is_restart)
                }
            }
            None => (false, false),
        };
        if meta_changed {
            self.finalize(&key, now_unix, "切歌");
        }
        if restart {
            self.finalize(&key, now_unix, "重播/循环");
        }

        // 没有跟踪状态：仅在正在播放时开启一段新播放（暂停中的曲目等到真正播放再开始计时）
        if !self.states.contains_key(&key) {
            if snap.status != PlaybackStatus::Playing {
                return;
            }
            self.start_track(snap, &meta, now_i, now_unix);
            return;
        }

        // 更新已有状态
        let mut duration_update: Option<(i64, i64, i64)> = None;
        let mut progress_update: Option<(i64, i64)> = None;
        let mut scrobble: Option<(i64, String)> = None;
        let mut threshold_log: Option<String> = None;

        if let Some(st) = self.states.get_mut(&key) {
            if snap.duration_ms > 0 && (st.duration_ms == 0 || (snap.duration_ms - st.duration_ms).abs() > 1000) {
                st.duration_ms = snap.duration_ms;
                st.threshold_ms = threshold_ms(st.duration_ms, self.config.threshold_percent);
                duration_update = Some((st.play_id, st.duration_ms, st.threshold_ms));
            }

            let delta = now_i.saturating_duration_since(st.last_tick);
            st.last_tick = now_i;
            // 单次累加上限 2 秒，避免系统休眠/进程卡顿造成多算
            let delta_ms = delta.as_millis().min(2000) as i64;
            if snap.status == PlaybackStatus::Playing {
                st.listened_ms += delta_ms;
                st.was_playing = true;
            } else {
                st.was_playing = false;
            }
            st.last_pos_ms = snap.position_ms.max(0);

            if now_i.duration_since(st.last_db_update) >= Duration::from_secs(1) {
                st.last_db_update = now_i;
                progress_update = Some((st.play_id, st.listened_ms));
            }

            if !st.threshold_hit && st.listened_ms >= st.threshold_ms {
                st.threshold_hit = true;
                if self.config.token.is_empty() {
                    threshold_log = Some(format!(
                        "✔ 达到记录门槛（未配置 Token，仅本地统计）: {} - {}",
                        st.meta.artist, st.meta.title
                    ));
                } else {
                    let lb_meta = ListenMeta::from_track(&st.meta, st.duration_ms, &st.app_name);
                    let payload = listenbrainz::build_payload("single", &lb_meta, Some(st.started_at));
                    scrobble = Some((st.play_id, payload));
                    threshold_log = Some(format!(
                        "✔ 达到记录门槛，加入上报队列: {} - {}",
                        st.meta.artist, st.meta.title
                    ));
                }
            }
        }

        if let Some((id, dur, thr)) = duration_update {
            if let Ok(conn) = self.db.lock() {
                let _ = store::update_duration(&conn, id, dur, thr);
            }
        }
        if let Some((id, listened)) = progress_update {
            if let Ok(conn) = self.db.lock() {
                let _ = store::update_progress(&conn, id, listened);
            }
        }
        if let Some((play_id, payload)) = scrobble {
            if let Ok(conn) = self.db.lock() {
                match store::enqueue_outbox(&conn, "single", &payload, now_unix) {
                    Ok(_) => {
                        let _ = store::mark_scrobbled(&conn, play_id, now_unix);
                        if let Some(st) = self.states.get_mut(&key) {
                            st.scrobbled = true;
                        }
                    }
                    Err(e) => {
                        let msg = format!("写入上报队列失败: {e:#}");
                        drop(conn);
                        crate::log::error(&msg);
                    }
                }
            }
        }
        if let Some(msg) = threshold_log {
            crate::log::info(&msg);
        }
    }

    fn start_track(&mut self, snap: &SessionSnapshot, meta: &TrackMeta, now_i: Instant, now_unix: i64) {
        let key = snap.key.clone();
        let duration_ms = snap.duration_ms.max(0);
        let thr = threshold_ms(duration_ms, self.config.threshold_percent);
        // 若在曲目中段才首次发现（如守护进程刚启动），回推大致开始时间，
        // 并把已播进度计入聆听时长（封顶到门槛）：用户多半从头听起，
        // 否则中途启动守护进程会让这首歌永远达不到门槛而漏报。
        // 代价：手动拖进度条到后段再被首次发现时也会被计入，可接受。
        let pos_ms = snap.position_ms.max(0);
        let back_secs = (pos_ms / 1000).min(3600);
        let started_at = now_unix - back_secs;
        let credited_ms = pos_ms.min(thr);

        let new_play = NewPlay {
            app_id: &snap.app_id,
            app_name: &snap.app_name,
            title: &meta.title,
            artist: &meta.artist,
            album: &meta.album,
            album_artist: &meta.album_artist,
            genres: &meta.genres.join("/"),
            duration_ms,
            started_at,
            threshold_ms: thr,
        };
        let play_id = match self.db.lock() {
            Ok(conn) => match store::insert_play(&conn, &new_play) {
                Ok(id) => id,
                Err(e) => {
                    crate::log::error(&format!("写入播放记录失败: {e:#}"));
                    return;
                }
            },
            Err(_) => {
                crate::log::error("数据库锁已中毒，无法写入播放记录");
                return;
            }
        };

        if credited_ms > 0 {
            if let Ok(conn) = self.db.lock() {
                let _ = store::update_progress(&conn, play_id, credited_ms);
            }
        }

        if self.config.playing_now && !self.config.token.is_empty() {
            let lb_meta = ListenMeta::from_track(meta, duration_ms, &snap.app_name);
            let payload = listenbrainz::build_payload("playing_now", &lb_meta, None);
            if let Ok(conn) = self.db.lock() {
                if let Err(e) = store::enqueue_outbox(&conn, "playing_now", &payload, now_unix) {
                    crate::log::error(&format!("写入 playing_now 队列失败: {e:#}"));
                }
            }
        }

        // 首次发现时已播进度已达门槛：立即入队 single，避免曲目随即结束时漏报。
        let mut scrobbled = false;
        if credited_ms >= thr && !self.config.token.is_empty() {
            let lb_meta = ListenMeta::from_track(meta, duration_ms, &snap.app_name);
            let payload = listenbrainz::build_payload("single", &lb_meta, Some(started_at));
            if let Ok(conn) = self.db.lock() {
                match store::enqueue_outbox(&conn, "single", &payload, now_unix) {
                    Ok(_) => {
                        let _ = store::mark_scrobbled(&conn, play_id, now_unix);
                        scrobbled = true;
                    }
                    Err(e) => {
                        crate::log::error(&format!("写入上报队列失败: {e:#}"));
                    }
                }
            }
        }

        crate::log::info(&format!(
            "▶ 开始播放 [{}] {} - {}（曲长 {}）",
            snap.app_name,
            meta.artist,
            meta.title,
            if duration_ms > 0 { util::fmt_ms(duration_ms) } else { "未知".into() }
        ));

        self.states.insert(
            key,
            TrackState {
                play_id,
                meta: meta.clone(),
                app_name: snap.app_name.clone(),
                duration_ms,
                started_at,
                listened_ms: credited_ms,
                threshold_ms: thr,
                // 入队失败时保持 false，让后续 tick 重试上报。
                threshold_hit: credited_ms >= thr
                    && (scrobbled || self.config.token.is_empty()),
                scrobbled,
                last_tick: now_i,
                last_db_update: now_i,
                last_pos_ms: pos_ms,
                was_playing: true,
            },
        );
    }

    fn finalize(&mut self, key: &str, now_unix: i64, reason: &str) {
        let Some(st) = self.states.remove(key) else {
            return;
        };
        let skipped = st.listened_ms < st.threshold_ms;
        if let Ok(conn) = self.db.lock() {
            if let Err(e) = store::finalize_play(&conn, st.play_id, now_unix, st.listened_ms, skipped) {
                crate::log::error(&format!("结算播放记录失败: {e:#}"));
            }
        }
        let flag = if skipped {
            "跳过"
        } else if st.scrobbled {
            "已入队上报"
        } else {
            "已达门槛（未上报）"
        };
        crate::log::info(&format!(
            "■ 结束（{reason}）[{}] {} - {} | 收听 {} | 门槛 {} | {}",
            st.app_name,
            st.meta.artist,
            st.meta.title,
            util::fmt_ms(st.listened_ms),
            util::fmt_ms(st.threshold_ms),
            flag
        ));
    }
}