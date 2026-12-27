#!/usr/bin/env python3
"""アプリのバージョンを一括更新する（リリース準備用）。

書き換え対象は 5 ファイル（7 箇所）:
  - crates/ytb-core/Cargo.toml   : コアライブラリのバージョン（diag / updater の CARGO_PKG_VERSION 等）
  - crates/ytb-gpui/Cargo.toml   : GPUI 本体パッケージのバージョン（Windows リソース・NSIS 成果物名）
  - crates/ytb-player/Cargo.toml : メディアワーカーパッケージのバージョン
  - Cargo.lock                   : ytb-core / ytb-gpui / ytb-player エントリ（cargo update で正規に再生成）
  - extension/manifest.json      : Chrome 拡張のバージョン

引数は semver。先頭に v が付いていてもよい（保存時は除去する）。
ビルドメタデータ（`+...`）は `scripts/verify_release.py` と揃えて非対応。
`latest.json` 側の v 除去は scripts/make_latest_json.py が行うため、
このスクリプトで更新するのは素の semver だけ。

使い方:
  scripts/bump_version.py 0.14.1                          # v0.14.1 でも可
  scripts/bump_version.py --check                         # 全箇所が揃っているか確認するだけ
  scripts/bump_version.py --check --expect-tag v0.14.1    # 全箇所とタグの一致も確認
  scripts/bump_version.py --print-version                 # 整合検査のうえで現行版数のみ出力
"""

import argparse
import io
import json
import re
import subprocess
import sys
from contextlib import redirect_stdout
from pathlib import Path
from typing import NoReturn, Sequence

ROOT = Path(__file__).resolve().parent.parent

# semver.org の正規表現（先頭の v だけ追加で許容）。
# scripts/verify_release.py と揃えてビルドメタデータ（+...）を除外し、
# プレリリース（-...）まで許容する。
SEMVER = re.compile(
    r"v?"
    # \d は Unicode 数字も拾うため ASCII の [0-9] で書く
    r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-((?:0|[1-9][0-9]*|[0-9]*[a-zA-Z-][0-9a-zA-Z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[a-zA-Z-][0-9a-zA-Z-]*))*))?",
    re.ASCII,
)

# (ファイル相対パス, 書き換えパターン)。各ファイル先頭の 1 箇所だけを更新する
TARGET_PATTERNS = [
    ("crates/ytb-core/Cargo.toml", re.compile(r'^(version = ")[^"]*"')),
    ("crates/ytb-gpui/Cargo.toml", re.compile(r'^(version = ")[^"]*"')),
    ("crates/ytb-player/Cargo.toml", re.compile(r'^(version = ")[^"]*"')),
    ("extension/manifest.json", re.compile(r'^(\s*)"version": "[^"]*"')),
]


def fail(msg: str) -> NoReturn:
    sys.exit(f"bump_version 失敗: {msg}")


def _validate_semver(
    raw: str,
    *,
    label: str,
    require_v_prefix: bool = False,
    allow_v_prefix: bool = False,
) -> str:
    """厳格 SemVer（+build 非対応）を検証し、先頭 v を除いたバージョン文字列を返す。"""
    if not isinstance(raw, str):
        fail(f"{label}形式が不正です: {raw!r}")
    if require_v_prefix:
        if not raw.startswith("v"):
            fail(f"{label}形式が不正です（v<semver> を期待）: {raw!r}")
        version = raw[1:]
    elif allow_v_prefix:
        version = raw[1:] if raw.startswith("v") else raw
    else:
        if raw.startswith("v"):
            fail(f"{label}に先頭 v は付与できません: {raw!r}")
        version = raw
    if "+" in version:
        fail(f"{label}のビルドメタデータ（+...）は非対応です: {raw!r}")
    if version.startswith("v") or not SEMVER.fullmatch(version):
        fail(f"{label}形式が厳格な SemVer ではありません: {raw!r}")
    return version


WORKSPACE_LOCK_PACKAGES = ("ytb-core", "ytb-gpui", "ytb-player")


