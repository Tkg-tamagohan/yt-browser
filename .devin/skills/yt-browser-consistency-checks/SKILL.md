---
name: yt-browser-consistency-checks
description: yt-browser の scripts/check_consistency.py を拡張・修正する手順。check 関数と Findings の構造、main() への登録、正常系と改竄ネガティブテストによる検証、Windows cp932 環境でのエンコーディング注意を扱う。コードと開発資産の静的整合チェックを追加・調整するときに使用する。
---

# check_consistency.py の拡張

`scripts/check_consistency.py` はコード、テスト、CI 定義、残存開発資産の静的整合を機械チェックする検出器で、CI（`.github/workflows/ci.yml` の consistency ジョブ）とローカルの双方から実行される。
依存は Python 標準ライブラリのみで、新しい整合チェックはこのスクリプトに足す。

## 出力と終了コードの規約

- 各 check 関数は `Findings` を返し、`f.ok` / `f.warn` / `f.error` で結果を積む。
- チェックごとの最悪レベルが `[OK]` / `[WARN]` / `[ERROR]` として表示され、ERROR が 1 件でもあれば終了コード 1 になる。
- `[WARN]` は意図済みのベースライン（現状を把握したいが違反ではないもの）に使い、CI を止めない。
- 「ズレを直すかどうか」の判定は人が行う前提で、検出器は差分の報告に留める。

## チェックの追加手順

1. `check_xxx() -> Findings` 関数を実装する。
   対象はリポジトリ内のコード、テスト、CI 定義、開発資産に限定する。
   移管済みの要件・設計・計画文書を入力に取ってはならない。
2. `main()` の `checks` に `("C-NN (<slug>): 名前", check_xxx())`（例: `C-01 (gpui-i18n)`〜`C-08 (dev-assets)`）として登録する。
   内部実装は責務に応じて `scripts/_consistency/` 配下のモジュールへ配置し、`scripts/check_consistency.py` から再エクスポートする。
3. 正常系を実行して期待どおり `[OK]` が出ることと終了コード 0 を確認する。
4. 対象ファイルを一時的に改竄し、想定の `[ERROR]`（または `[WARN]`）が出ることを確認してから復帰する。
   新チェックはこの改竄ネガティブテストを抜くと、実効性のない（何も検出しない）検出器を見逃しうる。
5. `scripts/test_consistency.py`（C-07 (rust-cycles) 関連は `scripts/test_rust_cycle_check.py`）にフィクスチャベースの単体テストを追加する。

## Windows cp932 環境での注意

このリポジトリの開発機は Windows で、Python のデフォルトエンコーディングが cp932 になりうる。

- スクリプト内のファイル読み書きは `read_text` / `write_text` に `encoding="utf-8"` を明示する。
  省略すると日本語を含むファイルの読み取りで `UnicodeDecodeError` になる（`bump_version.py` で実害があった）。
- 標準出力に `[]` 外の文字（例: `→`）を出すと cp932 のコンソールで `UnicodeEncodeError` になる。
  出力は ASCII に留めるか、実行側で `PYTHONUTF8=1`（または `PYTHONIOENCODING=utf-8`）を立てる。

## CI との関係

`consistency` ジョブは `py_compile`・`unittest discover -s scripts -p "test_*.py"`・`check_consistency.py`・`bump_version.py --check`・Chrome 拡張の `node --check` / `node --test` を実行する。
チェックを追加して CI を常時赤くしないよう、意図的な現状のずれは `[WARN]` に落とす設計にする。

## `.agents/invariants.json` 追加・改訂時のチェックリスト

`.agents/invariants.json` へ質問エントリを追加または改訂するときは、`C-08 (dev-assets)` の構造・閾値・`EXCEPT` 整合検査を通したうえで、次の 4 点を確認する。

1. **`EXCEPT '-' lines` の整合記載**: `NOT removed '-' lines` や `ignoring removed '-' lines` 等の削除行除外を書く場合は、保護対象ガードの単独削除（`-U3` 含む）を見落とさないよう、`instructions` と `criteria.true_description` の双方に `EXCEPT '-' lines`（または `except '-' deletions`）による削除例外を一致させて記載し、`criteria.false_description` には矛盾する無条件の削除行除外を書かない（言及する場合は `EXCEPT` 句に従う旨を明記する）。
2. **同一ファイル内の未変更遠隔ハンク除外**: 除外範囲に未変更別ファイルだけでなく同一ファイル内の未変更遠隔関数・ハンク（`untouched distant functions/hunks in the same file`）を三者で明記する。
3. **`path_globs` 横断照合と識別子修飾・実在確認**: `path_globs` が一致する全ファイルを `rg` で横断検索し、同名別層ラッパーと対象メソッドの同期・非同期呼び出し元を洗い出す。
   対象・許容リスト・`EXCEPT` 句の Rust 関数名・メソッド名は原則として `Type::member` または `file.rs::Symbol` で修飾して `C-08` の ERROR 検査網へ載せる（非修飾の `snake_case()` および `self.snake_case()` 呼び出し形は `C-08` が WARN 先行で補助検出するが、他レシーバの `.method()`・括弧なしの散文表現・ローカル変数名は既知の設計限界としてすり抜け得る）。
4. **合成差分による陽性・陰性検証**: `-U15` の標準差分に加え、代表的な保護ガードの単独削除（`-U3`）での陽性判定、および同一ファイル遠隔ハンクや同名別層ラッパー変更での陰性判定を検証する。
