# scripts/

開発・リリース補助スクリプトの置き場。Python スクリプトはいずれも Python 3.10+ の標準ライブラリのみで動き、外部パッケージは要らない。

## スクリプト一覧

| スクリプト | 用途 |
|------------|------|
| `check_consistency.py` | コードと残存開発資産の静的整合チェック（CI の consistency ジョブと同一） |
| `rust_cycle_check.py` | Rust モジュールの 3 層逆参照とファイル分割を含む循環依存の静的検査（C-07: rust-cycles） |
| `ci_changes.py` | 二層 CI の領域別判定（`changes` ジョブ）およびローカル差分検証（`--local-base`） |
| `bump_version.py` | バージョン 5 ファイル（7 箇所）の一括更新（リリース準備用・`--expect-tag` でタグ照合） |
| `make_latest_json.py` | リリースワークフローの `latest.json` 生成（`windows-x86_64` NSIS 向け） |
| `verify_release.py` | リリース公開直前の `dist/`・`latest.json`・拡張 zip 検証（`release.yml`） |
| `sign_windows.ps1` | `build_and_sign_windows.ps1` および NSIS `!uninstfinalize` から呼ぶ Windows Authenticode 署名・監査記録（PowerShell 5.1） |
| `sign_minisign.ps1` | 既存 `TAURI_SIGNING_PRIVATE_KEY` 互換の minisign 署名（Base64 `.sig`）生成（PowerShell 5.1） |
| `verify_windows_signature.ps1` | Windows 実行ファイル・捕捉済み本体／ワーカー／アンインストーラの 4 点 Authenticode 署名とタイムスタンプ検証（PowerShell 5.1） |
| `build_and_sign_windows.ps1` | `release.yml` の Windows GPUI + ytb-player ビルド・NSIS 梱包・4 点 Authenticode 署名・検証・minisign 署名（PowerShell 5.1） |
| `build_local_native.ps1` | ローカル端末特化（`-C target-cpu=native`、`release-local`、任意 PGO）で `ytb-gpui` / `ytb-player` をビルドする補助スクリプト（`YTB_TWITCH_CLIENT_ID` の `.env.local` や `.env` からの補完と復元に対応、PowerShell 5.1） |
| `cleanup_windows_signing.ps1` | `release.yml` の保険クリーンアップ（一時領域と証明書ストア掃討、PowerShell 5.1） |
| `test_windows_signing_ci.ps1` | `ci.yml` の Windows 署名補助スクリプト群テスト（構文・BOM・正常/異常系、PowerShell 5.1） |
| `test_ci_changes.py` | `ci_changes.py`・ワークフロー・不変条件契約の `unittest` 単体テスト（CI の consistency / windows ジョブで実行） |
| `test_release_and_signing.py` | バージョン更新・リリース検証・Windows 署名契約・FFmpeg 取得の `unittest` 単体テスト |
| `test_consistency.py` | `check_consistency.py`（C-07: rust-cycles 以外）の `unittest` 単体テスト |
| `test_rust_cycle_check.py` | `rust_cycle_check.py`（C-07: rust-cycles）の `unittest` 単体テスト |
| `test_bench_baseline.py` | `bench_baseline.py` の `unittest` 単体テスト |
| `bench_baseline.py` | GPUI リリースバイナリの定量指標（M1〜M7）ベースライン計測ハーネス（`YB_PERF_LOG=1` 対応） |
| `download_ffmpeg.py` | `ytb-player` 向け FFmpeg 9.1 LGPL 共有ビルドの固定 URL・SHA-256 取得・LGPL 構成検査と CI キャッシュキー出力 |
| `prepare_windows_licenses.py` | Windows NSIS インストーラの `$INSTDIR\licenses\` 同梱文書 7 ファイル（MIT、LGPLv3、GPLv3、Apache-2.0、FFmpeg 構成とソース案内、サードパーティ一覧）生成 |

## `YTB_TWITCH_CLIENT_ID` のビルド時注入

`yt-browser` はコンパイル時環境変数 `YTB_TWITCH_CLIENT_ID` を既定の公開 Client ID として参照します。
`release.yml` では Windows の本番ビルドおよび DryRun ビルドの両ステップへ Repository Secret `YTB_TWITCH_CLIENT_ID` を `env:` 経由で渡し、`scripts/build_and_sign_windows.ps1` はその値を消去せず `cargo build` へ引き継ぎます。

ローカルビルド補助スクリプト `scripts/build_local_native.ps1` は既存の環境変数 `YTB_TWITCH_CLIENT_ID` を最優先します。
環境変数が未設定（または空白のみ）の場合に限り、リポジトリ直下の `.env.local`、次点で `.env`（いずれも `.gitignore` 除外済み）から `YTB_TWITCH_CLIENT_ID=...` を読み込んでビルド中だけ設定し、終了時に `finally` ブロックで元の状態へ復元します。
どちらのスクリプトも値はログへ出力せず、設定済みか未設定かの状態（ローカル補助は読込元を含む）だけを表示する仕組みです。

## ローカル検証の標準実行

```powershell
$env:PYTHONUTF8="1"; $env:PYTHONIOENCODING="utf-8"
python scripts/ci_changes.py --local-base origin/main --plan
python scripts/ci_changes.py --local-base origin/main --run
```
