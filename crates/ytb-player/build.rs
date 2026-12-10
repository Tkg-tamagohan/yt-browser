//! Windows ターゲット向け HLSL シェーダ事前コンパイルスクリプト。
//! ビルド時に `D3DCompile` で DXBC (`*.cso`) を生成して `$OUT_DIR` へ出力し、
//! 実行時に `d3dcompiler_47.dll` を一切ロードしない構成を維持する。

fn main() {
    println!("cargo:rerun-if-changed=src/shaders/yuv.hlsl");
    println!("cargo:rerun-if-changed=build.rs");

    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        windows_shader_compile::compile_all();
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
        compile_entry(&source, "ps_main", "ps_5_0", "yuv_ps.cso");
        compile_entry(&source, "ps_main_array", "ps_5_0", "yuv_ps_array.cso");
        compile_entry(&source, "cs_peak_main", "cs_5_0", "hdr_peak_cs.cso");
        compile_entry(
            &source,
            "cs_peak_array_main",
            "cs_5_0",
            "hdr_peak_array_cs.cso",
        );
    }
}
