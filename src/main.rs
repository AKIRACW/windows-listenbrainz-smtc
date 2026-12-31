//! windows-listenbrainz-smtc
//!
//! Windows SMTC 音乐播放统计工具 + ListenBrainz 上报：
//! - `run`：常驻监听所有 SMTC 会话，按曲目累计真实播放时长并写入本地 SQLite；
//! - 达到 ListenBrainz 门槛（曲长 50% 或 4 分钟取早）时提交 `single` 记录，
//!   曲目开始时可提交 `playing_now`；失败自动进入 outbox 队列重试；
//! - 每个会话（App ID）有独立统计开关，可用 `disable / enable` 管理；
//! - 无有效元数据（缺标题或艺人）的会话不统计。

use windows_listenbrainz_smtc::{
    config, engine, listenbrainz, log, single_instance, smtc, stats, store, util,
};

use anyhow::{bail, Result};
use config::Config;
use listenbrainz::ValidateOutcome;
use smtc::SessionSnapshot;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const HELP: &str = r#"windows-listenbrainz-smtc — Windows SMTC 音乐播放统计 + ListenBrainz 上报

用法: cargo run -- <命令>   （或直接运行编译后的 windows-listenbrainz-smtc.exe）

命令:
  run                 启动后台监听（默认命令）；本地统计 + 上报队列
  gui                 打开图形界面（等价于运行 listenbrainz-smtc-gui.exe）
  sessions            列出当前所有 SMTC 会话及其统计开关
  disable <关键字>    关闭某个会话的统计（按 App ID / 应用名匹配，写入 config.toml）
  enable  <关键字>    重新开启某个会话的统计
  set-token           交互输入 ListenBrainz User Token 并校验保存
  test-token          校验已保存的 Token 是否有效
  stats [范围]        播放统计报表；范围: today(默认) | week | month | all
  recent [N]          最近 N 条播放记录（默认 10）
  help                显示本帮助

数据文件（位于 %APPDATA%\windows-listenbrainz-smtc\，可用环境变量
WINDOWS_LISTENBRAINZ_SMTC_HOME 指定其他目录；旧版项目目录下的文件会自动迁移）:
  config.toml             配置（Token、阈值、关闭统计的会话）
  data/history.db         SQLite 播放历史 + 待上报队列
  data/app.log            运行日志
"#;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run_cli(&args) {
        eprintln!("错误: {e:#}");
        std::process::exit(1);
    }
}

fn run_cli(args: &[String]) -> Result<()> {
    // 首次运行新版时，把旧版项目目录下的配置/数据迁移到 %APPDATA%。
    match config::ensure_storage_migrated() {
        Ok(migrated) => {
            for path in migrated {
                log::info(&format!("已迁移旧版数据文件到 {}", path.display()));
            }
        }
        Err(e) => log::warn(&format!("迁移旧版数据文件失败（继续使用新目录）: {e:#}")),
    }
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("run");
    match cmd {
        "run" => cmd_run(),
        "gui" => cmd_gui(),
        "sessions" => cmd_sessions(),
        "enable" => cmd_toggle(true, args.get(1)),
        "disable" => cmd_toggle(false, args.get(1)),
        "set-token" | "token" => cmd_set_token(),
        "test-token" => cmd_test_token(),
        "stats" => cmd_stats(args.get(1).map(|s| s.as_str()).unwrap_or("today")),
        "recent" => cmd_recent(
            args.get(1)
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(10),
        ),
        "help" | "-h" | "--help" => {
            println!("{HELP}");
            Ok(())
        }
        other => {
            eprintln!("未知命令: {other}\n");
            println!("{HELP}");
            std::process::exit(2);
        }
    }
}

fn list_sessions() -> Result<Vec<SessionSnapshot>> {
    let mut monitor = smtc::SmtcMonitor::new()?;
    monitor.poll()
}

// ---------------- sessions / enable / disable ----------------