def _cargo_lock_pkg_re(pkg: str) -> re.Pattern[str]:
    return re.compile(
        rf'(\[\[package\]\]\r?\nname = "{re.escape(pkg)}"\r?\nversion = )"([^"]*)"'
    )


def _read_cargo_toml_version(path: Path) -> str | None:
    for line in path.read_text(encoding="utf-8").splitlines():
        m = re.match(r'^version = "([^"]*)"', line)
        if m:
            return m.group(1)
    return None


def current_versions_lock(lock_path: Path, pkg: str = "ytb-gpui") -> str | None:
    """Cargo.lock から指定パッケージの現行バージョンを読む。"""
    lock_text = lock_path.read_text(encoding="utf-8")
    m = _cargo_lock_pkg_re(pkg).search(lock_text)
    return m.group(2) if m else None


def replace_cargo_lock_version(lock_path: Path, version: str) -> None:
    """cargo update が使えない環境向けに Cargo.lock 内のワークスペースパッケージのバージョンを書き換える。"""
    with lock_path.open("r", encoding="utf-8", newline="") as f:
        text = f.read()
    new_text = text
    for pkg in WORKSPACE_LOCK_PACKAGES:
        new_text, count = _cargo_lock_pkg_re(pkg).subn(rf'\g<1>"{version}"', new_text)
        if count != 1:
            fail(
                f"Cargo.lock 内の {pkg} エントリが一意に見つかりません（一致数: {count}）"
            )
    with lock_path.open("w", encoding="utf-8", newline="") as f:
        f.write(new_text)


def current_versions(root: Path = ROOT) -> dict[str, str | None]:
    """ワークスペース内の全バージョン管理箇所の現行バージョンを読む。"""
    core_cargo = _read_cargo_toml_version(root / "crates/ytb-core/Cargo.toml")
    gpui_cargo = _read_cargo_toml_version(root / "crates/ytb-gpui/Cargo.toml")
    player_cargo = _read_cargo_toml_version(root / "crates/ytb-player/Cargo.toml")
    ext_manifest = json.loads(
        (root / "extension/manifest.json").read_text(encoding="utf-8")
    )
    lock_path = root / "Cargo.lock"
    lock_core = current_versions_lock(lock_path, "ytb-core")
    lock_gpui = current_versions_lock(lock_path, "ytb-gpui")
    lock_player = current_versions_lock(lock_path, "ytb-player")
    return {
        "crates/ytb-core/Cargo.toml": core_cargo,
        "crates/ytb-gpui/Cargo.toml": gpui_cargo,
        "crates/ytb-player/Cargo.toml": player_cargo,
        "Cargo.lock (ytb-core)": lock_core,
        "Cargo.lock (ytb-gpui)": lock_gpui,
        "Cargo.lock (ytb-player)": lock_player,
        "extension/manifest.json": ext_manifest.get("version"),
    }


def update_lock(version: str, root: Path = ROOT) -> None:
    """Cargo.lock を cargo で再生成する。失敗・cargo 不在時はワークスペースパッケージ行だけ直接書き換える。"""
    last_err = ""
    for extra in (["--offline"], []):
        try:
            r = subprocess.run(
                [
                    "cargo",
                    "update",
                    *extra,
                    "-p",
                    "ytb-core",
                    "-p",
                    "ytb-gpui",
                    "-p",
                    "ytb-player",
                ],
                cwd=root,
                capture_output=True,
                text=True,
                encoding="utf-8",
            )
        except FileNotFoundError as e:
            last_err = str(e)
            break
        if r.returncode == 0:
            return
        last_err = r.stderr or r.stdout
    print(
        f"警告: cargo update に失敗したため Cargo.lock を直接更新します: {last_err.strip()}",
        file=sys.stderr,
    )
    replace_cargo_lock_version(root / "Cargo.lock", version)


