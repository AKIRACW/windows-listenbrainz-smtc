//! 单实例互斥：GUI 与 CLI `run` 共用同一把命名互斥锁。
//!
//! 监听引擎只能跑一个，否则同一首歌会被重复记录、重复上报到
//! ListenBrainz。第二个实例启动时直接退出；GUI 还会尝试把已运行
//! 实例的窗口带到前台（托盘常驻时双击图标的预期行为）。

use anyhow::Result;

/// 互斥锁守卫：持有期间表示本进程是唯一的引擎实例，Drop 时释放。
pub struct SingleInstanceGuard {
    #[cfg(target_os = "windows")]
    handle: isize,
}

pub enum AcquireOutcome {
    /// 本进程获得互斥锁，可以启动引擎。守卫必须活到引擎停止。
    Acquired(SingleInstanceGuard),
    /// 已有另一个实例（GUI 或 CLI `run`）在运行。
    AlreadyRunning,
}

#[cfg(target_os = "windows")]
const MUTEX_NAME: &str = "Local\\windows-listenbrainz-smtc-engine";

#[cfg(target_os = "windows")]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 尝试获得引擎单实例互斥锁。
#[cfg(target_os = "windows")]
pub fn acquire_engine() -> Result<AcquireOutcome> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;

    let name = wide(MUTEX_NAME);
    // SAFETY: name 是以 NUL 结尾的宽字符串，调用期间保持存活。
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }
        .map_err(|e| anyhow::anyhow!("创建单实例互斥锁失败: {e}"))?;
    // CreateMutexW 在互斥锁已存在时仍返回句柄，需靠 GetLastError 区分。
    // SAFETY: 紧跟在 CreateMutexW 之后读取线程的 last-error。
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already_exists {
        // SAFETY: handle 是刚由 CreateMutexW 返回的有效句柄。
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(handle);
        }
        return Ok(AcquireOutcome::AlreadyRunning);
    }
    Ok(AcquireOutcome::Acquired(SingleInstanceGuard {
        handle: handle.0 as isize,
    }))
}

#[cfg(not(target_os = "windows"))]
pub fn acquire_engine() -> Result<AcquireOutcome> {
    Ok(AcquireOutcome::Acquired(SingleInstanceGuard {}))
}

#[cfg(target_os = "windows")]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        // SAFETY: handle 来自 CreateMutexW，且只在此处关闭一次。
        unsafe {
            let _ = CloseHandle(HANDLE(self.handle as *mut core::ffi::c_void));
        }
    }
}

/// 把已运行 GUI 实例的窗口带到前台（从托盘隐藏状态恢复显示）。
/// 找不到窗口（例如已运行的是 CLI `run`）时返回 false。
#[cfg(target_os = "windows")]
pub fn activate_existing_gui_window() -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
    };

    // 与 gui.rs 中 ViewportBuilder 的窗口标题保持一致。
    let title = wide("听歌统计 · ListenBrainz SMTC");
    // SAFETY: title 是以 NUL 结尾的宽字符串，调用期间保持存活。
    let hwnd = match unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) } {
        Ok(hwnd) if !hwnd.is_invalid() => hwnd,
        _ => return false,
    };
    // SAFETY: hwnd 是 FindWindowW 返回的窗口句柄。
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    }
    true
}

#[cfg(not(target_os = "windows"))]
pub fn activate_existing_gui_window() -> bool {
    false
}
