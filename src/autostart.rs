//! Windows 当前用户开机自启：读写
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下的 `ListenBrainzSmtc` 值。

use anyhow::{Context, Result};
use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "ListenBrainzSmtc";

fn expected_command() -> Result<String> {
    let exe = std::env::current_exe().context("无法获取当前程序路径")?;
    Ok(format!("\"{}\"", exe.display()))
}

/// 注册表是否已存在开机自启项
pub fn is_enabled() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(RUN_KEY)
        .ok()
        .and_then(|key| key.get_value::<String, _>(VALUE_NAME).ok())
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

/// 写入或移除开机自启项（仅当前用户，无需管理员权限）
pub fn set_enabled(enabled: bool) -> Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey(RUN_KEY)
        .context("无法打开用户开机启动注册表项")?;
    if enabled {
        let command = expected_command()?;
        key.set_value(VALUE_NAME, &command)
            .context("写入开机自启注册表失败")?;
    } else {
        match key.delete_value(VALUE_NAME) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("移除开机自启注册表失败"),
        }
    }
    Ok(())
}
