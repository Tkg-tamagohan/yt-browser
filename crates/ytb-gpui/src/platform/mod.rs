//! Windows OS 連携代替 7 種（`opener`, `clipboard`, `dialog`, `process`,
//! `single-instance`, `deep-link`, `notification`）およびデータパス・モニター列挙。

pub mod deep_link;
pub mod notification;
pub mod paths;
pub mod single_instance;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use gpui::{App, ClipboardItem, PathPromptOptions};

/// NSIS インストーラ起動引数（サイレント `/S` + Tauri NSIS 互換 `/UPDATE` + 自動再起動 `/R`）。
pub const NSIS_UPDATE_ARGS: &[&str] = &["/S", "/UPDATE", "/R"];

/// 終了クリーンアップ（単一インスタンス Mutex 解放後）に起動する予約種別（再起動と更新の相互排他）。
#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingExitLaunch {
    #[cfg_attr(not(test), allow(dead_code))]
    Restart(PathBuf),
    Installer(PathBuf),
}

/// 単一インスタンス Mutex 解放後に起動する終了後プロセス予約スロット。
static PENDING_EXIT_LAUNCH: Mutex<Option<PendingExitLaunch>> = Mutex::new(None);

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
#[allow(dead_code)]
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

fn validate_installer_exe(exe: &Path) -> Result<(), String> {
    validate_restart_exe(exe)?;
    let is_exe = exe
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return Err(format!(
            "更新インストーラの拡張子が .exe ではありません: {}",
            exe.display()
        ));
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
fn schedule_pending_restart(
    slot: &Mutex<Option<PendingExitLaunch>>,
    exe: PathBuf,
) -> Result<(), String> {
    validate_restart_exe(&exe)?;
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(guard.as_ref(), Some(PendingExitLaunch::Installer(_))) {
        return Err("更新インストーラの起動が予約されているため再起動を予約できません".to_string());
    }
    *guard = Some(PendingExitLaunch::Restart(exe));
    Ok(())
}

fn schedule_pending_installer(
    slot: &Mutex<Option<PendingExitLaunch>>,
    installer: PathBuf,
) -> Result<(), String> {
    validate_installer_exe(&installer)?;
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(guard.as_ref(), Some(PendingExitLaunch::Restart(_))) {
        return Err("アプリ再起動が予約されているため更新インストーラを予約できません".to_string());
    }
    *guard = Some(PendingExitLaunch::Installer(installer));
    Ok(())
}

fn spawn_pending_restart_with<F>(
    slot: &Mutex<Option<PendingExitLaunch>>,
    spawner: F,
) -> Result<bool, String>
where
    F: FnOnce(&Path) -> std::io::Result<()>,
{
    let pending = {
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(guard.as_ref(), Some(PendingExitLaunch::Restart(_))) {
            match guard.take() {
                Some(PendingExitLaunch::Restart(exe)) => Some(exe),
                _ => None,
            }
        } else {
            None
        }
    };
    let Some(exe) = pending else {
        return Ok(false);
    };
    spawner(&exe).map_err(|e| format!("再起動プロセスの起動に失敗しました: {e}"))?;
    Ok(true)
}

fn spawn_pending_installer_with<F>(
    slot: &Mutex<Option<PendingExitLaunch>>,
    spawner: F,
) -> Result<bool, String>
where
    F: FnOnce(&Path, &[&str]) -> std::io::Result<()>,
{
    let pending = {
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(guard.as_ref(), Some(PendingExitLaunch::Installer(_))) {
            match guard.take() {
                Some(PendingExitLaunch::Installer(exe)) => Some(exe),
                _ => None,
            }
        } else {
            None
        }
    };
    let Some(exe) = pending else {
        return Ok(false);
    };
    spawner(&exe, NSIS_UPDATE_ARGS)
        .map_err(|e| format!("更新インストーラの起動に失敗しました: {e}"))?;
    Ok(true)
}

/// 現在の実行ファイルでアプリを再起動する（`tauri-plugin-process` 代替）。
///
/// 単一インスタンス Mutex 解放前に子プロセスを起動すると既存インスタンスへ転送されて
/// 即終了する競合が起きるため、ここでは実行パスを検証・予約して `cx.quit()` のみを呼び、
/// 終了クリーンアップで Mutex 解放後に [`spawn_pending_restart_if_requested`] が起動する。
#[allow(dead_code)]
pub fn restart_self(cx: &mut App) -> Result<(), String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("実行ファイルパスを取得できません: {e}"))?;
    schedule_pending_restart(&PENDING_EXIT_LAUNCH, exe)?;
    cx.quit();
    Ok(())
}

