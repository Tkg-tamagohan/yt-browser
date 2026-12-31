---
name: yt-browser-pre-push-verification
description: yt-browser で push・PR 作成・CI 赤対応・自己レビューをするときの検証ゲートと再発防止集。CI 各ジョブ相当のローカル検証コマンド、「最終検証の後に編集しない」順序規則、実機検証用の一時変更を安全に戻す手順、過去の指摘パターンを扱う。push 前の確認、CI 赤の修正、レビュー指摘への対応に使う。
---

# push 前検証ゲートと再発防止

## CI が実際に走らせるもの（= ローカル検証ゲート）

`.github/workflows/ci.yml` は二層 CI 構成をとる。`pull_request`（第 1 層）では `changes` ジョブ（`scripts/ci_changes.py`）が変更ファイルとクレート逆依存から 6 フラグ（`run_rustfmt`・`run_rust`・`run_windows`・`run_windows_gpui`・`run_windows_signing`・`run_player`）を判定して必要なジョブ・スコープのみ実行し、`push`（`main`）・`merge_group`・`workflow_dispatch`・差分取得不能時（第 2 層統合ゲート）では全 6 フラグ `true` のフルスイートを実行する。必須チェック `CI`（`ci-status`）が全ジョブ結果を集約する。

- `consistency`（常時実行）: `python3 -W error -m py_compile`（`scripts/` 配下 `rglob("*.py")` の再帰列挙）、
  `python3 -W error -m unittest discover -s scripts -p "test_*.py" -v`、
  `python3 scripts/check_consistency.py`、
  `python3 scripts/bump_version.py --check`、
  `extension/*.js` の個別 `node --check`、および `node --test extension/shared.test.js`
- `rustfmt`（`run_rustfmt`）: `cargo fmt --all --check`
- `rust`（`run_rust`・Ubuntu）: `cargo clippy -p ytb-core --all-targets --locked -- -D warnings`、`cargo test -p ytb-core --locked`
- `windows`（`run_windows`）: `cargo clippy -p ytb-core -p ytb-gpui --all-targets --locked -- -D warnings`、`cargo test -p ytb-core -p ytb-gpui --locked`（`run_windows_gpui`）、`scripts\test_windows_signing_ci.ps1`（`run_windows_signing`）、および Windows 厳格警告 `python -W error -m unittest discover -s scripts -p "test_*.py" -v`（`run_windows` 時常時実行）
- `player`（`run_player`）: `cargo clippy -p ytb-player --locked --all-targets -- -D warnings` および `cargo test -p ytb-player --locked <引数>`（PR 時は `ci_changes.py --player-test-args` のサブセット、統合ゲート時は `--all-targets`。ローカル実行時は `scripts/ci_changes.py` が `FFMPEG_DIR` 等を自動注入）

### 標準のローカル検証手順（`scripts/ci_changes.py`）

push 前（最後の編集のあと）は `scripts/ci_changes.py` を使う。CI と同じ判定ロジックで作業ツリー・インデックス・未追跡ファイルの 3 系統差分を収集し、対象コマンドの計画・実行と Markdown 証跡サマリ出力まで一括で行う。

```powershell
$env:PYTHONUTF8="1"; $env:PYTHONIOENCODING="utf-8"
# 実行計画のみ確認する
python scripts/ci_changes.py --local-base origin/main --plan
# 変更スコープの検証を実行する（通常の push 前ゲート）
python scripts/ci_changes.py --local-base origin/main --run
# 変更差分にかかわらずフルスイートを実行する（第 2 層統合ゲート相当）
python scripts/ci_changes.py --local-base origin/main --full --run
```

### 個別切り分け用の手動実行手順（PowerShell 5.1 向け）

- 通常は `scripts/ci_changes.py --local-base origin/main --run` を推奨する（`.github/workflows/ci.yml` と同じく `-p ytb-core -p ytb-gpui` と `-p ytb-player` を分離して判定と実行を行い、`FFMPEG_DIR` 等も自動注入する）。
- PowerShell 5.1 は外部コマンド引数中のワイルドカードを展開しないため、`py_compile` は `python -W error -m py_compile (Get-ChildItem -Recurse scripts\*.py).FullName` として展開済みパスを渡す。
- `scripts\test_windows_signing_ci.ps1` は Windows SDK（`C:\Program Files (x86)\Windows Kits\10\bin` 配下の `*\x64\signtool.exe`）を要求し、見つからない環境では失敗する。
- 負荷やビルドロックの競合および計測揺れを避けるため、同一ホスト上で `scripts/ci_changes.py --run`、`cargo build`、`cargo test`、ベンチマークを同時並列で起動しない。

```powershell
$env:PYTHONUTF8="1"; $env:PYTHONIOENCODING="utf-8"
cargo fmt --all --check; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo clippy -p ytb-core -p ytb-gpui --all-targets --locked -- -D warnings; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo test -p ytb-core -p ytb-gpui --locked; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
# ytb-player を変更した場合のみ個別実行する（FFMPEG_DIR や LIBCLANG_PATH 等の設定が必要）
# cargo clippy -p ytb-player --locked --all-targets -- -D warnings; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
# cargo test -p ytb-player --locked --all-targets; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
& powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File 'scripts\test_windows_signing_ci.ps1'; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
node --test extension/shared.test.js; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
python -W error -m py_compile (Get-ChildItem -Recurse scripts\*.py).FullName; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
python -W error -m unittest discover -s scripts -p "test_*.py" -v; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
python scripts/check_consistency.py; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
python scripts/bump_version.py --check
```

## 順序規則: 最終検証の後に編集しない

**編集・生成・revert → 検証ゲート → コミット** の順を固定し、検証を通したあとの状態からはファイルを一切いじらない。
後片付け（一時変更の revert 含む）は検証の前に済ませる。

## スクリプト生成ファイルは最後に formatter へ通す

スクリプト経由で新規 `.rs` 等を作ったときは、必ず `cargo fmt --all` を実行してから検証ゲートへ進む。

## レビューで潰れた再発パターン

コード実装・レビュー時に確認する:

- `rusqlite` の `query_row` 結果に `.ok()` や `.unwrap_or(default)` を付けて「行無し」を判定しない。行無し以外の DB エラーまで握り潰すため、`OptionalExtension::optional()?` で `None` のみを既定値へ倒す
- 文字列フィールドに長さ上限を掛けるときは、タイトルだけでなく `channel_title`・`thumbnail_url` など全テキストへ適用する
- メタ補完のような補助処理の失敗で主操作（キュー追加など）を落とさない。補完はフォールバックして続行し、主操作側の失敗だけをエラー通知する
- `chrome.runtime.sendMessage` の直後に `window.close()` すると送信側コンテキスト消滅でメッセージが落ちうる。後始末は送出のコールバックで行う

## CI 赤の初動

- `gh run list --branch <branch>` で対象 run を特定する。
  `gh run view --log-failed` は in_progress 中に使えないため、`gh run view <id> --json jobs` で失敗ジョブ名を掴んでから `gh api repos/{owner}/{repo}/actions/jobs/<job_id>/logs` でログを取る
- consistency ジョブのログは UTF-8 前提。ローカル再現も `PYTHONUTF8=1` で行う
