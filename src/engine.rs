//! 后台引擎：SMTC 监听 + 播放状态机 + ListenBrainz 上报队列。
//! 同时在 CLI `run` 与图形界面中使用：
//! - 独立 STA 线程运行 `SmtcMonitor`（消息泵 + 250ms 轮询）和 `Tracker`；
//! - 独立线程运行 outbox 上报队列；
//! - 通过 `EngineShared` 向界面暴露实时会话快照、配置与上报状态。

use crate::config::{self, Config};
use crate::log;
use crate::smtc::{self, SessionSnapshot, SmtcMonitor};
use crate::store::{self, Db};
use crate::tracker::Tracker;
use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

pub struct EngineShared {
    pub snapshots: RwLock<Vec<SessionSnapshot>>,
    pub config: RwLock<Config>,
    /// 最近一次 ListenBrainz 上报错误（成功后清空）
    pub lb_last_error: Mutex<Option<String>>,
    /// 最近一次 ListenBrainz 上报成功时间（Unix 秒）
    pub lb_last_success_at: Mutex<Option<i64>>,
    /// 引擎运行日志最后一行（供界面显示）
    pub last_event: Mutex<String>,
}

impl EngineShared {
    pub fn new(cfg: Config) -> Self {
        Self {
            snapshots: RwLock::new(Vec::new()),
            config: RwLock::new(cfg),
            lb_last_error: Mutex::new(None),
            lb_last_success_at: Mutex::new(None),
            last_event: Mutex::new(String::new()),
        }
    }

    pub fn snapshots(&self) -> Vec<SessionSnapshot> {
        self.snapshots.read().map(|g| g.clone()).unwrap_or_default()
    }

    /// 是否有会话正在播放（不克隆快照，供界面决定重绘频率）
    pub fn any_playing(&self) -> bool {
        self.snapshots
            .read()
            .map(|g| {
                g.iter()
                    .any(|s| s.status == crate::smtc::PlaybackStatus::Playing)
            })
            .unwrap_or(false)
    }

    pub fn config(&self) -> Config {
        self.config.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn update_config(&self, cfg: Config) {
        if let Ok(mut w) = self.config.write() {
            *w = cfg;
        }
    }
}

pub struct EngineHandle {
    pub shared: Arc<EngineShared>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl EngineHandle {
    /// 请求停止并等待后台线程收尾（会结算当前曲目）
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

pub fn start(db: Db, initial_cfg: Config) -> Result<EngineHandle> {
    let shared = Arc::new(EngineShared::new(initial_cfg));
    let stop = Arc::new(AtomicBool::new(false));

    // 上报队列线程
    let worker = {
        let db = db.clone();
        let shared = shared.clone();
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("lb-outbox".into())
            .spawn(move || outbox_worker(db, shared, stop))?
    };

    // STA 监听线程
    let monitor_thread = {
        let db = db.clone();
        let shared = shared.clone();
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("smtc-engine".into())
            .spawn(move || engine_loop(db, shared, stop))?
    };

    log::info("开始监听 SMTC 会话");
    Ok(EngineHandle {
        shared,
        stop,
        threads: vec![monitor_thread, worker],
    })
}

fn engine_loop(db: Db, shared: Arc<EngineShared>, stop: Arc<AtomicBool>) {
    let mut monitor = match SmtcMonitor::new() {
        Ok(m) => m,
        Err(e) => {
            let msg = format!("初始化 SMTC 失败: {e:#}");
            log::error(&msg);
            if let Ok(mut g) = shared.last_event.lock() {
                *g = msg;
            }
            return;
        }
    };
    let mut tracker = Tracker::new(db, shared.config());
    let mut cfg_mtime = file_mtime(&config::config_path());
    let mut last_tick = Instant::now();
    let mut last_cfg_check = Instant::now();

    while !stop.load(Ordering::SeqCst) {
        smtc::pump_messages();
        if last_tick.elapsed() >= Duration::from_millis(250) {
            last_tick = Instant::now();
            match monitor.poll() {
                Ok(snaps) => {
                    tracker.tick(&snaps);
                    if let Ok(mut w) = shared.snapshots.write() {
                        *w = snaps;
                    }
                }
                Err(e) => log::error(&format!("轮询 SMTC 失败: {e:#}")),
            }
        }
        if last_cfg_check.elapsed() >= Duration::from_secs(1) {
            last_cfg_check = Instant::now();
            let m = file_mtime(&config::config_path());
            if m != cfg_mtime {
                cfg_mtime = m;
                match Config::load() {
                    Ok(new_cfg) => {
                        tracker.set_config(new_cfg.clone());
                        shared.update_config(new_cfg);
                        log::info("配置已热更新");
                    }
                    Err(e) => log::warn(&format!("配置重新加载失败，保留旧配置: {e:#}")),
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    tracker.finalize_all("退出");
    log::info("监听已停止");
}

fn file_mtime(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn backoff_secs(attempts: i64) -> i64 {
    match attempts {
        1 => 5,
        2 => 15,
        3 => 60,
        4 => 300,
        _ => 900,
    }
}

fn outbox_worker(db: Db, shared: Arc<EngineShared>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        let token = shared.config().token;
        if !token.is_empty() {
            let now = chrono::Local::now().timestamp();
            let rows = match db.lock() {
                Ok(conn) => store::pending_outbox(&conn, now).unwrap_or_default(),
                Err(_) => Vec::new(),
            };
            for row in rows {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                // playing_now 仅代表“正在播放”，超过 5 分钟未发出则丢弃
                if row.listen_type == "playing_now" && now - row.created_at > 300 {
                    if let Ok(conn) = db.lock() {
                        let _ = store::delete_outbox(&conn, row.id);
                    }
                    continue;
                }
                let outcome = crate::listenbrainz::submit_listen(&token, &row.payload_json);
                let ok = outcome.ok;
                let fatal = outcome.fatal;
                let message = outcome.message.clone();
                if let Ok(conn) = db.lock() {
                    if ok {
                        let _ = store::delete_outbox(&conn, row.id);
                    } else {
                        let attempts = row.attempts + 1;
                        let next = chrono::Local::now().timestamp() + backoff_secs(attempts);
                        let _ = store::fail_outbox(&conn, row.id, attempts, next, &message);
                    }
                }
                if ok {
                    if let Ok(mut g) = shared.lb_last_error.lock() {
                        *g = None;
                    }
                    if let Ok(mut g) = shared.lb_last_success_at.lock() {
                        *g = Some(chrono::Local::now().timestamp());
                    }
                    log::info(&format!("↑ ListenBrainz 上报成功（{}）", row.listen_type));
                } else {
                    let attempts = row.attempts + 1;
                    let delay = backoff_secs(attempts);
                    if let Ok(mut g) = shared.lb_last_error.lock() {
                        *g = Some(message.clone());
                    }
                    if attempts == 1 || attempts % 5 == 0 {
                        log::warn(&format!(
                            "↑ ListenBrainz 上报失败（{}，第 {} 次，{} 秒后重试）: {}",
                            row.listen_type, attempts, delay, message
                        ));
                    }
                    if fatal {
                        log::warn("Token 可能无效或权限不足，请检查；本轮上报暂停");
                        break;
                    }
                }
            }
        }
        for _ in 0..10 {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}