/// [`restart_self`] により予約された再起動プロセスを単一インスタンス解放後に起動する。
///
/// 未予約なら `Ok(false)`、起動に成功した場合は `Ok(true)` を返す。
pub fn spawn_pending_restart_if_requested() -> Result<bool, String> {
    spawn_pending_restart_with(&PENDING_EXIT_LAUNCH, |exe| {
        std::process::Command::new(exe).spawn().map(|_| ())
    })
}

/// 署名検証済み NSIS インストーラの終了後起動を予約し、アプリを終了する。
///
/// 単一インスタンス Mutex と自身の実行ファイルロックを確実に解放してから
/// インストーラを起動するため、ここではパス検証・予約と `cx.quit()` のみを行い、
/// 終了クリーンアップで [`spawn_pending_installer_if_requested`] が `/S /UPDATE /R` 付きで起動する。
pub fn schedule_pending_installer_and_quit(installer: PathBuf, cx: &mut App) -> Result<(), String> {
    schedule_pending_installer(&PENDING_EXIT_LAUNCH, installer)?;
    cx.quit();
    Ok(())
}

/// 予約された署名検証済み NSIS インストーラを単一インスタンス解放後に `/S /UPDATE /R` 付きで起動する。
///
/// 未予約なら `Ok(false)`、起動に成功した場合は `Ok(true)` を返す。
pub fn spawn_pending_installer_if_requested() -> Result<bool, String> {
    spawn_pending_installer_with(&PENDING_EXIT_LAUNCH, |exe, args| {
        std::process::Command::new(exe)
            .args(args)
            .spawn()
            .map(|_| ())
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

    /// `EnumDisplayMonitors` コールバック。各モニターのデバイス名を収集する。
    ///
    /// # Safety
    ///
    /// `EnumDisplayMonitors` から同一スレッド上で同期呼び出しされ、`lparam` は呼び出し元の
    /// `&mut names`（非 null・適切アライン・列挙完了まで生存）を指すこと。
    unsafe extern "system" fn enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        // SAFETY: `lparam` は呼び出し元の `&mut names`（非 null・適切アライン・列挙完了まで生存）であり、
        // `EnumDisplayMonitors` の同期逐次呼び出しのため可変参照の競合は起きない。
        let names = unsafe { &mut *(lparam as *mut Vec<Option<String>>) };
        // SAFETY: `MONITORINFOEXW` は Win32 の POD C 構造体であり全ビット 0 初期化が有効。
        let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `hmonitor` は `EnumDisplayMonitors` が列挙した有効ハンドル、
        // `&mut info.monitorInfo` は `cbSize` 設定済みの書き込み先ポインタ。
        if unsafe { GetMonitorInfoW(hmonitor, &mut info.monitorInfo as *mut _) } != 0 {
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
    // SAFETY: `enum_proc` は `MONITORENUMPROC` 規約を満たし、`&mut names` は
    // `EnumDisplayMonitors` が同期的に返るまでスタック上で有効かつ他から参照されない。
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

/// 接続中モニターの詳細一覧（位置・サイズ・プライマリ）を Win32 API で列挙する（再生窓整列用）。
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

    /// `EnumDisplayMonitors` コールバック。各モニターの位置・サイズ・プライマリ属性を収集する。
    ///
    /// # Safety
    ///
    /// `EnumDisplayMonitors` から同一スレッド上で同期呼び出しされ、`lparam` は呼び出し元の
    /// `&mut list`（非 null・適切アライン・列挙完了まで生存）を指すこと。
    unsafe extern "system" fn enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        // SAFETY: `lparam` は呼び出し元の `&mut list`（非 null・適切アライン・列挙完了まで生存）であり、
        // `EnumDisplayMonitors` の同期逐次呼び出しのため可変参照の競合は起きない。
        let list = unsafe { &mut *(lparam as *mut Vec<ytb_core::model::MonitorInfo>) };
        let index = list.len() as u32;
        // SAFETY: `MONITORINFOEXW` は Win32 の POD C 構造体であり全ビット 0 初期化が有効。
        let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `hmonitor` は `EnumDisplayMonitors` が列挙した有効ハンドル、
        // `&mut info.monitorInfo` は `cbSize` 設定済みの書き込み先ポインタ。
        if unsafe { GetMonitorInfoW(hmonitor, &mut info.monitorInfo as *mut _) } != 0 {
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
    // SAFETY: `enum_proc` は `MONITORENUMPROC` 規約を満たし、`&mut list` は
    // `EnumDisplayMonitors` が同期的に返るまでスタック上で有効かつ他から参照されない。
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

/// 指定ネイティブ窓 ID（Windows では HWND）が現在表示中のモニター情報（解像度全体）を返す。
/// 最小化中は `GetWindowPlacement` の復元矩形から元モニターを特定し、無効なハンドルは `None`。
#[cfg(windows)]
pub fn monitor_for_window_id(window_id: u64) -> Option<ytb_core::model::MonitorInfo> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromRect, MonitorFromWindow, MONITORINFOEXW,
        MONITOR_DEFAULTTONEAREST,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowPlacement, IsIconic, IsWindow, WINDOWPLACEMENT,
    };

    const MONITORINFOF_PRIMARY: u32 = 1;

    if window_id == 0 {
        return None;
    }
    let hwnd = window_id as usize as HWND;
    // SAFETY: `hwnd` は非 null 確認済みであり、`IsWindow` は無効ハンドルに対しても安全に 0 を返す読み取り専用 API。
    if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 {
        return None;
    }

    // SAFETY: `hwnd` は直前の `IsWindow` で存在確認済みのウィンドウハンドル。
    let hmonitor = if unsafe { IsIconic(hwnd) } != 0 {
        // SAFETY: `WINDOWPLACEMENT` は Win32 の POD C 構造体であり全ビット 0 初期化が有効。
        let mut wp: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
        wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        // SAFETY: `hwnd` は有効確認済み、`&mut wp` は `length` 設定済みの有効な書き込み先。
        if unsafe { GetWindowPlacement(hwnd, &mut wp) } != 0 {
            // SAFETY: `&wp.rcNormalPosition` は直前で初期化された有効な `RECT` 参照。戻り値 `HMONITOR` は解放不要。
            unsafe { MonitorFromRect(&wp.rcNormalPosition, MONITOR_DEFAULTTONEAREST) }
        } else {
            // SAFETY: `hwnd` は存在確認済み。戻り値 `HMONITOR` は OS 共有ハンドルで解放不要。
            unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }
        }
    } else {
        // SAFETY: `hwnd` は存在確認済み。戻り値 `HMONITOR` は OS 共有ハンドルで解放不要。
        unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }
    };
    if hmonitor.is_null() {
        return None;
    }

    // SAFETY: `MONITORINFOEXW` は Win32 の POD C 構造体であり全ビット 0 初期化が有効。
    let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `hmonitor` は非 null 確認済み、`&mut info.monitorInfo` は `cbSize` に
    // `MONITORINFOEXW` サイズを設定した先頭フィールドへの有効な可変ポインタ。
    if unsafe { GetMonitorInfoW(hmonitor, &mut info.monitorInfo as *mut _) } == 0 {
        return None;
    }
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
    if width == 0 || height == 0 {
        return None;
    }
    Some(ytb_core::model::MonitorInfo {
        name: if name.is_empty() { None } else { Some(name) },
        index: 0,
        x: r.left,
        y: r.top,
        width,
        height,
        primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
    })
}

#[cfg(not(windows))]
pub fn monitor_for_window_id(_window_id: u64) -> Option<ytb_core::model::MonitorInfo> {
    None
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

    /// `EnumWindows` コールバック。自プロセス所有かつタイトル一致のウィンドウを検索する。
    ///
    /// # Safety
    ///
    /// `EnumWindows` から同一スレッド上で同期呼び出しされ、`lparam` は呼び出し元の
    /// `&mut state`（非 null・適切アライン・列挙完了まで生存）を指すこと。
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` は呼び出し元の `&mut state`（非 null・適切アライン・列挙完了まで生存）であり、
        // `EnumWindows` の同期逐次呼び出しのため可変参照の競合は起きない。
        let state = unsafe { &mut *(lparam as *mut Search<'_>) };
        let mut pid: u32 = 0;
        // SAFETY: `hwnd` は `EnumWindows` が列挙したハンドル、`&mut pid` は有効な出力先。
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if pid != state.pid {
            return 1;
        }
        // SAFETY: `hwnd` は `EnumWindows` が列挙したハンドル（タイトル長の読み取り照会のみ）。
        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return 1;
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        // SAFETY: `hwnd` は有効ハンドル、`buf` は NUL 終端分を含め `len + 1` 要素確保済みの書き込み先。
        let written = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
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
    // SAFETY: `enum_proc` は `WNDENUMPROC` 規約を満たし、`&mut state` は
    // `EnumWindows` が同期的に返るまでスタック上で有効かつ他から参照されない。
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
    // SAFETY: `hwnd` は非 0 確認済みのウィンドウハンドル。`SetWindowPos` は無効ハンドルに対しても
    // 0 を返して安全に失敗し、ハンドル所有権や呼び出し側メモリを変更しない。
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
    // SAFETY: `hwnd` は非 0 確認済みのウィンドウハンドル。`IsIconic` / `ShowWindow` /
    // `SetForegroundWindow` はハンドル所有権を変更せず、無効ハンドルでも安全に失敗する。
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

/// 実行ファイル埋め込みアイコン（`IDI_ICON = 1`）を指定ウィンドウの `ICON_BIG` / `ICON_SMALL` へ適用する。
///
/// `gpui 0.3.0` は `WNDCLASSW.hIcon` へ ID 1 を自動ロードするが、16x16 タイトルバー用
/// `ICON_SMALL` を明示適用することでタスクバー・タイトルバー双方を最適解像度で表示する。
#[cfg(windows)]
pub fn apply_app_icon_to_hwnd(hwnd: isize) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, LoadImageW, SendMessageW, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_SHARED,
        SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, WM_SETICON,
    };

    if hwnd == 0 {
        return;
    }
    // SAFETY: `GetModuleHandleW(NULL)` は現モジュールの不変ハンドル（解放不要）を返し、
    // `LoadImageW(..., LR_SHARED)` は OS 共有のアイコンハンドルを返すため `DestroyIcon` 不要。
    // `SendMessageW(WM_SETICON)` は非 0 確認済みの `hwnd` へアイコン参照を渡すのみで安全。
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        if hinst.is_null() {
            return;
        }
        let h = hwnd as HWND;
        let icon_res_id = std::ptr::without_provenance::<u16>(1);
        let big_w = GetSystemMetrics(SM_CXICON);
        let big_h = GetSystemMetrics(SM_CYICON);
        let big_icon = LoadImageW(hinst, icon_res_id, IMAGE_ICON, big_w, big_h, LR_SHARED);
        if !big_icon.is_null() {
            SendMessageW(h, WM_SETICON, ICON_BIG as WPARAM, big_icon as LPARAM);
        }
        let sm_w = GetSystemMetrics(SM_CXSMICON);
        let sm_h = GetSystemMetrics(SM_CYSMICON);
        let sm_icon = LoadImageW(hinst, icon_res_id, IMAGE_ICON, sm_w, sm_h, LR_SHARED);
        if !sm_icon.is_null() {
            SendMessageW(h, WM_SETICON, ICON_SMALL as WPARAM, sm_icon as LPARAM);
        }
    }
}

#[cfg(not(windows))]
pub fn apply_app_icon_to_hwnd(_hwnd: isize) {}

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

    /// PM-03: インストーラ予約後は `/S /UPDATE /R` 付きで 1 回だけ起動され、消費後は no-op になる。
    #[test]
    fn pending_installer_spawns_once_with_nsis_args_and_clears_slot() {
        let slot = Mutex::new(None);
        let mut launched: Vec<(PathBuf, Vec<String>)> = Vec::new();

        // 未予約時は起動しない
        assert!(!spawn_pending_installer_with(&slot, |_, _| Ok(())).unwrap());

        let current = std::env::current_exe().unwrap();
        schedule_pending_installer(&slot, current.clone()).unwrap();
        let ran = spawn_pending_installer_with(&slot, |exe, args| {
            launched.push((
                exe.to_path_buf(),
                args.iter().map(|s| (*s).to_string()).collect(),
            ));
            Ok(())
        })
        .unwrap();
        assert!(ran);
        assert_eq!(
            launched,
            vec![(
                current,
                vec!["/S".to_string(), "/UPDATE".to_string(), "/R".to_string()]
            )]
        );

        // 2 回目はスロット消費済み
        assert!(!spawn_pending_installer_with(&slot, |_, _| Ok(())).unwrap());
    }

    /// PM-04: 存在しないパス・空パス・非 `.exe` 拡張子の予約を拒否し、起動失敗時はスロット消費して Err を返す。
    #[test]
    fn pending_installer_validates_path_and_propagates_spawn_error() {
        let slot = Mutex::new(None);
        assert!(schedule_pending_installer(
            &slot,
            PathBuf::from(r"C:\nonexistent-ytb-gpui-test\missing-setup.exe")
        )
        .is_err());
        assert!(schedule_pending_installer(&slot, PathBuf::new()).is_err());

        // 存在するが .exe ではないファイルは拒否
        let non_exe =
            std::env::temp_dir().join(format!("ytb-gpui-non-exe-test-{}.txt", std::process::id()));
        std::fs::write(&non_exe, b"not an exe").unwrap();
        let non_exe_res = schedule_pending_installer(&slot, non_exe.clone());
        let _ = std::fs::remove_file(&non_exe);
        assert!(non_exe_res.is_err());
        assert!(!spawn_pending_installer_with(&slot, |_, _| Ok(())).unwrap());

        // spawner 失敗時は Err を返し、スロット消費済みになる
        let current = std::env::current_exe().unwrap();
        schedule_pending_installer(&slot, current).unwrap();
        let err = spawn_pending_installer_with(&slot, |_, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected installer spawn error",
            ))
        })
        .unwrap_err();
        assert!(err.contains("更新インストーラの起動に失敗しました"));
        assert!(!spawn_pending_installer_with(&slot, |_, _| Ok(())).unwrap());
    }

    /// PM-05: インストーラ予約と再起動予約は相互排他で、相手の予約を上書き・消費しない。
    #[test]
    fn pending_installer_and_restart_are_mutually_exclusive() {
        let slot = Mutex::new(None);
        let current = std::env::current_exe().unwrap();

        // インストーラ予約中に再起動予約を拒否し、restart 側 spawner は予約を消費しない
        schedule_pending_installer(&slot, current.clone()).unwrap();
        assert!(schedule_pending_restart(&slot, current.clone()).is_err());
        assert!(!spawn_pending_restart_with(&slot, |_| Ok(())).unwrap());
        assert!(spawn_pending_installer_with(&slot, |_, _| Ok(())).unwrap());

        // 再起動予約中にインストーラ予約を拒否し、installer 側 spawner は予約を消費しない
        schedule_pending_restart(&slot, current.clone()).unwrap();
        assert!(schedule_pending_installer(&slot, current).is_err());
        assert!(!spawn_pending_installer_with(&slot, |_, _| Ok(())).unwrap());
        assert!(spawn_pending_restart_with(&slot, |_| Ok(())).unwrap());
    }
}
