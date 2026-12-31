//! 图形界面入口（无控制台窗口）。核心实现在库的 `gui` 模块。

#![windows_subsystem = "windows"]

fn main() {
    if let Err(e) = windows_listenbrainz_smtc::gui::run() {
        // 无控制台时把错误写入数据目录日志，便于排查
        let dir = windows_listenbrainz_smtc::config::data_dir();
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("gui-error.log"), format!("{e}\n"));
    }
}
