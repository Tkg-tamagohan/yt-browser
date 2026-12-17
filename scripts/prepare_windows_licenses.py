#!/usr/bin/env python3
"""Windows NSIS インストーラの $INSTDIR\\licenses\\ 配下へ同梱するライセンス文書一式を生成する。

生成物（7 ファイル）:
  1. LICENSE-yt-browser.txt    : yt-browser 本体の MIT License
  2. LICENSE-ytb-player.txt    : ytb-player メディアワーカーの MIT License
  3. LGPL-3.0.txt              : FFmpeg 共有ビルド同梱の GNU LGPLv3 条文（原本コピー）
  4. GPL-3.0.txt               : LGPLv3 が基礎として参照する GNU GPLv3 条文（原本コピー）
  5. Apache-2.0.txt            : Apache-2.0 依存クレート（gpui 等）向け Apache License 2.0 条文（原本コピー）
  6. FFMPEG-NOTICE.txt         : FFmpeg 9.1 ビルド構成・ピン留めタグ・対応ソース入手先・DLL 差し替え案内
  7. THIRD-PARTY-LICENSES.txt  : cargo metadata 由来の主要および全依存クレートライセンス一覧
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path, PurePosixPath, PureWindowsPath
from typing import Any, Sequence

ROOT = Path(__file__).resolve().parent.parent

# ytb-player.exe の PE インポート依存（推移依存含む）で実参照する FFmpeg 9.1 共有 DLL 5 本。
# avdevice-63.dll / avfilter-12.dll は直接・推移とも非参照のため同梱対象から除外する。
REQUIRED_FFMPEG_DLLS = (
    "avcodec-63.dll",
    "avformat-63.dll",
    "avutil-61.dll",
    "swresample-7.dll",
    "swscale-10.dll",
)

EXPECTED_LICENSE_FILES = (
    "LICENSE-yt-browser.txt",
    "LICENSE-ytb-player.txt",
    "LGPL-3.0.txt",
    "GPL-3.0.txt",
    "Apache-2.0.txt",
    "FFMPEG-NOTICE.txt",
    "THIRD-PARTY-LICENSES.txt",
)

WORKSPACE_CRATES = ("ytb-core", "ytb-gpui", "ytb-player")


def _read_utf8(path: Path) -> str:
    if not path.is_file():
        raise RuntimeError(f"必須ファイルが見つかりません: {path}")
    return path.read_text(encoding="utf-8")


def _write_utf8(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8", newline="\n")


def load_cargo_metadata(repo_root: Path, metadata_json: Path | None = None) -> dict[str, Any]:
    """cargo metadata --format-version 1 --locked を取得する（テスト時は JSON ファイルを直接読む）。"""
    if metadata_json is not None:
        return json.loads(_read_utf8(metadata_json))
    result = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked"],
        cwd=str(repo_root),
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
    )
    return json.loads(result.stdout)


def format_ffmpeg_notice(manifest: dict[str, Any]) -> str:
    """ytb-ffmpeg-manifest.json から FFMPEG-NOTICE.txt 本文を構築する。"""
    lgpl_version = str(manifest.get("lgpl_version", "")).strip()
    configuration = str(manifest.get("configuration", "")).strip()
    version_line = str(manifest.get("version_line", "")).strip()
    release_tag = str(manifest.get("release_tag", "")).strip()
    asset_url = str(manifest.get("asset_url", "")).strip()
    sha256 = str(manifest.get("sha256", "")).strip()
    series = str(manifest.get("ffmpeg_series", "")).strip()

    for label, val in (
        ("lgpl_version", lgpl_version),
        ("configuration", configuration),
        ("version_line", version_line),
        ("release_tag", release_tag),
        ("asset_url", asset_url),
        ("sha256", sha256),
        ("ffmpeg_series", series),
    ):
        if not val:
            raise RuntimeError(f"ytb-ffmpeg-manifest.json の必須項目が空です: {label}")

    if "--enable-gpl" in configuration or "--enable-nonfree" in configuration:
        raise RuntimeError("GPL/nonfree が有効な FFmpeg ビルドは配布できません")
    if "--enable-shared" not in configuration:
        raise RuntimeError("shared ビルドでない FFmpeg は配布できません")

    dll_lines = "\n".join(f"  - {name}" for name in REQUIRED_FFMPEG_DLLS)
    return (
        "FFmpeg Shared Libraries Notice (LGPLv3)\n"
        "=======================================\n"
        "\n"
        "yt-browser bundles unmodified FFmpeg shared libraries (DLLs) for dynamic linking\n"
        "with the bundled ytb-player.exe media worker.\n"
        "\n"
        "License\n"
        "-------\n"
        f"- Effective License : {lgpl_version}\n"
        "- Full LGPLv3 Text  : LGPL-3.0.txt (in this directory)\n"
        "- Base GPLv3 Text   : GPL-3.0.txt (in this directory; incorporated by reference in LGPLv3)\n"
        "\n"
        "Bundled Shared Libraries (installed directly under $INSTDIR)\n"
        "------------------------------------------------------------\n"
        f"{dll_lines}\n"
        "(avdevice and avfilter DLLs are not imported by ytb-player.exe and are omitted.)\n"
        "\n"
        "Pinned Upstream Build Metadata\n"
        "------------------------------\n"
        f"- FFmpeg Series     : {series}\n"
        f"- Version           : {version_line}\n"
        f"- Pinned Release Tag: {release_tag}\n"
        f"- Upstream Asset URL: {asset_url}\n"
        f"- Archive SHA-256   : {sha256}\n"
        "\n"
        "Corresponding Source Code\n"
        "-------------------------\n"
        "- FFmpeg official source repository and release tarballs:\n"
        "    https://ffmpeg.org/download.html\n"
        "    https://git.ffmpeg.org/ffmpeg.git\n"
        "- Upstream FFmpeg-Builds build scripts and release metadata for the pinned tag:\n"
        f"    https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/tag/{release_tag}\n"
        "    https://github.com/BtbN/FFmpeg-Builds\n"
        "\n"
        "User DLL Replacement (LGPLv3 Section 4(d))\n"
        "-----------------------------------------\n"
        "The bundled FFmpeg DLLs are distributed unmodified without yt-browser Authenticode\n"
        "signatures and without application-side hash pinning. End users may replace these\n"
        "DLLs in the installation directory with ABI-compatible FFmpeg 9.1 shared builds.\n"
        "\n"
        "FFmpeg Build Configuration\n"
        "--------------------------\n"
        f"{configuration}\n"
    )


def _normalize_license_label(pkg: dict[str, Any]) -> str:
    """クレートのライセンス表記を正規化し、ホスト固有の絶対パス露出（CWE-200）を防ぐ。

    PRG-001 契約: license_file はファイル名のみへ正規化して SEE LICENSE IN <filename> 形式にし、
    ワークスペースクレートの license フォールバックと resolve.nodes 直接 deps 厳密解決と併せて SC-10 で回帰検証する。
    """
    raw_license = pkg.get("license")
    if isinstance(raw_license, str) and raw_license.strip():
        return raw_license.strip()
    raw_file = pkg.get("license_file")
    if isinstance(raw_file, str) and raw_file.strip():
        trimmed = raw_file.strip()
        if "\\" in trimmed or (len(trimmed) >= 2 and trimmed[1] == ":"):
            basename = PureWindowsPath(trimmed).name
        else:
            basename = PurePosixPath(trimmed).name
        if basename:
            return f"SEE LICENSE IN {basename}"
    return "UNKNOWN"


def format_third_party_licenses(metadata: dict[str, Any]) -> str:
    """cargo metadata JSON からサードパーティクレート一覧を構築する。"""
    packages = metadata.get("packages")
    if not isinstance(packages, list) or not packages:
        raise RuntimeError("cargo metadata に packages が含まれていません")

    by_id: dict[str, dict[str, Any]] = {}
    workspace_pkgs: dict[str, dict[str, Any]] = {}
    workspace_ids: set[str] = set()
    third_party: list[dict[str, Any]] = []
    for pkg in packages:
        pkg_id = str(pkg.get("id", ""))
        name = str(pkg.get("name", ""))
        if pkg_id:
            by_id[pkg_id] = pkg
        if name in WORKSPACE_CRATES and pkg.get("source") is None:
            workspace_pkgs[name] = pkg
            if pkg_id:
                workspace_ids.add(pkg_id)
        elif pkg.get("source") is not None:
            third_party.append(pkg)

    third_party.sort(key=lambda p: (str(p.get("name", "")).lower(), str(p.get("version", ""))))

    # resolve.nodes がある場合はワークスペース各クレートの解決済み直接依存 ID を厳密抽出し、
    # 同名クレートの推移的別バージョン混入を防ぐ。
    resolve_nodes = (metadata.get("resolve") or {}).get("nodes")
    direct_pkgs: list[dict[str, Any]] = []
    if isinstance(resolve_nodes, list) and resolve_nodes:
        node_by_id = {str(n.get("id", "")): n for n in resolve_nodes if isinstance(n, dict)}
        direct_ids: set[str] = set()
        for ws_pkg in workspace_pkgs.values():
            ws_id = str(ws_pkg.get("id", ""))
            node = node_by_id.get(ws_id)
            if not node:
                continue
            for dep in node.get("deps", []):
                if not isinstance(dep, dict):
                    continue
                dep_id = str(dep.get("pkg", ""))
                if not dep_id or dep_id in workspace_ids:
                    continue
                dep_kinds = dep.get("dep_kinds")
                if isinstance(dep_kinds, list) and dep_kinds:
                    if not any(
                        isinstance(dk, dict) and dk.get("kind") in (None, "build")
                        for dk in dep_kinds
                    ):
                        continue
                direct_ids.add(dep_id)
        direct_pkgs = [p for p in third_party if str(p.get("id", "")) in direct_ids]
    else:
        direct_names: set[str] = set()
        for ws_name in WORKSPACE_CRATES:
            ws_pkg = workspace_pkgs.get(ws_name)
            if not ws_pkg:
                continue
            for dep in ws_pkg.get("dependencies", []):
                kind = dep.get("kind")
                if kind in (None, "build"):
                    dep_name = str(dep.get("name", "")).strip()
                    if dep_name and dep_name not in WORKSPACE_CRATES:
                        direct_names.add(dep_name)
        direct_pkgs = [p for p in third_party if str(p.get("name", "")) in direct_names]

    def fmt_pkg(pkg: dict[str, Any]) -> str:
        name = str(pkg.get("name", ""))
        version = str(pkg.get("version", ""))
        lic = _normalize_license_label(pkg)
        repo = str(pkg.get("repository") or pkg.get("homepage") or "")
        if repo:
            return f"- {name} {version} | {lic} | {repo}"
        return f"- {name} {version} | {lic}"

    direct_lines = [fmt_pkg(p) for p in direct_pkgs]
    all_lines = [fmt_pkg(p) for p in third_party]

    ws_lines = []
    for ws_name in WORKSPACE_CRATES:
        ws_pkg = workspace_pkgs.get(ws_name)
        if ws_pkg:
            ws_lic = ws_pkg.get("license") or "MIT"
            ws_lines.append(
                f"- {ws_name} {ws_pkg.get('version', '')} | {ws_lic}"
            )

    sections = [
        "Third-Party Licenses and Workspace Components",
        "=============================================",
        "",
        "License Texts and Attribution Notes",
        "-----------------------------------",
        "- Full Apache License, Version 2.0 text: Apache-2.0.txt (in this directory).",
        "- gpui / gpui_platform (and related gpui_* crates): Copyright 2022 - 2025 Zed Industries, Inc.",
        "  Licensed under the Apache License, Version 2.0 (see Apache-2.0.txt in this directory).",
        "  Used unmodified from crates.io; no upstream NOTICE file is bundled as of 0.3.0.",
        "",
        "Workspace Packages",
        "------------------",
        *ws_lines,
        "",
        "Direct External Dependencies (ytb-core / ytb-gpui / ytb-player)",
        "---------------------------------------------------------------",
        *(direct_lines or ["- (none)"]),
        "",
        "All Resolved Third-Party Rust Crates (from Cargo.lock)",
        "------------------------------------------------------",
        *(all_lines or ["- (none)"]),
        "",
    ]
    return "\n".join(sections)


def prepare_licenses(
    repo_root: Path,
    ffmpeg_dir: Path,
    output_dir: Path,
    metadata_json: Path | None = None,
) -> list[Path]:
    """$INSTDIR\\licenses\\ 同梱用の 7 ファイルを検証・生成する。"""
    ffmpeg_bin = ffmpeg_dir / "bin"
    missing_dlls = [name for name in REQUIRED_FFMPEG_DLLS if not (ffmpeg_bin / name).is_file()]
    if missing_dlls:
        raise RuntimeError(
            f"FFmpeg 共有 DLL が不足しています ({ffmpeg_bin}): {', '.join(missing_dlls)}"
        )

    app_license_text = _read_utf8(repo_root / "LICENSE")
    lgpl_text = _read_utf8(ffmpeg_dir / "LICENSE.txt")
    if "GNU LESSER GENERAL PUBLIC LICENSE" not in lgpl_text or "Version 3" not in lgpl_text:
        raise RuntimeError(f"FFmpeg LICENSE.txt が LGPLv3 条文ではありません: {ffmpeg_dir / 'LICENSE.txt'}")

    gpl_path = repo_root / "installer" / "licenses" / "GPL-3.0.txt"
    gpl_text = _read_utf8(gpl_path)
    if "GNU GENERAL PUBLIC LICENSE" not in gpl_text or "Version 3" not in gpl_text:
        raise RuntimeError(f"GPL-3.0.txt が GNU GPLv3 条文ではありません: {gpl_path}")

    apache_path = repo_root / "installer" / "licenses" / "Apache-2.0.txt"
    apache_text = _read_utf8(apache_path)
    if "Apache License" not in apache_text or "Version 2.0, January 2004" not in apache_text:
        raise RuntimeError(
            f"Apache-2.0.txt が Apache License 2.0 条文ではありません: {apache_path}"
        )

    manifest_path = ffmpeg_dir / "ytb-ffmpeg-manifest.json"
    manifest = json.loads(_read_utf8(manifest_path))
    ffmpeg_notice = format_ffmpeg_notice(manifest)

    metadata = load_cargo_metadata(repo_root, metadata_json=metadata_json)
    third_party_text = format_third_party_licenses(metadata)

    player_license_text = (
        "ytb-player (Rust Media Worker bundled with yt-browser)\n"
        "======================================================\n\n"
        + app_license_text
    )

    output_dir.mkdir(parents=True, exist_ok=True)
    outputs = {
        "LICENSE-yt-browser.txt": app_license_text,
        "LICENSE-ytb-player.txt": player_license_text,
        "LGPL-3.0.txt": lgpl_text,
        "GPL-3.0.txt": gpl_text,
        "Apache-2.0.txt": apache_text,
        "FFMPEG-NOTICE.txt": ffmpeg_notice,
        "THIRD-PARTY-LICENSES.txt": third_party_text,
    }
    written: list[Path] = []
    for filename in EXPECTED_LICENSE_FILES:
        dest = output_dir / filename
        _write_utf8(dest, outputs[filename])
        written.append(dest)
    return written


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Windows NSIS インストーラ用 $INSTDIR\\licenses\\ 同梱ファイル群を生成する"
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=ROOT,
        help="リポジトリルートディレクトリ",
    )
    parser.add_argument(
        "--ffmpeg-dir",
        type=Path,
        default=ROOT / ".ffmpeg-cache" / "windows" / "ffmpeg",
        help="download_ffmpeg.py が配置した FFmpeg ルートディレクトリ",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        required=True,
        help="ライセンス文書一式の出力ディレクトリ",
    )
    parser.add_argument(
        "--cargo-metadata-json",
        type=Path,
        default=None,
        help="オフラインテスト用の事前生成 cargo metadata JSON パス",
    )
    args = parser.parse_args(list(argv) if argv is not None else None)
    written = prepare_licenses(
        repo_root=args.repo_root,
        ffmpeg_dir=args.ffmpeg_dir,
        output_dir=args.output_dir,
        metadata_json=args.cargo_metadata_json,
    )
    print(f"[OK] Windows ライセンス同梱パック ({len(written)} 件) を生成しました: {args.output_dir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
