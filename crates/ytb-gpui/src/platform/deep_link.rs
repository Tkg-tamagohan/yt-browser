//! Windows `yt-browser://` カスタムスキーム登録（`windows-registry` 利用）。

use std::path::Path;

/// 登録する URL スキーム名。
pub const URL_SCHEME: &str = "yt-browser";

/// レジストリの `shell\open\command` 用コマンド文字列を組み立てる。
pub fn format_open_command(exe_path: &Path) -> String {
    format!("\"{}\" \"%1\"", exe_path.display())
}

/// `HKCU\Software\Classes\yt-browser` へ現在の実行ファイルを冪等登録する。
///
/// 既に同一のコマンド文字列が登録されている場合は書き込みを行わない。
#[cfg(windows)]
pub fn register_url_scheme_idempotent(exe_path: &Path) -> Result<bool, String> {
    let base_subkey = format!(r"Software\Classes\{URL_SCHEME}");
    let cmd_subkey = format!(r"{base_subkey}\shell\open\command");
    let expected_cmd = format_open_command(exe_path);

    if let Ok(existing_cmd) = windows_registry::CURRENT_USER
        .open(&cmd_subkey)
        .and_then(|k| k.get_string(""))
    {
        if existing_cmd == expected_cmd {
            return Ok(false);
        }
    }

    let base_key = windows_registry::CURRENT_USER
        .create(&base_subkey)
        .map_err(|e| format!("レジストリキー作成失敗 ({base_subkey}): {e}"))?;
    base_key
        .set_string("", "URL:yt-browser Protocol")
        .map_err(|e| format!("スキーム説明の設定失敗: {e}"))?;
    base_key
        .set_string("URL Protocol", "")
        .map_err(|e| format!("URL Protocol 値の設定失敗: {e}"))?;

    let cmd_key = windows_registry::CURRENT_USER
        .create(&cmd_subkey)
        .map_err(|e| format!("コマンドキー作成失敗 ({cmd_subkey}): {e}"))?;
    cmd_key
        .set_string("", &expected_cmd)
        .map_err(|e| format!("起動コマンド設定失敗: {e}"))?;

    Ok(true)
}

#[cfg(not(windows))]
pub fn register_url_scheme_idempotent(_exe_path: &Path) -> Result<bool, String> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_open_command_quotes_exe_and_arg() {
        let cmd = format_open_command(Path::new(
            r"C:\Program Files\yt-browser\yt-browser-gpui.exe",
        ));
        assert_eq!(
            cmd,
            r#""C:\Program Files\yt-browser\yt-browser-gpui.exe" "%1""#
        );
    }
}