fn cmd_sessions() -> Result<()> {
    let cfg = Config::load_or_default();
    let snaps = list_sessions()?;
    println!("\n════════ 当前 SMTC 会话（{} 个）════════", snaps.len());
    if snaps.is_empty() {
        println!("  当前没有 SMTC 会话（先打开播放器播放一首歌再试）");
        return Ok(());
    }
    for (i, s) in snaps.iter().enumerate() {
        let disabled = cfg.is_disabled(&s.key, &s.app_id, &s.app_name);
        println!(
            "\n[{}] 统计: {}    应用: {}    App ID: {}",
            i,
            if disabled { "已关闭" } else { "开启" },
            s.app_name,
            if s.app_id.is_empty() { s.key.as_str() } else { s.app_id.as_str() }
        );
        let (title, artist, album) = match &s.meta {
            Some(m) => (m.title.as_str(), m.artist.as_str(), m.album.as_str()),
            None => ("", "", ""),
        };
        let meta_state = if title.is_empty() && artist.is_empty() {
            "（无元数据）".to_string()
        } else if artist.is_empty() {
            format!("{title}（缺艺人，不统计）")
        } else if title.is_empty() {
            format!("{artist}（缺标题，不统计）")
        } else if album.is_empty() {
            format!("{artist} - {title}")
        } else {
            format!("{artist} - {title} 《{album}》")
        };
        println!(
            "    状态: {} | 进度: {} / {} | {}",
            s.status.label(),
            util::fmt_ms(s.position_ms),
            if s.duration_ms > 0 { util::fmt_ms(s.duration_ms) } else { "未知".into() },
            meta_state
        );
    }
    println!("\n提示: disable <App ID 或应用名关键字> 关闭统计；enable <关键字> 重新开启\n");
    Ok(())
}

fn cmd_toggle(enable: bool, keyword: Option<&String>) -> Result<()> {
    let Some(kw) = keyword.map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        bail!(
            "用法: {} <App ID 或应用名关键字>",
            if enable { "enable" } else { "disable" }
        );
    };
    let mut cfg = Config::load_or_default();
    let snaps = list_sessions().unwrap_or_default();
    let kw_low = kw.to_lowercase();

    let mut targets: Vec<(String, String)> = Vec::new(); // (写入配置的 key, 展示名)
    for s in &snaps {
        let matched = s.key.eq_ignore_ascii_case(kw)
            || s.app_id.eq_ignore_ascii_case(kw)
            || (!s.app_name.is_empty() && s.app_name.to_lowercase().contains(&kw_low));
        if matched {
            let store_key = if !s.app_id.is_empty() && s.app_id != "-" {
                s.app_id.clone()
            } else {
                s.key.clone()
            };
            if !targets.iter().any(|(k, _)| k.eq_ignore_ascii_case(&store_key)) {
                targets.push((store_key, format!("{} ({})", s.app_name, s.key)));
            }
        }
    }

    if targets.is_empty() {
        targets.push((kw.to_string(), kw.to_string()));
        println!("当前没有匹配「{kw}」的 SMTC 会话，将按 App ID/键值直接写入配置。");
    } else if targets.len() > 1 {
        println!("「{kw}」匹配到多个会话，请改用 App ID 精确指定：");
        for (k, d) in &targets {
            println!("  {k}  ({d})");
        }
        bail!("匹配不唯一，已取消");
    }

    let (target_key, display) = targets.remove(0);
    cfg.disabled_apps.retain(|k| !k.eq_ignore_ascii_case(&target_key));
    if !enable {
        cfg.disabled_apps.push(target_key.clone());
    }
    cfg.save()?;
    if enable {
        println!("✔ 已开启统计: {display}");
    } else {
        println!("✔ 已关闭统计: {display}");
    }
    println!("配置已保存（运行中的守护进程约 1 秒内自动生效）");
    Ok(())
}

// ---------------- token ----------------

