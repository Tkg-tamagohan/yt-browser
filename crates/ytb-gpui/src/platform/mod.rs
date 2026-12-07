//! Windows OS 連携代替 7 種（`opener`, `clipboard`, `dialog`, `process`,
//! `single-instance`, `deep-link`, `notification`）およびデータパス・モニター列挙。

pub mod deep_link;
pub mod notification;
pub mod paths;
pub mod single_instance;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use gpui::{App, ClipboardItem, PathPromptOptions};

/// 単一インスタンス Mutex 解放後に起動する再起動対象実行ファイルパスの予約スロット。
static PENDING_RESTART_EXE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// 外部 URL を既定ブラウザ等で開く（`tauri-plugin-opener` 代替）。
///
/// 任意のローカルファイル実行・UNC パス・OS プロトコルハンドラ起動を防ぐため、
/// `http` / `https`（ホスト非空）のみを許可する。
pub fn validate_open_url(url: &str) -> Result<&str, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("URL が空です".to_string());
    }
    if !ytb_core::native_host::validate_url(trimmed) {
        return Err(format!(
            "許可されていない URL スキームまたは形式です: {trimmed}"
        ));
    }
    Ok(trimmed)
}

/// 外部 URL を既定ブラウザ等で開く（`tauri-plugin-opener` 代替）。
pub fn open_url(url: &str) -> Result<(), String> {
    let validated = validate_open_url(url)?;
    open::that_detached(validated).map_err(|e| format!("URL を開けません: {e}"))
}

/// ファイルまたはフォルダをエクスプローラーで開く（`tauri-plugin-opener` 代替）。
pub fn reveal_path(path: &Path) -> Result<(), String> {
    open::that_detached(path).map_err(|e| format!("パスを開けません: {e}"))
}

/// クリップボードへ文字列を書き込む（`tauri-plugin-clipboard-manager` 代替）。
pub fn write_clipboard_text(cx: &mut App, text: impl Into<String>) {
    cx.write_to_clipboard(ClipboardItem::new_string(text.into()));
}

/// クリップボードから文字列を読み取る（`tauri-plugin-clipboard-manager` 代替）。
pub fn read_clipboard_text(cx: &App) -> Option<String> {
    cx.read_from_clipboard().and_then(|item| item.text())
}

/// ファイル選択ダイアログを開く（`tauri-plugin-dialog` 代替）。
pub fn open_file_dialog(
    cx: &App,
    multiple: bool,
) -> impl std::future::Future<Output = Option<Vec<PathBuf>>> {
    let rx = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple,
        prompt: None,
    });
    async move { rx.await.ok().and_then(|res| res.ok()).flatten() }
}

/// ファイル保存先ダイアログを開く（`tauri-plugin-dialog` 代替）。
pub fn save_file_dialog(
    cx: &App,
    directory: &Path,
    suggested_name: Option<&str>,
) -> impl std::future::Future<Output = Option<PathBuf>> {
    let rx = cx.prompt_for_new_path(directory, suggested_name);
    async move { rx.await.ok().and_then(|res| res.ok()).flatten() }
}

fn validate_restart_exe(exe: &Path) -> Result<(), String> {
    if exe.as_os_str().is_empty() {
        return Err("実行ファイルパスが空です".to_string());
    }
    if !exe.is_file() {
        return Err(format!("実行ファイルが見つかりません: {}", exe.display()));
    }
    Ok(())
}

fn schedule_pending_restart(slot: &Mutex<Option<PathBuf>>, exe: PathBuf) -> Result<(), String> {
    validate_restart_exe(&exe)?;
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(exe);
    Ok(())
}

fn spawn_pending_restart_with<F>(slot: &Mutex<Option<PathBuf>>, spawner: F) -> Result<bool, String>
where
    F: FnOnce(&Path) -> std::io::Result<()>,
{
    let pending = {
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        guard.take()
    };
    let Some(exe) = pending else {
        return Ok(false);
    };
    spawner(&exe).map_err(|e| format!("再起動プロセスの起動に失敗しました: {e}"))?;
    Ok(true)
}

/// 現在の実行ファイルでアプリを再起動する（`tauri-plugin-process` 代替）。
///
/// 単一インスタンス Mutex 解放前に子プロセスを起動すると既存インスタンスへ転送されて
/// 即終了する競合が起きるため、ここでは実行パスを検証・予約して `cx.quit()` のみを呼び、
/// 終了クリーンアップで Mutex 解放後に [`spawn_pending_restart_if_requested`] が起動する。
pub fn restart_self(cx: &mut App) -> Result<(), String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("実行ファイルパスを取得できません: {e}"))?;
    schedule_pending_restart(&PENDING_RESTART_EXE, exe)?;
    cx.quit();
    Ok(())
}

