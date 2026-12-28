# AGENTS.md

このリポジトリで作業するエージェントと開発者への規約。

## コードとテストを実装の正とする

- アプリが何をするかの正はコードとテストとする。このリポジトリでは開発ルール、コーディング規約、恒久不変条件だけを管理する。
- 要件定義、決定記録、設計、実装計画、実装履歴、検証手順、リリース運用手順は別管理のプライベートドキュメントリポジトリで管理する。このリポジトリのファイル、コミット、PR 本文にはその場所や URL を書かない。
- 過去の設計文書や計画文書とコードが矛盾する場合は、どちらを正とするか確認を求める。

## 変更は PR 経由

- 変更はすべて PR で出し、既定ブランチへの直接 push はしない。
- ブランチ名は `<type>/<短いスラッグ>`（例: `feat/...`、`fix/...`、`refactor/...`、`chore/...`）を標準とする。

## 言語と文体

- コミットメッセージ、PR のタイトルと本文、docs、コードコメントは日本語で書く。
- コード中の識別子は英語とする。
- docs の日本語は日本語技術文書スキル（`japanese-tech-writing`）の規範に従う。

## 秘密情報

- 認証情報やトークンをコードや文書、コミット、ログに平文で書かない。
- YouTube のアカウント連携や OAuth 認証は持たない。Twitch のみ、最小読み取り権限 `user:read:follows` 固定の任意 OAuth 2.0（Device Code Grant、Client Secret 不要）に対応する。
- ユーザーが任意設定する外部 API キー（`youtube.api_key` 等）および Twitch 連携設定（`twitch.client_id`・トークン等）はローカル保護 12 キーに含めてエクスポート除外およびインポート時ローカル保持とする。SQLite 保管時は `ENCRYPTED_LOCAL_SETTINGS` 対象（4 キー）を Windows DPAPI で暗号化して `settings://changed` イベント送出時に伏せ字化し、URL クエリへ載せず機微ヘッダ（`X-Goog-Api-Key`・`Authorization`・`Client-Id`）または Twitch OAuth 2.0 の POST フォームボディで送信し、診断出力で伏せ字化する。

## 実装上の恒久ルール

- Rust コードベース（`crates/ytb-core/src/`・`crates/ytb-gpui/src/`）の依存方向は「上位層 → ドメイン層 → 下位共有層」の 3 層一方向とし、`ytb-core` の UI 非依存と同一ドメイン内を含む循環依存禁止を維持する（`python scripts/check_consistency.py` の C-07 (rust-cycles) / `scripts/rust_cycle_check.py` で機械検証する）。
- 依存更新時は共有クレートのメジャー版分裂を `cargo tree -d` で確認する。
- `.gitignore` へ外部キャッシュディレクトリを追加するときは `scripts/_consistency/docs_and_syntax.py` の `SKIP_DIR_NAMES` にも同時追加する。

## 不変条件と検証ゲート

- モジュール固有の詳細な不変条件は `.agents/invariants.json` と `scripts/check_consistency.py` で管理し、`AGENTS.md` へ個別関数名やレビュープロンプト定型文を追記しない。
- push 前に `python scripts/ci_changes.py --local-base origin/main --run` と `python scripts/check_consistency.py` を実行して全チェックを通す。