fn cmd_set_token() -> Result<()> {
    let token = rpassword::prompt_password("请输入 ListenBrainz User Token（输入不回显）: ")?;
    let token = token.trim().to_string();
    if token.is_empty() {
        bail!("Token 为空，未保存");
    }
    println!("正在校验 Token ...");
    match listenbrainz::validate_token(&token) {
        ValidateOutcome::Valid(_) => save_token(&token),
        ValidateOutcome::Invalid(msg) => {
            eprintln!("✘ Token 校验失败: {msg}");
            eprintln!("未保存。请检查 Token（ListenBrainz → Settings → Access token）。");
            std::process::exit(1);
        }
        ValidateOutcome::NetworkError(msg) => {
            eprintln!("⚠ 无法连接 ListenBrainz: {msg}");
            let ans = prompt_line("网络不可用，仍要保存该 Token 吗？[y/N]: ")?;
            if ans.trim().eq_ignore_ascii_case("y") || ans.trim().eq_ignore_ascii_case("yes") {
                save_token(&token)
            } else {
                println!("已取消，未保存。");
                Ok(())
            }
        }
    }
}

fn save_token(token: &str) -> Result<()> {
    let mut cfg = Config::load_or_default();
    cfg.token = token.to_string();
    cfg.save()?;
    println!("✔ Token 校验成功，已保存到 {}", config::config_path().display());
    if !config::db_path().exists() {
        let _ = store::open()?;
    }
    Ok(())
}

fn cmd_test_token() -> Result<()> {
    let cfg = Config::load_or_default();
    if cfg.token.is_empty() {
        bail!("尚未配置 Token，请先运行: cargo run -- set-token");
    }
    println!("正在校验已保存的 Token ...");
    match listenbrainz::validate_token(&cfg.token) {
        ValidateOutcome::Valid(body) => println!("✔ Token 有效: {body}"),
        ValidateOutcome::Invalid(msg) => {
            eprintln!("✘ Token 无效: {msg}");
            std::process::exit(1);
        }
        ValidateOutcome::NetworkError(msg) => {
            eprintln!("⚠ 网络错误: {msg}");
            std::process::exit(2);
        }
    }
    Ok(())
}

fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush().ok();
    let mut s = String::new();
    io::stdin().read_line(&mut s)?;
    Ok(s)
}

// ---------------- stats / recent ----------------

fn cmd_stats(range_arg: &str) -> Result<()> {
    let range = stats::require_range(range_arg)?;
    let db = store::open()?;
    let conn = db.lock().unwrap();
    stats::print_report(&conn, range)
}

fn cmd_recent(limit: i64) -> Result<()> {
    let db = store::open()?;
    let conn = db.lock().unwrap();
    stats::print_recent(&conn, limit)
}

// ---------------- run / gui ----------------

fn cmd_gui() -> Result<()> {
    windows_listenbrainz_smtc::gui::run().map_err(|e| anyhow::anyhow!("启动图形界面失败: {e}"))
}

fn cmd_run() -> Result<()> {
    // 单实例互斥：与 GUI 共用，避免同一首歌被重复记录/上报。
    // 守卫必须活到函数结束（引擎停止）为止。
    let _instance_guard = match single_instance::acquire_engine()? {
        single_instance::AcquireOutcome::Acquired(guard) => guard,
        single_instance::AcquireOutcome::AlreadyRunning => {
            bail!("已有一个实例在运行（GUI 或 run），为避免重复记录，本次启动已退出。");
        }
    };
    std::fs::create_dir_all(config::data_dir())?;
    if !config::config_path().exists() {
        Config::default().save()?;
        log::info(&format!(
            "已生成默认配置文件: {}",
            config::config_path().display()
        ));
    }

    let db = store::open()?;
    {
        let conn = db.lock().unwrap();
        let n = store::cleanup_stale_active(&conn)?;
        if n > 0 {
            log::info(&format!("已清理上次未正常结束的播放记录 {n} 条"));
        }
    }

    let cfg = Config::load_or_default();
    if cfg.token.is_empty() {
        log::warn("未配置 ListenBrainz Token：本地统计正常，ListenBrainz 上报停用（运行 `set-token` 配置）");
    }

    let stop = Arc::new(AtomicBool::new(false));
    {
        let s = stop.clone();
        let _ = ctrlc::set_handler(move || {
            s.store(true, Ordering::SeqCst);
        });
    }

    let handle = engine::start(db, cfg)?;
    log::info("按 Ctrl+C 停止监听");
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(100));
    }
    handle.stop();
    Ok(())
}