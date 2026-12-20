//! ビルドスクリプト。
//! 1) 全 OS 共通で FFmpeg `av_log` の `va_list` 整形用 C shim をコンパイルする。
//! 2) Windows ターゲットでは `D3DCompile` で HLSL シェーダを DXBC (`*.cso`) へ事前コンパイルして
//!    `$OUT_DIR` へ出力し、実行時に `d3dcompiler_47.dll` を一切ロードしない構成を維持する。
//! 3) Windows ターゲットでは `embed-resource` でバージョン情報リソース（`VS_VERSION_INFO`）を実行ファイルへ埋め込む。

fn main() {
    println!("cargo:rerun-if-changed=src/shaders/yuv.hlsl");
    println!("cargo:rerun-if-changed=src/ffmpeg/av_log_shim.c");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    cc::Build::new()
        .file("src/ffmpeg/av_log_shim.c")
        .compile("ytb_av_log_shim");

    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        windows_shader_compile::compile_all();
        windows_res::embed();
    }
}

#[cfg(windows)]
mod windows_shader_compile {
    use std::ffi::CString;
    use std::path::PathBuf;

    use windows::core::PCSTR;
    use windows::Win32::Graphics::Direct3D::Fxc::{D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3};
    use windows::Win32::Graphics::Direct3D::ID3DBlob;

    fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
        // SAFETY: `blob` は `D3DCompile` が返した有効な COM `ID3DBlob` 参照であり、
        // `GetBufferPointer()` は `GetBufferSize()` バイト分の連続バッファを指す。
        // 戻り値スライスの寿命は `&ID3DBlob` に束縛されるため解放後参照は起きない。
        unsafe {
            let ptr = blob.GetBufferPointer() as *const u8;
            let len = blob.GetBufferSize();
            std::slice::from_raw_parts(ptr, len)
        }
    }

    fn compile_entry(source: &[u8], entry: &str, target: &str, out_name: &str) {
        let source_name = CString::new("yuv.hlsl").unwrap();
        let entry_c = CString::new(entry).unwrap();
        let target_c = CString::new(target).unwrap();
        let mut code_blob: Option<ID3DBlob> = None;
        let mut error_blob: Option<ID3DBlob> = None;
        // SAFETY: `source` は有効なスライスのポインタ・長さであり、`source_name`・`entry_c`・
        // `target_c` は NUL 終端済み `CString` として呼び出し完了まで生存する。
        // 出力 `code_blob`・`error_blob` は COM 所有権を `Option<ID3DBlob>` へ受け取り Drop で解放される。
        let result = unsafe {
            D3DCompile(
                source.as_ptr().cast(),
                source.len(),
                PCSTR(source_name.as_ptr().cast()),
                None,
                None,
                PCSTR(entry_c.as_ptr().cast()),
                PCSTR(target_c.as_ptr().cast()),
                D3DCOMPILE_OPTIMIZATION_LEVEL3,
                0,
                &mut code_blob,
                Some(&mut error_blob),
            )
        };
        if let Err(err) = result {
            let detail = error_blob
                .as_ref()
                .map(|blob| String::from_utf8_lossy(blob_bytes(blob)).into_owned())
                .unwrap_or_else(|| err.to_string());
            panic!("HLSL コンパイル失敗 ({entry} / {target}): {detail}");
        }
        let code = code_blob.expect("D3DCompile succeeded without bytecode blob");
        let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR not set"));
        std::fs::write(out_dir.join(out_name), blob_bytes(&code))
            .unwrap_or_else(|err| panic!("DXBC 書き出し失敗 ({out_name}): {err}"));
    }

    pub fn compile_all() {
        let source =
            std::fs::read("src/shaders/yuv.hlsl").expect("src/shaders/yuv.hlsl を読み込めません");
        compile_entry(&source, "vs_main", "vs_5_0", "yuv_vs.cso");
        compile_entry(&source, "ps_sdr", "ps_5_0", "yuv_ps_sdr.cso");
        compile_entry(&source, "ps_sdr_array", "ps_5_0", "yuv_ps_sdr_array.cso");
        compile_entry(
            &source,
            "ps_hdr_passthrough",
            "ps_5_0",
            "yuv_ps_hdr_passthrough.cso",
        );
        compile_entry(
            &source,
            "ps_hdr_passthrough_array",
            "ps_5_0",
            "yuv_ps_hdr_passthrough_array.cso",
        );
        compile_entry(
            &source,
            "ps_hdr_tonemap",
            "ps_5_0",
            "yuv_ps_hdr_tonemap.cso",
        );
        compile_entry(
            &source,
            "ps_hdr_tonemap_array",
            "ps_5_0",
            "yuv_ps_hdr_tonemap_array.cso",
        );
        compile_entry(&source, "cs_peak_main", "cs_5_0", "hdr_peak_cs.cso");
        compile_entry(
            &source,
            "cs_peak_array_main",
            "cs_5_0",
            "hdr_peak_array_cs.cso",
        );
        compile_entry(&source, "vs_overlay_main", "vs_5_0", "overlay_vs.cso");
        compile_entry(&source, "ps_overlay_main", "ps_5_0", "overlay_ps.cso");
    }
}

#[cfg(windows)]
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

    pub fn embed() {
        let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR not set"));
        let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
        let (major, minor, patch, build) = parse_version_quad(&version);

        let rc_content = format!(
            r#"#pragma code_page(65001)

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
            VALUE "FileDescription", "ytb-player\0"
            VALUE "FileVersion", "{version}\0"
            VALUE "InternalName", "ytb-player\0"
            VALUE "LegalCopyright", "Copyright (c) Tkg-tamagohan\0"
            VALUE "OriginalFilename", "ytb-player.exe\0"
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

        let rc_path = out_dir.join("ytb_player_version.rc");
        std::fs::write(&rc_path, rc_content)
            .expect("Windows リソース定義（.rc）の書き出しに失敗しました");

        embed_resource::compile(&rc_path, embed_resource::NONE)
            .manifest_required()
            .expect("Windows バージョン情報リソース（VS_VERSION_INFO）の埋め込みに失敗しました");
    }
}
