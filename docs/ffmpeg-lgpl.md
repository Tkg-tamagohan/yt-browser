# FFmpeg LGPL shared 構成

`ytb-player` は FFmpeg を static link せず、LGPL shared build を動的に利用する。
FFmpeg 9.1 系の公開ビルド（`FFmpeg-Builds`）を月末保持タグの固定 URL と SHA-256 で取得する。

## 固定成果物

固定リリースタグは `autobuild-2026-11-30-12-45` である（月末最終ビルドのため 2 年間保持対象）。

| OS | asset | SHA-256 |
| --- | --- | --- |
| Windows | `ffmpeg-n9.1-7-gb19b76de55-win64-lgpl-shared-9.1.zip` | `6a8af335105d39a89a4314b03d913e5e2d37a54301ba3c88e9d4a02b04fdced7` |
| Linux | `ffmpeg-n9.1-7-gb19b76de55-linux64-lgpl-shared-9.1.tar.xz` | `aa4a7da5ba80ffa819dd4eed785a40a5b3e28b513d72e48670208ec8f2afbbfc` |

取得スクリプトは `scripts/download_ffmpeg.py` である。
スクリプトは月末保持タグの検証、`YTB_FFMPEG_BASE_URL`（任意、指定時は `https://` のみ）経由のミラー取得、アーカイブの SHA-256 検証、`ffmpeg -version` の configure 文字列検査を行う。
`--enable-gpl` または `--enable-nonfree` があれば失敗とする。
`--enable-shared` と shared library の実在も確認する。
ピン留め済みの `FFmpeg-Builds` 9.1 共有ビルドには `--enable-version3` が含まれるため、実ライセンスは **LGPLv3** となる。

`git worktree` 環境では、同一リポジトリの親ワークツリーに SHA-256 が完全一致する `.ffmpeg-cache/<os>/ffmpeg` が存在すれば、ダウンロードを行わずに複製して検査する。
ローカル検証時は `--reuse-env-ffmpeg-dir` と環境変数 `FFMPEG_DIR` により既存ディレクトリを再利用できる（`GITHUB_ACTIONS=true` では無効）。
この場合も LGPL shared 検査を実行し、未ピン留めバイナリが署名リリースへ混入しないよう `ytb-ffmpeg-manifest.json` は書き出さない。

## 更新手順

1. `FFmpeg-Builds` の release から、2 年間保持される月末最終ビルド（`autobuild-YYYY-MM-<月末日>-*`）の `n9.1-*` `lgpl-shared` asset を選ぶ。`latest` や 14 日間で削除される通常の日次タグは `scripts/download_ffmpeg.py` が拒否する。
2. 対応する checksums から SHA-256 を取得する。
3. `scripts/download_ffmpeg.py`、この文書、および `scripts/test_release_and_signing.py` のリリースタグ、URL、asset 名、SHA-256 を同時に更新する。
4. Ubuntu（`ubuntu-26.04`）と Windows の CI で LGPL 構成検査とデコードテストを通す。

## 配布時に必要な物

配布版では FFmpeg の LGPLv3 条文および基礎となる GPLv3 条文、`ytb-player` のライセンス、主要 crate のライセンス、FFmpeg ビルド構成と対応ソースコード入手先を同梱または提示する。
また、エンドユーザーによる同一 ABI の共有 DLL 差し替えを阻害しない構成を維持する。
