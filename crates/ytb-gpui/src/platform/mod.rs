//! Windows OS 連携代替 7 種（`opener`, `clipboard`, `dialog`, `process`,
//! `single-instance`, `deep-link`, `notification`）およびデータパス・モニター列挙。

pub mod deep_link;
pub mod notification;
pub mod paths;
pub mod single_instance;

use std::path::{Path, PathBuf};

use gpui::{App, ClipboardItem, PathPromptOptions};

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

/// 現在の実行ファイルでアプリを再起動する（`tauri-plugin-process` 代替）。
pub fn restart_self(cx: &mut App) -> Result<(), String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("実行ファイルパスを取得できません: {e}"))?;
    std::process::Command::new(exe)
        .spawn()
        .map_err(|e| format!("再起動プロセスの起動に失敗しました: {e}"))?;
    cx.quit();
    Ok(())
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
}
