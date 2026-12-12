//! 描画・HDR・HW デコード・D3D11 ゼロコピーの結合テストスイート。

mod common;

use std::sync::Mutex;

// Linux CI (Mesa llvmpipe) では同一プロセス内で複数スレッドが wgpu/Vulkan インスタンスを
// 並行生成・破棄すると SIGSEGV を起こすことがあるため、ヘッドレス GPU テストを直列化する。
pub(crate) static GPU_TEST_LOCK: Mutex<()> = Mutex::new(());

#[path = "it_render_hdr_gpu/hdr.rs"]
mod hdr;
#[path = "it_render_hdr_gpu/hwdecode.rs"]
mod hwdecode;
#[path = "it_render_hdr_gpu/pipeline.rs"]
mod pipeline;
#[path = "it_render_hdr_gpu/zero_copy.rs"]
mod zero_copy;
