use chrono::{DateTime, Datelike, Timelike, Utc};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::process::Command;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, SYSTEMTIME,
};
use windows_sys::Win32::System::SystemInformation::SetSystemTime;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, PostMessageW, SetForegroundWindow, ShowWindow, SW_HIDE, SW_RESTORE, SW_SHOW,
    SW_SHOWNORMAL, WM_CLOSE,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TASK_NAME: &str = "T-Sync-Rust_AutoStart";
const MUTEX_NAME: &str = "Global\\T_Sync_Rust_SingleInstance_Mutex_v1";

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

pub fn relaunch_as_admin() -> bool {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return false,
    };
    let args: Vec<String> = std::env::args()
        .skip(1)
        .map(|a| format!("\"{a}\""))
        .collect();
    let params = args.join(" ");
    let cwd = std::env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let verb_w = to_wide("runas");
    let exe_w = to_wide(&exe.to_string_lossy());
    let params_w = to_wide(&params);
    let cwd_w = to_wide(&cwd);

    let ret = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb_w.as_ptr(),
            exe_w.as_ptr(),
            if params.is_empty() { std::ptr::null() } else { params_w.as_ptr() },
            if cwd.is_empty() { std::ptr::null() } else { cwd_w.as_ptr() },
            SW_SHOWNORMAL,
        )
    };
    (ret as isize) > 32
}

pub fn set_windows_utc_time(target_utc: DateTime<Utc>) -> Result<(), String> {
    let st = SYSTEMTIME {
        wYear: target_utc.year() as u16,
        wMonth: target_utc.month() as u16,
        wDayOfWeek: 0,
        wDay: target_utc.day() as u16,
        wHour: target_utc.hour() as u16,
        wMinute: target_utc.minute() as u16,
        wSecond: target_utc.second() as u16,
        wMilliseconds: (target_utc.nanosecond() / 1_000_000) as u16,
    };

    let ok = unsafe { SetSystemTime(&st) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err == 1314 {
            return Err(
                "관리자 권한이 없어 Windows 시간을 변경할 수 없습니다 (ERROR_PRIVILEGE_NOT_HELD)."
                    .to_string(),
            );
        }
        return Err(format!("SetSystemTime 실패 (WinError {err})"));
    }
    Ok(())
}

pub struct SingleInstanceLock {
    handle: HANDLE,
}

impl SingleInstanceLock {
    pub fn acquire() -> Option<Self> {
        let name_w = to_wide(MUTEX_NAME);
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name_w.as_ptr()) };
        if handle.is_null() {
            return Some(Self { handle });
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_ALREADY_EXISTS {
            unsafe { CloseHandle(handle) };
            return None;
        }
        Some(Self { handle })
    }
}

impl Drop for SingleInstanceLock {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { CloseHandle(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

pub fn check_w32time_running() -> Option<bool> {
    let output = Command::new("sc")
        .args(["query", "w32time"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).to_uppercase();
    Some(text.contains("RUNNING"))
}

pub fn is_autostart_registered() -> bool {
    Command::new("schtasks")
        .args(["/Query", "/TN", TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn register_autostart() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("실행 파일 경로 확인 실패: {e}"))?;
    let cmd = format!("\"{}\" --minimized", exe.display());
    let out = Command::new("schtasks")
        .args(["/Create", "/TN", TASK_NAME, "/TR", &cmd, "/SC", "ONLOGON", "/RL", "HIGHEST", "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("schtasks 실행 실패: {e}"))?;

    if out.status.success() {
        Ok("작업 스케줄러에 자동 실행(최고 권한)이 등록되었습니다.".to_string())
    } else {
        Err("등록 실패 (관리자 권한이 필요합니다).".to_string())
    }
}

pub fn unregister_autostart() -> Result<String, String> {
    let out = Command::new("schtasks")
        .args(["/Delete", "/TN", TASK_NAME, "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("schtasks 실행 실패: {e}"))?;

    if out.status.success() {
        Ok("작업 스케줄러 자동 실행이 해제되었습니다.".to_string())
    } else {
        Err("해제 실패 (등록되어 있지 않거나 권한이 부족합니다).".to_string())
    }
}

pub fn open_folder_in_explorer(path: &std::path::Path) {
    let _ = Command::new("explorer")
        .arg(path)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

pub fn find_window_by_title(title: &str) -> isize {
    let title_w = to_wide(title);
    let hwnd = unsafe { FindWindowW(std::ptr::null(), title_w.as_ptr()) };
    hwnd as isize
}

pub fn hide_window(hwnd: isize) {
    if hwnd != 0 {
        unsafe {
            ShowWindow(hwnd as _, SW_HIDE);
        }
    }
}

pub fn show_and_focus_window(hwnd: isize) {
    if hwnd != 0 {
        unsafe {
            ShowWindow(hwnd as _, SW_SHOW);
            ShowWindow(hwnd as _, SW_RESTORE);
            SetForegroundWindow(hwnd as _);
        }
    }
}

pub fn post_close_window(hwnd: isize) {
    if hwnd != 0 {
        unsafe {
            PostMessageW(hwnd as _, WM_CLOSE, 0, 0);
        }
    }
}
