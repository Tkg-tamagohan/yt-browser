---
name: yt-browser-release
description: yt-browser のリリース作成とバージョン更新の手順。bump_version.py による 5 ファイル（7 箇所、ytb-player を含む）一括更新（Windows では出力文字化け防止のため PYTHONUTF8=1 を推奨）、バンプ PR、マージコミットへのタグ push、公開後の資産と latest.json の署名確認を扱う。リリースを作成またはバージョンを更新するときに使用する。詳細な運用手順は別管理のプライベートドキュメントリポジトリで管理する。
---

# リリースの作成

詳細な運用手順、秘密鍵の登録、updater の動作前提は別管理のプライベートドキュメントリポジトリで管理する。
本スキルは公開リポジトリ内で完結する流れの概略と、実作業で詰まった点だけを載せる。

## 流れ

1. リリースブランチを切る（`chore/release-X.Y.Z`）。
2. バージョンを一括更新する。

```bash
PYTHONUTF8=1 python scripts/bump_version.py 0.15.0
PYTHONUTF8=1 python scripts/bump_version.py --check   # 7 箇所の整合確認
```

`bump_version.py` のファイル読み書き自体はすべて `encoding="utf-8"` を指定済みのため読み込み失敗は起きないが、Windows の cp932 環境では標準出力やログの日本語表示の文字化けを防ぐため `PYTHONUTF8=1` を付けて実行する。
対象は `crates/ytb-core/Cargo.toml`、`crates/ytb-gpui/Cargo.toml`、`crates/ytb-player/Cargo.toml`、`Cargo.lock`（`ytb-core`・`ytb-gpui`・`ytb-player`）、`extension/manifest.json` の 5 ファイル（7 箇所）。

3. バンプを PR にして CI パス後にマージする（このリポジトリは変更をすべて PR 経由にする規約）。
4. main の**マージコミット**にタグを打って push する（軽量タグが既存運用）。

```bash
git checkout main && git pull
git tag v0.15.0 && git push origin v0.15.0
```

`v*` タグ push で release ワークフローが起動し、Windows GPUI ビルド・NSIS 梱包・Authenticode 署名・minisign 署名、`latest.json` 生成、ドラフト作成、アセット添付、公開まで自動で進む。

## 公開後の確認

```bash
gh release view v0.15.0 --json assets --jq '.assets[].name'
```

期待する資産は Windows NSIS セットアップ exe（`yt-browser_<version>_x64-setup.exe`）、Chrome 拡張 zip（`yt-browser-extension-<tag>.zip`）、`latest.json`。
署名は `latest.json` の `platforms.windows-x86_64.signature` に埋め込まれる。
実物をダウンロードして `version` と `signature` があるか確認する。

```bash
gh release download v0.15.0 -p latest.json -R <owner>/<repo> --clobber
```
