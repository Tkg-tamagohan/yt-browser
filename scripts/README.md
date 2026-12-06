# scripts/

開発・リリース補助スクリプトの置き場。いずれも Python 3.10+ の標準
ライブラリのみで動き、外部パッケージは要らない。

## スクリプト一覧

| スクリプト | 用途 |
|------------|------|
| `check_consistency.py` | コードと残存開発資産の静的整合チェック（CI の consistency ジョブと同一） |
| `rust_cycle_check.py` | Rust モジュールの 3 層逆参照とファイル分割を含む循環依存の静的検査（check 19） |
| `ci_changes.py` | 二層 CI の領域別判定（`changes` ジョブ）およびローカル差分検証（`--local-base`） |
| `bump_version.py` | バージョン 4 箇所の一括更新（リリース準備用・`--expect-tag` でタグ照合） |
| `make_latest_json.py` | リリースワークフローの `latest.json` 生成 |
| `verify_release.py` | リリース公開直前の `dist/`・`latest.json`・拡張 zip 検証（`release.yml`） |
| `sign_windows.ps1` | Tauri `signCommand` 経由で Windows 実行ファイルへ Authenticode 署名・監査記録する補助（PowerShell 5.1） |
| `verify_windows_signature.ps1` | Windows 実行ファイル・捕捉済みアンインストーラの Authenticode 署名とタイムスタンプを検証する補助（PowerShell 5.1） |
| `build_and_sign_windows.ps1` | `release.yml` の Windows 署名ビルド・証明書ライフサイクル管理・検証の実行補助（PowerShell 5.1） |
| `cleanup_windows_signing.ps1` | `release.yml` の保険クリーンアップ（一時領域と証明書ストア掃討、PowerShell 5.1） |
| `test_windows_signing_ci.ps1` | `ci.yml` の Windows 署名補助スクリプト群テスト（構文・BOM・正常/異常系、PowerShell 5.1） |
| `test_scripts.py` | 上記スクリプト群の `unittest` 単体テスト（CI の consistency ジョブで実行） |
| `cdp_client.py` | CDP（Chrome DevTools Protocol）の薄いクライアント |
| `e2e_dev.py` | CDP 付き隔離 dev インスタンスの起動補助 |
| `e2e_smoke.py` | dev インスタンスへの DOM smoke チェック |
| `bench_baseline.py` | Phase 0〜3 の定量指標（M1〜M7）ベースライン計測ハーネス（`YB_PERF_LOG=1` 対応） |

## CDP 検証基盤

WebView2 は `--remote-debugging-port` 付きで起動すると CDP エンドポイントを
開き、`Runtime.evaluate` による DOM 評価・操作注入・イベント注入が
できる。過去フェーズの実機検証で都度使っていた手順を資産化したもの。

対象は Windows / WebView2 の dev ビルドを前提とする。

### 分離の考え方

本番インストールと同居させるため、dev インスタンスは次の 2 点を分離する。
`e2e_dev.py` が両方を自動で行う。

1. **identifier の分離**：`tauri dev --config <JSON>` で identifier を
   `io.github.tkg-tamagohan.yt-browser-dev` に差し替える。データ
   ディレクトリと single-instance の排他範囲が本番と分かれる
   （dev 専用の空 DB で起動する）
2. **Native Messaging 登録の抑制**：開発ビルドも既定では起動時にホスト定義を
   自己登録する（最後に起動したバイナリのパスが有効になる）。抑制しないとホスト定義が dev バイナリを指し、本番側の
   拡張連携が壊れるため、`e2e_dev.py` はデバッグビルド限定で環境変数
   `YB_DEV_NO_NM=1` を渡して登録処理をスキップする（ソースファイルは
   書き換えない）

### 手順

```sh
# 1. CDP 付き dev インスタンスの起動（このターミナルは占有される）
python scripts/e2e_dev.py                # 既定 port 9222
python scripts/e2e_dev.py --dry-run      # 実施内容の確認だけ

# 2. 別ターミナルで smoke チェック
python scripts/e2e_smoke.py              # SMK-NN の結果表を出す

# 3. 任意の CDP 操作（同じく別ターミナル）
python scripts/cdp_client.py --list-targets
python scripts/cdp_client.py --eval "document.title"
python scripts/cdp_client.py --eval "document.querySelectorAll('ul.item-list > li').length"
python scripts/cdp_client.py --emit-open-url "https://www.youtube.com/watch?v=<ID>"
python scripts/cdp_client.py --emit-queue-url "https://www.youtube.com/watch?v=<ID>"

# 4. 終了：e2e_dev.py のターミナルで Ctrl+C
#    dev プロセスを止める
```

`--emit-open-url` / `--emit-queue-url` は `app://open_url` イベントの注入で、
OS 経由の deep link を通さずに deep link 受信経路全体（イベント →
`deeplink.svelte.ts` の振り分け）を動かせる。動画 URL は再生が走るため、
画面反映だけ見たいときはプレイリスト URL などを使う。

複数の page ターゲットがある環境では `--url-match localhost:1420` で
本体窓を指定する。

### 一時変更と設定ファイルの扱い

Native Messaging の登録抑止（環境変数 `YB_DEV_NO_NM=1`）および
identifier の差し替え（`--config` の一時 JSON 経由）はどちらも
リポジトリ管理下のソースや設定ファイルを書き換えない。

### 再マウント検知など発展的な使い方

`cdp_client.py` の `CdpSession` は `Runtime.enable` 後のイベントを
`events` キューへ溜める。`Runtime.evaluate` で DOM スナップショットや
MutationObserver の仕掛けを入れれば、リマウント（DOM 差分）監視や
長期観察にも使える。`e2e_smoke.py` は例外イベントの収集例にもなっている。

### 暫定解釈と既知の制限

- `cdp_client.py` のモック CDP サーバ単体検証および `e2e_dev.py` と `e2e_smoke.py` の引数やエラーパス検証に加え、Windows WebView2 dev インスタンスでの起動、`e2e_smoke.py`（9 項目）、および `cdp_client.py` による操作観測を実機確認済み。
  ただし Linux（WebKitGTK）は対象外であり、CI 環境での実アプリ実行も未組み込み
- `--emit-open-url` で使う `seq` は `Date.now()` を採用した暫定解釈。
  フロント側は `seq` で配送重複を除くだけなので衝突しない大きな値で足りる
- イベント注入は `core:event:default`（capabilities の `core:default`
  同梱）の emit 権限に依存する。権限が変わったら注入経路も見直す
- smoke の DOM セレクタは現行 UI 構造に合わせた暫定解釈。画面構造を
  変えたら `e2e_smoke.py` の `PAGE_CHECKS` を更新する
- dev identifier のデータディレクトリは初回が空のため、初回起動では
  セットアップウィザードのオーバーレイが出る想定。smoke は
  DOM 参照のみなので閉じなくても動くが、画面を目視するときは閉じる
- Linux の WebKitGTK では CDP ではなく WebKit インスペクタの経路が別に
  要るため本基盤の対象外とする
