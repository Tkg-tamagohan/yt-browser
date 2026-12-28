# yt-browser

同梱の Rust メディアワーカー `ytb-player` による軽量な再生（設定から外部 `mpv` へ切替可能）と、ローカル完結の購読、履歴、NG 管理を一体化した YouTube と Twitch 対応の専用ブラウザ（専ブラ）。
現在の配布対象 OS は Windows 10 / 11（GPUI ネイティブ版）で、macOS は対象外。Linux 配布は将来の Linux GPUI トラックで再追加予定。

## 主な機能

- 動画再生：YouTube と Twitch（ライブ配信、アーカイブ VOD、クリップ）の複数インスタンス同時再生、常時最前面の枠なし再生窓（上端ホバーメニュー、8 方向比率固定リサイズ、右クリック一時停止、再生窓キーボード操作、狭幅時の `JumpToLive` 赤ドット表示）、コマ送り、ループ、A-B リピート、スクリーンショット、字幕選択、概要欄、ブックマーク、SponsorBlock スキップとシークバー区間表示、リンクコピー
- キューと連続再生：一時キューとプレイリストごとのキューを DB に永続化し、再起動後は停止状態で復元して複数キューを同時に連続再生できる
- 購読フィード：チャンネル RSS のポーリング、カテゴリ分けと並べ替え、サービス絞り込み（YouTube または Twitch）、未読管理、自動既読、新着通知、チャンネル別表示と過去動画（`/shorts` 含む）のバックフィル（`@handle` 購読は任意 API キー設定時に公式 API を優先し、上限時や未設定時は yt-dlp へ自動フォールバック）
  設定画面での Twitch 任意 OAuth 2.0 接続時は公式 Helix API による Twitch 購読、配信検知、アーカイブ VOD 取得、フォロー中チャンネル一括取り込みを利用できる
- 検索と関連動画：キーワード検索（任意 API キー設定時は公式 API を優先し、上限時や未設定時は yt-dlp へ自動フォールバック）、InnerTube の関連動画、予約済みライブ配信の待機と開始時の自動再生（YouTube は任意 API キー設定時に公式 API 優先、Twitch は OAuth 接続時に公式 Helix API 経由）
- フィルタ：チャンネルブロックと、対象（`video_desc` 含む）と方式（部分一致、正規表現、ハイライト）を選べる NG フィルタ、NG ユーザーの専用管理
- ライブチャット：YouTube ライブチャットと終了済み配信のリプレイ同期、Twitch ライブ配信の匿名 IRC ライブチャット（NG フィルタ、ハイライト、ポップアップ窓、終了時自動クローズを共用）
- ライブラリ：視聴履歴（レジューム、検索とページング）、お気に入り、あとで見る、プレイリスト（取り込みと差分同期と並べ替え、任意 API キー設定時は公式 API 優先）、サービス絞り込み、ライブラリ横断検索、視聴統計
- 調整：再生バックエンド（既定は同梱 `ytb-player`、設定で外部 `mpv` へ切替可能）、Windows SMTC 連携（`player.smtc`、`ytb-player` のみ）、画質、再生窓の初期位置とサイズ、一括整列、起動ディスプレイ、初期速度と音量、HDR と mpv 引数、HW デコード（AMD Radeon RX 7800 XT と Adrenalin `26.12.1` の AV1 複数窓ちらつき時は `mpv.hwdec` を `no` へ切替）、音声出力先、テーマ、表示密度、UI フォント、一覧幅、日英 UI 切替、Twitch 任意 OAuth 連携
- 外部連携：ブラウザ拡張（Chrome や Edge などの Chromium 系）からの YouTube と Twitch の起動、再生位置引き継ぎ（YouTube 動画と Twitch VOD）、キューやプレイリストへの追加、`yt-browser://` スキーム、Native Messaging
- 更新と保守：Windows NSIS 版の GitHub Releases 自動更新（minisign 署名検証）、設定や購読のエクスポートとインポート、DB メンテナンス、診断情報 zip エクスポート、通知履歴

機能ごとの詳細および既知の制限は [docs/features.md](docs/features.md) を参照。

## 開発環境

- Rust（stable、1.101 以降。`.cargo/config.toml` の `global-min-publish-age` および `Cargo.toml` の `profile.release.trim-paths` 適用に必要）
- Python 3.10+（整合チェック・ビルド補助スクリプト用、標準ライブラリのみ）
- Node.js 24+（Chrome 拡張 `extension/shared.test.js` の `node --test`・`node --check` 実行用、npm 依存なし）
- 実行依存：`yt-dlp` と `deno`
  `yt-dlp` は「設定 `ytdlp.path` → 同梱リソース → アプリ管理ディレクトリ → PATH」の 4 段、`deno` は「設定 `deno.path` → アプリ管理ディレクトリ → PATH」の 3 段で解決する。
  いずれも初回セットアップや設定画面の「診断」節からアプリ管理ディレクトリへ自動導入（SHA-256 検証付き）でき、`winget` 等によるシステム導入も使える。
  Windows 配布物には既定の再生ワーカー `ytb-player.exe` と FFmpeg 9.1 LGPLv3 共有 DLL 群を同梱するため、外部 `mpv` の導入は不要（設定で `mpv` バックエンドを選ぶ場合のみ外部 `mpv` が必要）