/// [`restart_self`] により予約された再起動プロセスを単一インスタンス解放後に起動する。
///
/// 未予約なら `Ok(false)`、起動に成功した場合は `Ok(true)` を返す。
pub fn spawn_pending_restart_if_requested() -> Result<bool, String> {
    spawn_pending_restart_with(&PENDING_RESTART_EXE, |exe| {
        std::process::Command::new(exe).spawn().map(|_| ())
    })
}

/// 接続中モニターの表示名一覧を Win32 API で列挙する（`MonitorProvider` 用）。
#[cfg(windows)]
pub fn enumerate_monitor_names() -> Option<Vec<Option<String>>> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
    };

    unsafe extern "system" fn enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let names = &mut *(lparam as *mut Vec<Option<String>>);
        let mut info: MONITORINFOEXW = std::mem::zeroed();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmonitor, &mut info.monitorInfo as *mut _) != 0 {
            let len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let name = OsString::from_wide(&info.szDevice[..len])
                .to_string_lossy()
                .trim()
                .to_string();
            names.push(if name.is_empty() { None } else { Some(name) });
        } else {
            names.push(None);
        }
        1
    }

    let mut names: Vec<Option<String>> = Vec::new();
    let ok = unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_proc),
            &mut names as *mut Vec<Option<String>> as LPARAM,
        )
    };
    if ok == 0 {
        None
    } else {
        Some(names)
    }
}

#[cfg(not(windows))]
pub fn enumerate_monitor_names() -> Option<Vec<Option<String>>> {
    None
}

/// 接続中モニターの詳細一覧（位置・サイズ・プライマリ）を Win32 API で列挙する（PiP 整列用）。
#[cfg(windows)]
pub fn enumerate_monitors() -> Vec<ytb_core::model::MonitorInfo> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
    };

    const MONITORINFOF_PRIMARY: u32 = 1;

    unsafe extern "system" fn enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = &mut *(lparam as *mut Vec<ytb_core::model::MonitorInfo>);
        let index = list.len() as u32;
        let mut info: MONITORINFOEXW = std::mem::zeroed();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmonitor, &mut info.monitorInfo as *mut _) != 0 {
            let len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let name = OsString::from_wide(&info.szDevice[..len])
                .to_string_lossy()
                .trim()
                .to_string();
            let r = info.monitorInfo.rcMonitor;
            let width = (r.right - r.left).max(0) as u32;
            let height = (r.bottom - r.top).max(0) as u32;
            list.push(ytb_core::model::MonitorInfo {
                name: if name.is_empty() { None } else { Some(name) },
                index,
                x: r.left,
                y: r.top,
                width,
                height,
                primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            });
        }
        1
    }

    let mut list: Vec<ytb_core::model::MonitorInfo> = Vec::new();
    let _ = unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_proc),
            &mut list as *mut Vec<ytb_core::model::MonitorInfo> as LPARAM,
        )
    };
    list
}

#[cfg(not(windows))]
pub fn enumerate_monitors() -> Vec<ytb_core::model::MonitorInfo> {
    Vec::new()
}

