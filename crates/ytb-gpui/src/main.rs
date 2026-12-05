// Windows のリリースビルドで余計なコンソールウィンドウを出さないための指定。削除しないこと
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // Chrome の Native Messaging ホストとして起動されたときは GPUI を組まずに応答して終わる
    if ytb_core::native_host::is_host_invocation(std::env::args()) {
        std::process::exit(ytb_core::native_host::run_host());
    }
    ytb_gpui::run();
}
