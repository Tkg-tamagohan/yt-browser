//! 既存 `windows-sys` を用いた Windows デスクトップ通知（新規外部クレート追加ゼロ）。
//!
//! `Shell_NotifyIconW`（`NIF_INFO` バルーン通知）を短命メッセージウィンドウ経由で送出する。

/// デスクトップ通知を 1 件送出する。
#[cfg(windows)]
pub fn show_notification(title: &str, body: &str) -> Result<(), String> {
    let title = title.to_string();
    let body = body.to_string();
    // UI スレッドや Tokio ワーカーをブロックしないよう短命スレッドで送出する
    std::thread::Builder::new()
        .name("ytb-win-notify".to_string())
        .spawn(move || {
            if let Err(e) = show_notification_sync(&title, &body) {
                tracing::warn!(error = %e, "Windows バルーン通知の送出に失敗");
            }
        })
        .map_err(|e| format!("通知スレッドの起動に失敗: {e}"))?;
    Ok(())
}

#[cfg(not(windows))]
pub fn show_notification(_title: &str, _body: &str) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
fn copy_wide_truncated(dst: &mut [u16], src: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let max_units = dst.len() - 1;
    let mut written = 0usize;
    for ch in src.chars() {
        let mut buf = [0u16; 2];
        let encoded = ch.encode_utf16(&mut buf);
        if written + encoded.len() > max_units {
            break;
        }
        dst[written..written + encoded.len()].copy_from_slice(encoded);
        written += encoded.len();
    }
}

#[cfg(windows)]
fn show_notification_sync(title: &str, body: &str) -> Result<(), String> {
    use std::time::Duration;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
        NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, LoadIconW, HWND_MESSAGE, IDI_APPLICATION,
    };

    let class_name: Vec<u16> = "STATIC\0".encode_utf16().collect();
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return Err(format!(
            "通知用メッセージウィンドウの作成に失敗: {}",
            std::io::Error::last_os_error()
        ));
    }

    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_TIP | NIF_INFO;
    nid.hIcon = unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) };
    nid.dwInfoFlags = NIIF_INFO;
    copy_wide_truncated(&mut nid.szTip, "yt-browser");
    copy_wide_truncated(&mut nid.szInfoTitle, title);
    copy_wide_truncated(&mut nid.szInfo, body);

    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
    if added == 0 {
        unsafe { DestroyWindow(hwnd) };
        return Err("Shell_NotifyIconW(NIM_ADD) に失敗".to_string());
    }

    // Windows 通知センターへ引き渡されたあとでトレイアイコン残骸を消す
    std::thread::sleep(Duration::from_secs(6));
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &nid);
        DestroyWindow(hwnd);
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn copy_wide_truncated_preserves_utf16_boundaries_and_null_terminator() {
        let mut buf = [0u16; 6];
        copy_wide_truncated(&mut buf, "あいうえお");
        assert_eq!(buf[5], 0);
        let decoded = String::from_utf16_lossy(&buf[..5]);
        assert_eq!(decoded, "あいうえお");

        let mut small = [0u16; 4];
        // サロゲートペア（😀 = 2 u16）が境界で分断されないことを確認
        copy_wide_truncated(&mut small, "a😀b");
        assert_eq!(small[3], 0);
        let decoded_small = String::from_utf16_lossy(&small[..3]);
        assert_eq!(decoded_small, "a😀");
    }
}
