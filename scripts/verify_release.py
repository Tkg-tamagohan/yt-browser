#!/usr/bin/env python3
"""リリース公開直前に dist/ の配布成果物を検証する（仕様決定 AB・AK・DN・DQ）。

release.yml の release ジョブで `rm -f dist/*.sig` を終えた後、
`gh release create` / `gh release upload` の直前に実行する。

検証内容:
  1. `<owner/repo>` が `Tkg-tamagohan/yt-browser` と大小文字を含めて一致し、
     `<tag>` が厳格な `v<SemVer>`（`vv` 等の二重接頭辞、不正形式、ビルドメタデータ `+...` は拒否）である
  2. `latest.json` が有効な JSON オブジェクトで、`version` が `<tag>`（先頭 v 除去）と一致する
  3. `latest.json` の `platforms` に `windows-x86_64` があり、
     厳格 RFC 4648 Base64・4 行 minisign 形式・単一 `file:<name>` 一致の `signature` と、
     `https://github.com/Tkg-tamagohan/yt-browser/releases/download/<tag>/yt-browser_<version>_x64-setup.exe`
     の生 URL 完全一致 `url` を持ち、対象成果物が `dist/` 配下に実在する
  4. `dist/` に配布廃止・添付除外の `.msi` や `.sig` が残っていない
  5. Chrome 拡張 zip（`yt-browser-extension-<tag>.zip`）が存在し、
     `manifest.json`（有効 JSON オブジェクト、`version` が `<tag>` と一致）を含み、`*.test.js` を含まない

使い方: verify_release.py <owner/repo> <tag> <dist_dir>
"""

from __future__ import annotations

import base64
import binascii
import json
import re
import sys
import zipfile
from pathlib import Path
from typing import NoReturn, Sequence

EXPECTED_REPO = "Tkg-tamagohan/yt-browser"
REQUIRED_PLATFORMS = ("windows-x86_64",)
# ビルドメタデータ（+...）は make_latest_json.py の URL エンコード（%2B）および
# 更新クライアントのファイル名照合と非互換なため除外し、プレリリース（-...）まで許容する。
# 接頭辞 v は別チェックで 1 文字だけ許可する。
SEMVER_VERSION = re.compile(
    r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-((?:0|[1-9][0-9]*|[0-9]*[a-zA-Z-][0-9a-zA-Z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[a-zA-Z-][0-9a-zA-Z-]*))*))?",
    re.ASCII,
)
_CANONICAL_B64_RE = re.compile(r"[A-Za-z0-9+/]+={0,2}", re.ASCII)


def fail(msg: str) -> NoReturn:
    sys.exit(f"リリース成果物検証失敗: {msg}")


def _decode_strict_base64(value: str, label: str) -> bytes:
    """RFC 4648 正規 Base64 を検証してデコードする（非ゼロ余りビットも拒否）。"""
    if not value or not _CANONICAL_B64_RE.fullmatch(value) or len(value) % 4 != 0:
        fail(f"{label} の Base64 形式が不正です")
    try:
        decoded = base64.b64decode(value, validate=True)
    except (binascii.Error, ValueError) as e:
        fail(f"{label} の Base64 デコードに失敗しました: {e}")
    # Python の validate=True は末尾パディングの非ゼロ余りビットを許すため再符号化で一致確認する
    if base64.b64encode(decoded).decode("ascii") != value:
        fail(f"{label} が正規の RFC 4648 Base64 ではありません")
    return decoded


def _verify_minisign_signature(sig_b64: object, expected_filename: str, key: str) -> None:
    """Base64 化された 4 行 minisign 署名と trusted comment の単一 file トークンを検証する。"""
    label = f"latest.json の platforms.{key}.signature"
    if not isinstance(sig_b64, str) or not sig_b64:
        fail(f"{label} が空です")
    raw = _decode_strict_base64(sig_b64, label)
    try:
        sig_text = raw.decode("utf-8")
    except UnicodeDecodeError as e:
        fail(f"{label} が有効な UTF-8 ではありません: {e}")
    if "\r" in sig_text:
        fail(f"{label} に CR が含まれています")
    body = sig_text[:-1] if sig_text.endswith("\n") else sig_text
    lines = body.split("\n")
    if len(lines) != 4:
        fail(f"{label} は 4 行の minisign 形式である必要があります（実際: {len(lines)} 行）")
    if not lines[0].startswith("untrusted comment: "):
        fail(f"{label} の 1 行目が untrusted comment ではありません")
    _decode_strict_base64(lines[1], f"{label} の署名本体行")
    if not lines[2].startswith("trusted comment: "):
        fail(f"{label} の 3 行目が trusted comment ではありません")
    _decode_strict_base64(lines[3], f"{label} の global signature 行")

    trusted_comment = lines[2][len("trusted comment: ") :]
    matched: str | None = None
    for token in trusted_comment.split("\t"):
        if token.startswith("file:"):
            name = token[len("file:") :]
            if not name or matched is not None:
                fail(f"{label} の trusted comment の file トークンが不正です")
            matched = name
    if matched is None:
        fail(f"{label} の trusted comment に file トークンがありません")
    if matched != expected_filename:
        fail(
            f"{label} の trusted comment のファイル名（{matched!r}）が "
            f"期待値（{expected_filename!r}）と一致しません"
        )


