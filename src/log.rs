//! 极简日志：同时输出到控制台和 `%APPDATA%\windows-listenbrainz-smtc\data\app.log`。
//! 无控制台（GUI 子系统）时忽略 stdout 写入错误，不 panic。

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Mutex;

static LOG_LOCK: Mutex<()> = Mutex::new(());

fn line(level: &str, msg: &str) {
    let ts = crate::util::now_local_str();
    let text = format!("[{ts}] [{level}] {msg}");
    {
        let mut out = std::io::stdout();
        let _ = writeln!(out, "{text}");
    }
    let _guard = LOG_LOCK.lock();
    let _ = std::fs::create_dir_all(crate::config::data_dir());
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(crate::config::log_path())
    {
        let _ = writeln!(f, "{text}");
    }
}

pub fn info(msg: &str) {
    line("INFO", msg);
}

pub fn warn(msg: &str) {
    line("WARN", msg);
}

pub fn error(msg: &str) {
    line("ERROR", msg);
}