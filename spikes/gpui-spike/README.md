# gpui-spike (Phase 4-0 Go/No-Go スパイク)

親 Issue #255 / 子 Issue #258 の Phase 4-0（Go/No-Go スパイク）用に構築した独立 Cargo パッケージです。
既存 `src-tauri/` とは非干渉で、Phase 4-1 の正式 Cargo workspace 移行時に削除する前提です。

## 構成

- デフォルト構成: `gpui = "=0.2.2"`（`default-features = false, features = ["font-kit", "windows-manifest"]`）単体 + `EntityInputHandler` 実装
- 比較構成 (`--features with-component`): 上記に `gpui-component = "=0.5.1"` を追加

## ビルドと起動（Windows）

```powershell
# gpui 単体（最小構成）
cargo run --manifest-path spikes/gpui-spike/Cargo.toml --release

# gpui-component 比較構成
cargo run --manifest-path spikes/gpui-spike/Cargo.toml --release --features with-component
```

## 定量計測（M1 / M3 / M7・クリーンビルド時間）

```powershell
python spikes/gpui-spike/bench_spike.py
```

- `--bench-first-frame`: 初回フレーム描画完了時に `FIRST_FRAME_MS=<ms>` を出力して終了（M3 用）
- `--bench-idle-sec <N>`: 起動後に `<N>` 秒待機してから終了（M7 用）
