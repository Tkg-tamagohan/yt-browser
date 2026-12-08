//! Windows 向けビルド時にアプリケーションアイコン（ID 1）とバージョン情報（`VS_VERSION_INFO`）を
//! 実行ファイルリソースへ埋め込む。
//!
//! `gpui` の `windows-manifest` feature が既に `1 RT_MANIFEST` を埋め込むため、
//! 本スクリプトでは `RT_MANIFEST` を記述せず `CVT1100` 重複エラーを回避する。

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "windows" {
        #[cfg(target_os = "windows")]
        windows_res::embed();
    }
}

#[cfg(target_os = "windows")]
mod windows_res {
    use std::path::PathBuf;

    fn parse_version_quad(version: &str) -> (u16, u16, u16, u16) {
        let core = version.split(['-', '+']).next().unwrap_or(version);
        let mut parts = core.split('.').map(|p| p.parse::<u16>().unwrap_or(0));
        let major = parts.next().unwrap_or(0);
        let minor = parts.next().unwrap_or(0);
        let patch = parts.next().unwrap_or(0);
        let build = parts.next().unwrap_or(0);
        (major, minor, patch, build)
    }

    pub(super) fn embed() {
        let manifest_dir =
            PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR 未設定"));
        let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR 未設定"));
        let icon_path = manifest_dir.join("assets").join("icon.ico");
        assert!(
            icon_path.is_file(),
            "アプリケーションアイコンが見つかりません: {}",
            icon_path.display()
        );

        let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
        let (major, minor, patch, build) = parse_version_quad(&version);
        let icon_rc_path = icon_path.to_string_lossy().replace('\\', "/");

        // gpui 0.2.2 の WindowsPlatform::load_icon は整数リソース ID 1（PCWSTR(1)）を読み込むため、
        // IDI_ICON を 1 として定義し、RT_MANIFEST は重複回避のため含めない。
        let rc_content = format!(
            r#"#pragma code_page(65001)
#define IDI_ICON 1

IDI_ICON ICON "{icon_rc_path}"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},{build}
PRODUCTVERSION {major},{minor},{patch},{build}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName", "Tkg-tamagohan\0"
            VALUE "FileDescription", "yt-browser\0"
            VALUE "FileVersion", "{version}\0"
            VALUE "InternalName", "yt-browser-gpui\0"
            VALUE "LegalCopyright", "Copyright (c) Tkg-tamagohan\0"
            VALUE "OriginalFilename", "yt-browser-gpui.exe\0"
            VALUE "ProductName", "yt-browser\0"
            VALUE "ProductVersion", "{version}\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
        );

        let rc_path = out_dir.join("ytb_gpui_app.rc");
        std::fs::write(&rc_path, rc_content)
            .expect("Windows リソース定義（.rc）の書き出しに失敗しました");

        embed_resource::compile(&rc_path, embed_resource::NONE)
            .manifest_required()
            .expect("Windows リソース（アイコン・バージョン情報）の埋め込みに失敗しました");
    }
}