/// 現プロセスに属するトップレベルウィンドウをタイトル一致で検索し `HWND`（`isize`）を返す。
#[cfg(windows)]
pub fn find_current_process_window_by_title(expected_title: &str) -> Option<isize> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    };

    struct Search<'a> {
        pid: u32,
        expected: &'a str,
        found: Option<isize>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = &mut *(lparam as *mut Search<'_>);
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != state.pid {
            return 1;
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return 1;
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let written = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if written > 0 {
            let title = OsString::from_wide(&buf[..written as usize])
                .to_string_lossy()
                .into_owned();
            if title == state.expected {
                state.found = Some(hwnd as isize);
                return 0;
            }
        }
        1
    }

    if expected_title.is_empty() {
        return None;
    }
    let mut state = Search {
        pid: std::process::id(),
        expected: expected_title,
        found: None,
    };
    unsafe {
        EnumWindows(Some(enum_proc), &mut state as *mut Search<'_> as LPARAM);
    }
    state.found
}

#[cfg(not(windows))]
pub fn find_current_process_window_by_title(_expected_title: &str) -> Option<isize> {
    None
}

/// 指定 `HWND` の最前面（`HWND_TOPMOST` / `HWND_NOTOPMOST`）を切り替える。
#[cfg(windows)]
pub fn set_window_always_on_top(hwnd: isize, ontop: bool) -> Result<(), String> {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    };

    if hwnd == 0 {
        return Err("対象ウィンドウハンドルが無効です".to_string());
    }
    let insert_after = if ontop { HWND_TOPMOST } else { HWND_NOTOPMOST };
    let ok = unsafe {
        SetWindowPos(
            hwnd as HWND,
            insert_after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
    };
    if ok == 0 {
        Err(format!(
            "最前面設定に失敗しました: {}",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
pub fn set_window_always_on_top(_hwnd: isize, _ontop: bool) -> Result<(), String> {
    Ok(())
}

/// 指定 `HWND` を復元・前面化する。
#[cfg(windows)]
pub fn bring_hwnd_to_front(hwnd: isize) {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
    };

    if hwnd == 0 {
        return;
    }
    unsafe {
        let h = hwnd as HWND;
        if IsIconic(h) != 0 {
            ShowWindow(h, SW_RESTORE);
        } else {
            ShowWindow(h, SW_SHOW);
        }
        SetForegroundWindow(h);
    }
}

#[cfg(not(windows))]
pub fn bring_hwnd_to_front(_hwnd: isize) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_open_url_allows_only_http_and_https() {
        assert_eq!(
            validate_open_url(" https://www.youtube.com/watch?v=jNQXAC9IVRw ").unwrap(),
            "https://www.youtube.com/watch?v=jNQXAC9IVRw"
        );
        assert!(validate_open_url("http://example.com").is_ok());

        for rejected in [
            "",
            "   ",
            "file:///C:/Windows/System32/cmd.exe",
            r"C:\Windows\notepad.exe",
            r"\\attacker\share\payload.exe",
            "javascript:alert(1)",
            "yt-browser://open?url=https://youtu.be/abc",
            "https://",
        ] {
            assert!(
                validate_open_url(rejected).is_err(),
                "must reject unsafe URL: {rejected}"
            );
        }
    }

    /// PM-01: 再起動予約後は 1 回だけ起動され、スロットが消費されて 2 回目は no-op になる。
    #[test]
    fn pending_restart_spawns_once_after_schedule_and_clears_slot() {
        let slot = Mutex::new(None);
        let mut spawned: Vec<PathBuf> = Vec::new();

        // 未予約時は起動しない
        let ran = spawn_pending_restart_with(&slot, |exe| {
            spawned.push(exe.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert!(!ran);
        assert!(spawned.is_empty());

        // 現実行ファイルを予約して 1 回だけ起動
        let current = std::env::current_exe().unwrap();
        schedule_pending_restart(&slot, current.clone()).unwrap();
        let ran = spawn_pending_restart_with(&slot, |exe| {
            spawned.push(exe.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert!(ran);
        assert_eq!(spawned, vec![current]);

        // 2 回目はスロット消費済みのため起動しない
        let ran_again = spawn_pending_restart_with(&slot, |exe| {
            spawned.push(exe.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert!(!ran_again);
        assert_eq!(spawned.len(), 1);
    }

    /// PM-02: 存在しない実行ファイルは予約を拒否し、起動失敗時はスロットを消費したうえで `Err` を返す。
    #[test]
    fn pending_restart_rejects_missing_exe_and_propagates_spawn_error() {
        let slot = Mutex::new(None);
        let missing = PathBuf::from(r"C:\nonexistent-ytb-gpui-test\missing-app.exe");
        assert!(schedule_pending_restart(&slot, missing).is_err());
        assert!(schedule_pending_restart(&slot, PathBuf::new()).is_err());

        // 拒否された予約はスロットへ残らない
        let ran = spawn_pending_restart_with(&slot, |_| Ok(())).unwrap();
        assert!(!ran);

        // spawner 失敗時は Err を返し、スロットも消費済みになる
        let current = std::env::current_exe().unwrap();
        schedule_pending_restart(&slot, current).unwrap();
        let err = spawn_pending_restart_with(&slot, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected spawn error",
            ))
        })
        .unwrap_err();
        assert!(err.contains("再起動プロセスの起動に失敗しました"));

        let ran_after_err = spawn_pending_restart_with(&slot, |_| Ok(())).unwrap();
        assert!(!ran_after_err);
    }
}
