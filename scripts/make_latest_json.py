#!/usr/bin/env python3
"""updater の latest.json を生成する（FR-15、仕様決定 AB）。

対象は Windows x86_64 の NSIS インストーラ（`*-setup.exe`）のみ。
Linux 配布はいったん撤去し、将来の Linux GPUI トラックで再追加する。

tag は厳格な v<SemVer> 形式（ビルドメタデータ +... は非対応）を検証し、
latest.json の version には先頭の v を取り除いたセマンティックバージョンを入れる。
MSI は配布を廃止したため対象に含めない（仕様決定 AK）。
なお *.sig はこのスクリプトが署名文字列を読むためにだけ使い、
リリースアセットには添付しない（検証は manifest 内の signature で行う）。

使い方: make_latest_json.py <owner/repo> <tag> <dist_dir> > latest.json
"""

import json
import sys
import urllib.parse
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, NoReturn, Sequence

try:
    import verify_release
except ImportError:
    from scripts import verify_release

# updater 対象の成果物パターン → latest.json のプラットフォームキー
PLATFORMS = {
    "windows-x86_64": "*-setup.exe",
}


def fail(msg: str) -> NoReturn:
    sys.exit(f"latest.json 生成失敗: {msg}")


def build_manifest(
    repo: str,
    tag: str,
    dist: Path,
    pub_date: str | None = None,
) -> dict[str, Any]:
    """dist ディレクトリから latest.json 用の辞書を構築する。"""
    if not dist.is_dir():
        fail(f"成果物ディレクトリがありません: {dist}")

    if not isinstance(tag, str) or not tag.startswith("v"):
        fail(f"タグが不正です（先頭 v の SemVer が必要）: {tag!r}")
    version = tag[1:]
    if "+" in version:
        fail(f"タグのビルドメタデータ（+...）は非対応です: {tag!r}")
    if not verify_release.SEMVER_VERSION.fullmatch(version):
        fail(f"タグが厳格な SemVer 形式ではありません: {tag!r}")

    platforms: dict[str, dict[str, str]] = {}
    for key, pattern in PLATFORMS.items():
        bundles = sorted(dist.glob(pattern))
        if not bundles:
            fail(f"{key} の成果物が見つかりません: {pattern}")
        if len(bundles) > 1:
            names = ", ".join(b.name for b in bundles)
            fail(f"{key} の成果物が複数見つかりました: {names}")
        bundle = bundles[0]
        sig = bundle.with_name(bundle.name + ".sig")
        if not sig.is_file():
            fail(
                f"署名ファイルがありません: {sig.name}"
                "（TAURI_SIGNING_PRIVATE_KEY 未設定または署名失敗）"
            )
        signature = sig.read_text(encoding="utf-8").strip()
        if not signature:
            fail(f"署名ファイルが空です: {sig.name}")
        platforms[key] = {
            "signature": signature,
            "url": (
                f"https://github.com/{repo}/releases/download/{tag}/"
                f"{urllib.parse.quote(bundle.name)}"
            ),
        }

    return {
        # updater が比較するバージョンは semver なのでタグの v 接頭辞を外す
        "version": version,
        "notes": "",
        "pub_date": pub_date or datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "platforms": platforms,
    }


def main(argv: Sequence[str] | None = None) -> None:
    args = list(sys.argv[1:] if argv is None else argv)
    if len(args) != 3:
        fail("usage: make_latest_json.py <owner/repo> <tag> <dist_dir>")
    repo, tag, dist = args[0], args[1], Path(args[2])
    manifest = build_manifest(repo, tag, dist)
    json.dump(manifest, sys.stdout, ensure_ascii=False, indent=2)
    sys.stdout.write("\n")


if __name__ == "__main__":
    main()