def verify_dist(repo: str, tag: str, dist: Path) -> None:
    """dist ディレクトリ内のリリース成果物を検証する。"""
    if not dist.is_dir():
        fail(f"成果物ディレクトリがありません: {dist}")

    if repo != EXPECTED_REPO:
        fail(f"リポジトリ名が期待値（{EXPECTED_REPO!r}）と一致しません: {repo!r}")

    if not isinstance(tag, str) or not tag.startswith("v"):
        fail(f"タグが不正です（先頭 v の SemVer が必要）: {tag!r}")
    version = tag[1:]
    if "+" in version:
        fail(f"タグのビルドメタデータ（+...）は非対応です: {tag!r}")
    if not SEMVER_VERSION.fullmatch(version):
        fail(f"タグが厳格な SemVer 形式ではありません: {tag!r}")

    # 1. 禁止ファイルの残存チェック（仕様決定 AK + 廃止済み Linux 配布形式）
    forbidden = sorted(
        p.name for p in dist.iterdir()
        if p.is_file() and p.suffix.lower() in {".msi", ".sig", ".appimage", ".deb", ".rpm"}
    )
    if forbidden:
        fail(f"配布除外ファイルが dist に残っています: {', '.join(forbidden)}")

    # 2. latest.json 検証
    latest_path = dist / "latest.json"
    if not latest_path.is_file():
        fail("latest.json が見つかりません")
    try:
        manifest = json.loads(latest_path.read_text(encoding="utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as e:
        fail(f"latest.json の JSON が不正です: {e}")

    if not isinstance(manifest, dict):
        fail("latest.json のルートがオブジェクトではありません")

    if manifest.get("version") != version:
        fail(
            f"latest.json の version ({manifest.get('version')!r}) が "
            f"タグ ({version!r}) と一致しません"
        )
    platforms = manifest.get("platforms")
    if not isinstance(platforms, dict):
        fail("latest.json の platforms がオブジェクトではありません")

    expected_filename = f"yt-browser_{version}_x64-setup.exe"
    expected_url = (
        f"https://github.com/{EXPECTED_REPO}/releases/download/{tag}/{expected_filename}"
    )
    dist_resolved = dist.resolve()
    for key in REQUIRED_PLATFORMS:
        entry = platforms.get(key)
        if not isinstance(entry, dict):
            fail(f"latest.json の platforms.{key} がありません")
        _verify_minisign_signature(entry.get("signature"), expected_filename, key)
        url = entry.get("url")
        if not isinstance(url, str) or url != expected_url:
            fail(
                f"latest.json の platforms.{key}.url が期待形式と完全一致しません: "
                f"{url!r} (expected: {expected_url!r})"
            )
        artifact_path = (dist_resolved / expected_filename).resolve()
        if not artifact_path.is_relative_to(dist_resolved) or not artifact_path.is_file():
            fail(f"latest.json が参照する成果物が dist にありません: {expected_filename!r}")

    # 3. Chrome 拡張 zip の内容確認（仕様決定 DN）
    ext_zip = dist / f"yt-browser-extension-{tag}.zip"
    if not ext_zip.is_file():
        fail(f"拡張 zip が見つかりません: {ext_zip.name}")
    try:
        with zipfile.ZipFile(ext_zip, "r") as zf:
            names = [n for n in zf.namelist() if not n.endswith("/")]
            manifest_count = names.count("manifest.json")
            if manifest_count == 0:
                fail(f"{ext_zip.name} に manifest.json がありません")
            if manifest_count > 1:
                fail(f"{ext_zip.name} に manifest.json が重複しています（{manifest_count} 件）")
            try:
                ext_manifest = json.loads(zf.read("manifest.json").decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError) as e:
                fail(f"{ext_zip.name} 内の manifest.json が不正です: {e}")
            if not isinstance(ext_manifest, dict):
                fail(f"{ext_zip.name} 内の manifest.json のルートがオブジェクトではありません")
            if ext_manifest.get("version") != version:
                fail(
                    f"{ext_zip.name} 内の manifest.json の version "
                    f"({ext_manifest.get('version')!r}) がタグ ({version!r}) と一致しません"
                )
            test_files = [n for n in names if n.endswith(".test.js")]
            if test_files:
                fail(
                    f"{ext_zip.name} にテストファイルが混入しています: "
                    f"{', '.join(test_files)}"
                )
    except zipfile.BadZipFile as e:
        fail(f"{ext_zip.name} が不正な zip です: {e}")


def main(argv: Sequence[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    if len(args) != 3:
        fail("usage: verify_release.py <owner/repo> <tag> <dist_dir>")
    verify_dist(args[0], args[1], Path(args[2]))
    print(f"OK: {args[2]} 内の全リリース成果物と latest.json を検証しました（{args[1]}）")
    return 0


if __name__ == "__main__":
    sys.exit(main())