def bump(version: str, root: Path = ROOT, use_cargo: bool = True) -> None:
    version = _validate_semver(version, label="バージョン")
    # 途中失敗で不整合を残さないよう、先に全ファイルの原文を改行コードごと退避する
    targets = [(root / rel, pat) for rel, pat in TARGET_PATTERNS]
    originals: dict[Path, str] = {}
    for p, _ in targets:
        with p.open("r", encoding="utf-8", newline="") as f:
            originals[p] = f.read()
    try:
        for path, pattern in targets:
            lines = originals[path].splitlines(keepends=True)
            for i, line in enumerate(lines):
                m = pattern.match(line)
                if m:
                    eol = "\r\n" if line.endswith("\r\n") else "\n"
                    if path.name == "Cargo.toml":
                        lines[i] = f'{m.group(1)}{version}"{eol}'
                    else:
                        comma = "," if line.rstrip().endswith(",") else ""
                        lines[i] = f'{m.group(1)}"version": "{version}"{comma}{eol}'
                    break
            else:
                fail(f"version 行が見つかりません: {path.relative_to(root)}")
            with path.open("w", encoding="utf-8", newline="") as f:
                f.write("".join(lines))
        if use_cargo:
            update_lock(version, root=root)
        else:
            replace_cargo_lock_version(root / "Cargo.lock", version)
    except SystemExit:
        for path, text in originals.items():
            with path.open("w", encoding="utf-8", newline="") as f:
                f.write(text)
        raise


def check_versions(expect_tag: str | None = None, root: Path = ROOT) -> str:
    """全バージョン管理箇所の一致および任意のタグ文字列との一致を確認して現行バージョンを返す。"""
    versions = current_versions(root=root)
    for name, v in versions.items():
        print(f"  {name}: {v}")
    if not all(versions.values()) or len(set(versions.values())) != 1:
        fail("バージョンが揃っていません")
    actual = versions["Cargo.lock (ytb-gpui)"]
    assert actual is not None
    actual = _validate_semver(actual, label="ファイルバージョン")
    if expect_tag is not None:
        expected = _validate_semver(expect_tag, label="タグ", require_v_prefix=True)
        if actual != expected:
            fail(
                f"タグ {expect_tag}（期待 {expected}）とファイルバージョン {actual} が一致しません"
            )
        print(f"OK: 全箇所 {actual}（タグ {expect_tag} と一致）")
    else:
        print(f"OK: 全箇所 {actual}")
    return actual


def main(argv: Sequence[str] | None = None) -> None:
    parser = argparse.ArgumentParser(
        usage="bump_version.py <X.Y.Z|vX.Y.Z> | --check [--expect-tag vX.Y.Z] | --print-version"
    )
    parser.add_argument("version", nargs="?", help="設定する semver（v 接頭辞可）")
    parser.add_argument(
        "--check", action="store_true", help="全箇所が揃っているか確認するだけ"
    )
    parser.add_argument(
        "--print-version",
        action="store_true",
        help="全箇所の整合検査を行い、検証済みの現行バージョンのみを標準出力へ出す",
    )
    parser.add_argument(
        "--expect-tag",
        default=None,
        help="--check と併用し、タグ名（例: v0.14.0）と一致するかも確認する",
    )
    args = parser.parse_args(list(argv) if argv is not None else None)

    if args.print_version:
        if args.check or args.version is not None or args.expect_tag is not None:
            fail("--print-version は他オプションやバージョン指定と同時に使えません")
        with redirect_stdout(io.StringIO()):
            actual = check_versions()
        print(actual)
        return

    if args.check:
        if args.version is not None:
            fail("--check とバージョン指定は同時に使えません")
        check_versions(expect_tag=args.expect_tag)
        return

    if args.expect_tag is not None:
        fail("--expect-tag は --check と併用してください")

    if args.version is None:
        fail("usage: bump_version.py <X.Y.Z|vX.Y.Z> | --check [--expect-tag vX.Y.Z] | --print-version")
    version = _validate_semver(args.version, label="バージョン", allow_v_prefix=True)

    bump(version)
    versions = current_versions()
    if set(versions.values()) != {version}:
        fail(f"更新後も揃いません: {versions}")
    print(f"バージョンを {version} に更新しました: {', '.join(versions)}")
    print("この変更をコミットしてから `git tag v" + version + "` でリリースできます")


if __name__ == "__main__":
    main()