- ソースビルド依存（`ytb-player`）：LLVM（`LIBCLANG_PATH`）および `python scripts/download_ffmpeg.py` で取得する FFmpeg 9.1 LGPLv3 共有ライブラリ（詳細は [docs/ffmpeg-lgpl.md](docs/ffmpeg-lgpl.md) を参照）
- インストーラ生成（任意）：NSIS（`makensis`）

```powershell
cargo run -p ytb-gpui --bin yt-browser                       # 開発起動
cargo test --workspace --locked                              # ワークスペース単体テスト
cargo clippy --workspace --all-targets --locked -- -D warnings
python scripts/ci_changes.py --local-base origin/main --run  # 差分連動ローカル検証
```

## 技術スタック

| 層 | 採用 |
|---|---|
| コア | Rust + Tokio（`crates/ytb-core`） |
| シェル / UI | GPUI（`crates/ytb-gpui`、Windows ネイティブ） |
| 再生 | 同梱 `ytb-player`（`crates/ytb-player`、FFmpeg 9.1 LGPLv3 動的リンク、JSON IPC 制御。設定から外部 `mpv` へ切替可能） |
| ストリーム解決と検索フォールバック | yt-dlp 子プロセス |
| チャット、関連動画、概要欄、メタ補完 | InnerTube クライアント（自前、安定層のみとし、キーワード検索、概要欄やメタ補完、ハンドル解決、プレイリスト取り込みは任意 API キー設定時に YouTube Data API v3 を優先） |
| DB | SQLite（rusqlite、WAL） |
| 配布と自動更新 | 自前 Windows NSIS インストーラ（`installer/yt-browser.nsi`、`yt-browser.exe` と `ytb-player.exe` と FFmpeg 9.1 LGPLv3 共有 DLL 群と `licenses\` を同梱）+ 4 点 Authenticode 署名 + minisign 署名検証 |

## yt-dlp まわりの運用メモ

- `yt-dlp` の解決順は「設定 `ytdlp.path` → 同梱リソース → アプリ管理ディレクトリ → PATH」の 4 段とする。
  配布物には `yt-dlp` を同梱しないため、アプリ管理導入またはシステムインストールを使う。
- YouTube 解読のため `yt-dlp` が外部 JS ランタイムを要求する環境がある。
  `deno` の解決順は「設定 `deno.path` → アプリ管理ディレクトリ → PATH」の 3 段とし、アプリ管理ディレクトリまたは `deno.path` で解決したときは `--js-runtimes deno:<絶対パス>` で明示伝達する。
- PO Token を要求される環境では、設定 `ytdlp.po_token`（設定画面の「依存コマンド」節）で値を `yt-dlp` 呼び出しへ伝達できる。
  Windows では SQLite 保管時に DPAPI で暗号化される。
  `yt-dlp` 側の手順（`--cookies` や外部プロバイダ）の利用も引き続き可能である（bot 判定の回避手順は [docs/user-guide.md](docs/user-guide.md) の「bot 判定の回避（cookies.txt）」を参照）。
- アプリ内の「yt-dlp 更新」ボタンは、アプリ管理ディレクトリの `yt-dlp` なら検証付き再導入を実行し、それ以外のパスでは `yt-dlp -U` を呼ぶ。
  システム管理のパスでは権限不足で失敗し得る。

## 文書

| 文書 | 内容 |
|---|---|
| [docs/user-guide.md](docs/user-guide.md) | 導入方法と使い方（エンドユーザー向け） |
| [docs/features.md](docs/features.md) | 現在の機能構成の一覧 |
| [docs/ffmpeg-lgpl.md](docs/ffmpeg-lgpl.md) | FFmpeg 9.1 LGPLv3 共有ビルドの構成と配布要件 |

## ライセンス

`yt-browser` 本体および `ytb-player` は MIT License。
UI 基盤の `gpui` および `gpui_platform` などの Apache-2.0 依存クレートを含むサードパーティクレートは、各クレートのライセンスに従って利用している。
Windows 配布インストーラに同梱する FFmpeg 9.1 共有 DLL 群は未改変の LGPLv3 ビルドであり、`$INSTDIR\licenses\` へ MIT、LGPLv3、基礎となる GPLv3、Apache-2.0 の各条文原本、FFmpeg のビルド構成と対応ソース入手先、サードパーティライセンス一覧の 7 ファイルを同梱する。
共有 DLL には自社署名やアプリ側ハッシュ固定検証を付けず、同一 ABI の共有 DLL への差し替えを阻害しない。
