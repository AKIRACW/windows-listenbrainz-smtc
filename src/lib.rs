//! 共享库：CLI（`src/main.rs`）与图形界面（`src/bin/listenbrainz-smtc-gui.rs`）共用同一套核心模块。

pub mod autostart;
pub mod config;
pub mod engine;
pub mod gui;
pub mod listenbrainz;
pub mod log;
pub mod native;
pub mod single_instance;
pub mod smtc;
pub mod stats;
pub mod store;
pub mod tracker;
pub mod util;
