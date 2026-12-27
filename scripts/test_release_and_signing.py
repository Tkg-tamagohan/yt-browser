#!/usr/bin/env python3
"""バージョン更新・リリース検証・Windows 署名契約・FFmpeg 取得の単体テスト。

テスト ID:
  SC-03: bump_version の整合検査・タグ照合・ロールバック
  SC-04: make_latest_json の正常生成と異常系
  SC-05: verify_release の配布成果物・拡張 zip 検証
  SC-10: release.yml / ci.yml と Windows 署名・NSIS・minisign 契約
  SC-13: download_ffmpeg のキャッシュキー生成・LGPL 構成検査
"""

from __future__ import annotations

import base64
import io
import json
import re
import subprocess
import sys
import tempfile
import unittest
import warnings
import zipfile
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import bump_version  # noqa: E402
import download_ffmpeg  # noqa: E402
import make_latest_json  # noqa: E402
import verify_release  # noqa: E402
from _test_support import (  # noqa: E402
    REPO_ROOT,
    _create_temp_version_repo,
    _create_valid_dist,
    _write_text,
)


class TestBumpAndReleaseScripts(unittest.TestCase):
    """SC-03〜SC-05: bump_version / make_latest_json / verify_release の単体テスト。"""

    def test_sc03_bump_version_check_expect_tag_and_rollback(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            _create_temp_version_repo(
                root,
                {
                    "core_toml": "0.14.0",
                    "gpui_toml": "0.14.0",
                    "player_toml": "0.14.0",
                    "core_lock": "0.14.0",
                    "gpui_lock": "0.14.0",
                    "player_lock": "0.14.0",
                    "ext": "0.14.0",
                },
            )
            with redirect_stdout(io.StringIO()):
                actual = bump_version.check_versions(expect_tag="v0.14.0", root=root)
            self.assertEqual(actual, "0.14.0")

            # タグ不一致および不正形式は SystemExit
            with redirect_stdout(io.StringIO()):
                with self.assertRaises(SystemExit):
                    bump_version.check_versions(expect_tag="v0.15.0", root=root)
                with self.assertRaises(SystemExit):
                    bump_version.check_versions(expect_tag="0.14.0", root=root)

            # 改行コード（Cargo.toml を CRLF に設定）を壊さず全箇所更新できること
            toml_path = root / "crates/ytb-gpui/Cargo.toml"
            _write_text(toml_path, toml_path.read_text(encoding="utf-8"), newline="\r\n")
            with redirect_stdout(io.StringIO()):
                bump_version.bump("0.15.0", root=root, use_cargo=False)
                self.assertEqual(
                    bump_version.check_versions(expect_tag="v0.15.0", root=root),
                    "0.15.0",
                )
            self.assertIn(b"\r\n", toml_path.read_bytes())

            # プレリリース (-rc.1) は受理されること
            with redirect_stdout(io.StringIO()):
                bump_version.bump("0.20.0-rc.1", root=root, use_cargo=False)
                self.assertEqual(
                    bump_version.check_versions(expect_tag="v0.20.0-rc.1", root=root),
                    "0.20.0-rc.1",
                )
            self.assertEqual(
                bump_version._validate_semver(
                    "v0.20.0-rc.1", label="バージョン", allow_v_prefix=True
                ),
                "0.20.0-rc.1",
            )

            # +build・末尾改行・二重 v の拒否と verify_release.SEMVER_VERSION との一致
            for bad_meta in ("1.2.3+build.1", "v1.2.3+build.1", "1.2.3-alpha.1+001"):
                with self.subTest(bad_meta=bad_meta):
                    with self.assertRaises(SystemExit) as cm:
                        bump_version.main([bad_meta])
                    self.assertIn("ビルドメタデータ", str(cm.exception))
                    with self.assertRaises(SystemExit) as cm_bump:
                        bump_version.bump(bad_meta, root=root, use_cargo=False)
                    expected_msg = "先頭 v" if bad_meta.startswith("v") else "ビルドメタデータ"
                    self.assertIn(expected_msg, str(cm_bump.exception))

            for bad_ver in ("1.2.3\n", "vv1.2.3"):
                with self.subTest(bad_ver=bad_ver):
                    with self.assertRaises(SystemExit):
                        bump_version.main([bad_ver])
                    with self.assertRaises(SystemExit):
                        bump_version.bump(bad_ver, root=root, use_cargo=False)

            with redirect_stdout(io.StringIO()):
                for bad_tag in (
                    "v1.2.3+build.1",
                    "v1.2.3-alpha.1+001",
                    "v0.20.0-rc.1\n",
                    "vv0.20.0-rc.1",
                ):
                    with self.subTest(bad_tag=bad_tag):
                        with self.assertRaises(SystemExit) as cm_tag:
                            bump_version.check_versions(expect_tag=bad_tag, root=root)
                        if "+" in bad_tag:
                            self.assertIn("ビルドメタデータ", str(cm_tag.exception))

            # verify_release.SEMVER_VERSION との受理/拒否一致（v なし厳格 SemVer / v 接頭辞 1 文字）
            for candidate in (
                "0.14.0",
                "0.20.0-rc.1",
                "1.2.3-alpha.1",
                "1.2.3+build.1",
                "1.2.3-alpha.1+001",
                "1.2.3\n",
                "1.2.3 ",
                "01.2.3",
                "1.2",
                "vv1.2.3",
                "１.２.３",
                "",
            ):
                with self.subTest(candidate=candidate):
                    expected_ok = verify_release.SEMVER_VERSION.fullmatch(candidate) is not None
                    self.assertEqual(
                        bump_version.SEMVER.fullmatch(candidate) is not None,
                        expected_ok,
                    )
                    self.assertEqual(
                        bump_version.SEMVER.fullmatch(f"v{candidate}") is not None,
                        expected_ok,
                    )

            # ファイル内容自体が +build や先頭 v 付きの場合も check_versions(expect_tag=None) で拒否
            for bad_actual in ("0.14.0+build.1", "v0.14.0"):
                with self.subTest(bad_actual=bad_actual):
                    bad_root = root / f"bad_actual_{abs(hash(bad_actual))}"
                    _create_temp_version_repo(
                        bad_root,
                        {
                            "core_toml": bad_actual,
                            "gpui_toml": bad_actual,
                            "player_toml": bad_actual,
                            "core_lock": bad_actual,
                            "gpui_lock": bad_actual,
                            "player_lock": bad_actual,
                            "ext": bad_actual,
                        },
                    )
                    with redirect_stdout(io.StringIO()):
                        with self.assertRaises(SystemExit) as cm_actual:
                            bump_version.check_versions(root=bad_root)
                        if "+" in bad_actual:
                            self.assertIn("ビルドメタデータ", str(cm_actual.exception))

            # --print-version は実リポジトリで現行版数 1 行のみ出力し、他オプション併用を拒否する
            out = io.StringIO()
            with redirect_stdout(out):
                bump_version.main(["--print-version"])
            self.assertEqual(
                out.getvalue().strip(),
                bump_version.current_versions()["Cargo.lock (ytb-gpui)"],
            )
            self.assertEqual(len(out.getvalue().splitlines()), 1)
            for bad_args in (
                ["--print-version", "--check"],
                ["--print-version", "0.20.0"],
                ["--print-version", "--expect-tag", "v0.20.0"],
            ):
                with self.subTest(bad_args=bad_args):
                    with self.assertRaises(SystemExit):
                        bump_version.main(bad_args)

            # --print-version は版数不一致時に標準出力を出さず異常終了する
            mismatch_root = root / "mismatch"
            _create_temp_version_repo(
                mismatch_root,
                {
                    "core_toml": "1.0.0",
                    "gpui_toml": "1.0.0",
                    "player_toml": "1.0.0",
                    "core_lock": "1.0.0",
                    "gpui_lock": "1.0.0",
                    "player_lock": "1.0.0",
                    "ext": "2.0.0",
                },
            )
            orig_check_versions = bump_version.check_versions
            mismatch_out = io.StringIO()
            with mock.patch.object(
                bump_version,
                "check_versions",
                side_effect=lambda: orig_check_versions(root=mismatch_root),
            ):
                with redirect_stdout(mismatch_out):
                    with self.assertRaises(SystemExit):
                        bump_version.main(["--print-version"])
            self.assertEqual(mismatch_out.getvalue(), "")

            # 途中ファイルに version 行が無い場合はロールバックされること
            _write_text(root / "extension/manifest.json", '{"manifest_version": 3}\n')
            with self.assertRaises(SystemExit):
                bump_version.bump("0.16.0", root=root, use_cargo=False)
            self.assertIn('version = "0.20.0-rc.1"', toml_path.read_text(encoding="utf-8"))

    def test_sc04_make_latest_json(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            dist = Path(td)
            (dist / "yt-browser 1.2.3_x64-setup.exe").write_bytes(b"exe")
            _write_text(dist / "yt-browser 1.2.3_x64-setup.exe.sig", " sig-win \n")

            manifest = make_latest_json.build_manifest(
                "org/repo", "v1.2.3", dist, pub_date="2026-05-01T12:00:00Z"
            )
            self.assertEqual(manifest["version"], "1.2.3")
            self.assertEqual(manifest["pub_date"], "2026-05-01T12:00:00Z")
            self.assertEqual(list(manifest["platforms"].keys()), ["windows-x86_64"])
            self.assertEqual(
                manifest["platforms"]["windows-x86_64"],
                {
                    "signature": "sig-win",
                    "url": "https://github.com/org/repo/releases/download/v1.2.3/yt-browser%201.2.3_x64-setup.exe",
                },
            )

            # プレリリース (-alpha.1) は通過し、不正タグは verify_release と同一規則で拒否する
            pre_manifest = make_latest_json.build_manifest(
                "org/repo", "v1.2.3-alpha.1", dist, pub_date="2026-05-01T12:00:00Z"
            )
            self.assertEqual(pre_manifest["version"], "1.2.3-alpha.1")
            for bad_tag in (
                "1.2.3",
                "vv1.2.3",
                "V1.2.3",
                "v01.2.3",
                "v1.2.3 ",
                "v1.2.3\n",
                "v1.2",
                "v1.2.3+build.1",
                "v1.2.3-alpha.1+build.1",
            ):
                with self.subTest(bad_tag=bad_tag):
                    with self.assertRaises(SystemExit) as cm:
                        make_latest_json.build_manifest("org/repo", bad_tag, dist)
                    if "+" in bad_tag:
                        self.assertIn("ビルドメタデータ", str(cm.exception))

            # 署名欠落・空署名・複数バンドルは失敗する
            (dist / "yt-browser 1.2.3_x64-setup.exe.sig").unlink()
            with self.assertRaises(SystemExit):
                make_latest_json.build_manifest("org/repo", "v1.2.3", dist)

            _write_text(dist / "yt-browser 1.2.3_x64-setup.exe.sig", "   \n")
            with self.assertRaises(SystemExit):
                make_latest_json.build_manifest("org/repo", "v1.2.3", dist)

            _write_text(dist / "yt-browser 1.2.3_x64-setup.exe.sig", "ok\n")
            (dist / "extra-setup.exe").write_bytes(b"dup")
            with self.assertRaises(SystemExit):
                make_latest_json.build_manifest("org/repo", "v1.2.3", dist)

    def test_sc05_verify_release(self) -> None:
        repo = "Tkg-tamagohan/yt-browser"

        def _b64(text: str) -> str:
            return base64.b64encode(text.encode("utf-8")).decode("ascii")

        def _sig(
            *,
            line0: str = "untrusted comment: signature from minisign secret key",
            line1: str | None = None,
            line2: str = "trusted comment: timestamp:1700000000\tfile:yt-browser_1.2.3_x64-setup.exe\tprehashed",
            line3: str | None = None,
            sep: str = "\n",
            trailing: str = "\n",
        ) -> str:
            body_sig = base64.b64encode(b"sig-body").decode("ascii") if line1 is None else line1
            global_sig = base64.b64encode(b"global-sig").decode("ascii") if line3 is None else line3
            return _b64(sep.join((line0, body_sig, line2, global_sig)) + trailing)

        with tempfile.TemporaryDirectory() as td:
            dist = Path(td)
            _create_valid_dist(dist)
            verify_release.verify_dist(repo, "v1.2.3", dist)
            valid_manifest = json.loads((dist / "latest.json").read_text(encoding="utf-8"))

            # .sig / .msi / 廃止済み Linux 形式 (.AppImage/.deb/.rpm) の残存で失敗
            for bad_name in ("foo.sig", "app.msi", "yt-browser.AppImage", "yt-browser.deb", "yt-browser.rpm"):
                bad_file = dist / bad_name
                bad_file.write_bytes(b"forbidden")
                with self.assertRaises(SystemExit, msg=f"{bad_name} が拒否されなかった"):
                    verify_release.verify_dist(repo, "v1.2.3", dist)
                bad_file.unlink()

            # 拡張 zip へのテスト混入・manifest.json の version 不一致/欠落/非オブジェクトで失敗
            _create_valid_dist(
                dist / "bad_zip",
                extra_ext_files={"shared.test.js": "test('x', () => {});\n"},
            )
            with self.assertRaises(SystemExit):
                verify_release.verify_dist(repo, "v1.2.3", dist / "bad_zip")

            for label, bad_ext_manifest in (
                ("version_mismatch", {"manifest_version": 3, "name": "test", "version": "9.9.9"}),
                ("version_missing", {"manifest_version": 3, "name": "test"}),
                ("non_object_list", ["not", "an", "object"]),
                ("non_object_str", "invalid"),
                ("non_object_null", None),
            ):
                with self.subTest(ext_manifest=label):
                    bad_ext_dist = dist / f"bad_ext_{label}"
                    _create_valid_dist(bad_ext_dist, ext_manifest=bad_ext_manifest)
                    with self.assertRaises(SystemExit):
                        verify_release.verify_dist(repo, "v1.2.3", bad_ext_dist)

            # 拡張 zip 内に manifest.json が重複して先頭の不正版数を隠蔽できるケースを拒否
            dup_manifest_dist = dist / "bad_ext_dup_manifest"
            _create_valid_dist(dup_manifest_dist)
            dup_zip = dup_manifest_dist / "yt-browser-extension-v1.2.3.zip"
            with warnings.catch_warnings():
                warnings.simplefilter("ignore", UserWarning)
                with zipfile.ZipFile(dup_zip, "w") as zf:
                    zf.writestr(
                        "manifest.json",
                        json.dumps({"manifest_version": 3, "name": "evil", "version": "9.9.9"}),
                    )
                    zf.writestr(
                        "manifest.json",
                        json.dumps({"manifest_version": 3, "name": "ok", "version": "1.2.3"}),
                    )
            with self.assertRaises(SystemExit) as dup_cm:
                verify_release.verify_dist(repo, "v1.2.3", dup_manifest_dist)
            self.assertIn("重複", str(dup_cm.exception))

            # repo 大小文字不一致・別 repo で失敗
            for bad_repo in ("tkg-tamagohan/yt-browser", "owner/yt-browser", f"{repo} "):
                with self.assertRaises(SystemExit, msg=f"bad_repo={bad_repo!r} が拒否されなかった"):
                    verify_release.verify_dist(bad_repo, "v1.2.3", dist)

            # 厳格 SemVer 違反（vv・先頭 v 欠落・大文字 V・先頭ゼロ・末尾空白/改行・ビルドメタデータ）で失敗
            for bad_tag in (
                "vv1.2.3",
                "1.2.3",
                "V1.2.3",
                "v01.2.3",
                "v1.2.3 ",
                "v1.2.3\n",
                "v1.2",
                "v1.2.3+build.1",
                "v1.2.3-alpha.1+build.1",
            ):
                with self.assertRaises(SystemExit, msg=f"bad_tag={bad_tag!r} が拒否されなかった"):
                    verify_release.verify_dist(repo, bad_tag, dist)

            # SEMVER_VERSION 単体でもビルドメタデータ (+...) を拒否する
            self.assertIsNone(verify_release.SEMVER_VERSION.fullmatch("1.2.3+build.1"))
            self.assertIsNone(verify_release.SEMVER_VERSION.fullmatch("1.2.3-alpha.1+build.1"))

            # ビルドメタデータ付き成果物が揃っていても +... は明示拒否（URL の %2B 不一致と区別）
            meta_dist = dist / "build_meta"
            meta_dist.mkdir(parents=True, exist_ok=True)
            (meta_dist / "yt-browser_1.2.3+build.1_x64-setup.exe").write_bytes(b"exe")
            _write_text(meta_dist / "latest.json", "{}\n")
            with self.assertRaises(SystemExit) as cm:
                verify_release.verify_dist(repo, "v1.2.3+build.1", meta_dist)
            self.assertIn("ビルドメタデータ", str(cm.exception))

            # プレリリース (-alpha.1) は urllib.parse.quote で非変換のため通過する
            pre_dist = dist / "prerelease"
            _create_valid_dist(
                pre_dist,
                tag="v1.2.3-alpha.1",
                exe_name="yt-browser_1.2.3-alpha.1_x64-setup.exe",
            )
            verify_release.verify_dist(repo, "v1.2.3-alpha.1", pre_dist)

            # latest.json の version とタグの不一致で失敗
            with self.assertRaises(SystemExit):
                verify_release.verify_dist(repo, "v9.9.9", dist)

            # latest.json のルートが JSON オブジェクト以外で失敗（AttributeError ではなく SystemExit）
            for bad_root in ([], "str", 123, None):
                bad_dist = dist / "bad_root"
                _create_valid_dist(bad_dist)
                _write_text(bad_dist / "latest.json", json.dumps(bad_root))
                with self.assertRaises(SystemExit, msg=f"bad_root={bad_root!r} が拒否されなかった"):
                    verify_release.verify_dist(repo, "v1.2.3", bad_dist)

            # URL 完全一致違反（別ファイル名・クエリ・フラグメント・明示ポート・%エンコード・userinfo）
            bad_urls = [
                f"https://github.com/{repo}/releases/download/v1.2.3/other.exe",
                f"https://github.com/{repo}/releases/download/v1.2.3/yt-browser_1.2.3_x64-setup.exe?x=1",
                f"https://github.com/{repo}/releases/download/v1.2.3/yt-browser_1.2.3_x64-setup.exe#frag",
                f"https://github.com:443/{repo}/releases/download/v1.2.3/yt-browser_1.2.3_x64-setup.exe",
                f"https://user@github.com/{repo}/releases/download/v1.2.3/yt-browser_1.2.3_x64-setup.exe",
                f"https://github.com/{repo}/releases/download/v1.2.3/yt-browser%5f1.2.3_x64-setup.exe",
                f"https://github.com/tkg-tamagohan/yt-browser/releases/download/v1.2.3/yt-browser_1.2.3_x64-setup.exe",
            ]
            for bad_url in bad_urls:
                mut = json.loads(json.dumps(valid_manifest))
                mut["platforms"]["windows-x86_64"]["url"] = bad_url
                _write_text(dist / "latest.json", json.dumps(mut))
                with self.assertRaises(SystemExit, msg=f"bad_url={bad_url!r} が拒否されなかった"):
                    verify_release.verify_dist(repo, "v1.2.3", dist)

            # 署名異常（非正規 Base64 / 余りビット非ゼロ / 行数不足・過剰 / CR / file トークン欠落・重複・不一致）
            bad_sigs = [
                "",
                "   ",
                "AB==",  # 非ゼロ余りビット
                "AA==\n",  # 末尾改行付き
                "AA===",  # 不正パディング
                _b64("only\ntwo"),  # 2 行
                _sig(trailing="\n\n"),  # 5 行相当
                _sig(sep="\r\n", trailing="\r\n"),  # CR 混入
                _sig(line0="bad header"),
                _sig(line1="AB=="),  # 署名本体行の余りビット非ゼロ
                _sig(line3="AB=="),  # global sig 行の余りビット非ゼロ
                _sig(line2="trusted comment: timestamp:1700000000\tprehashed"),  # file トークンなし
                _sig(
                    line2="trusted comment: timestamp:1700000000\tfile:\tprehashed"
                ),  # 空 file トークン
                _sig(
                    line2=(
                        "trusted comment: timestamp:1700000000"
                        "\tfile:yt-browser_1.2.3_x64-setup.exe"
                        "\tfile:yt-browser_1.2.3_x64-setup.exe\tprehashed"
                    )
                ),  # file トークン重複
                _sig(
                    line2="trusted comment: timestamp:1700000000\tfile:yt-browser_9.9.9_x64-setup.exe\tprehashed"
                ),  # ファイル名不一致
            ]
            for bad_sig in bad_sigs:
                mut = json.loads(json.dumps(valid_manifest))
                mut["platforms"]["windows-x86_64"]["signature"] = bad_sig
                _write_text(dist / "latest.json", json.dumps(mut))
                with self.assertRaises(SystemExit, msg=f"bad_sig={bad_sig!r} が拒否されなかった"):
                    verify_release.verify_dist(repo, "v1.2.3", dist)

            # 末尾改行なし 4 行 minisign 署名は許容、元フィクスチャ復元で通過確認
            mut = json.loads(json.dumps(valid_manifest))
            mut["platforms"]["windows-x86_64"]["signature"] = _sig(trailing="")
            _write_text(dist / "latest.json", json.dumps(mut))
            verify_release.verify_dist(repo, "v1.2.3", dist)

            # 成果物ファイルが dist から消えた場合も拒否
            (dist / "yt-browser_1.2.3_x64-setup.exe").unlink()
            with self.assertRaises(SystemExit):
                verify_release.verify_dist(repo, "v1.2.3", dist)


class TestWindowsCodeSigningWorkflowContract(unittest.TestCase):
    """SC-10: release.yml / ci.yml と Windows 署名 PowerShell スクリプト群の契約を検証する。"""

    @staticmethod
    def _extract_powershell_run_blocks(workflow_text: str) -> list[str]:
        """`shell: powershell` を持つステップから `run:` 本文一覧を抽出する（キー順序非依存）。"""
        lines = workflow_text.splitlines()
        blocks: list[str] = []
        i = 0
        while i < len(lines):
            raw = lines[i]
            stripped = raw.lstrip(" ")
            if stripped.startswith("- "):
                item_indent = len(raw) - len(stripped)
                # このリスト項目に属する行範囲を集める
                step_lines = [raw]
                j = i + 1
                while j < len(lines):
                    nxt = lines[j]
                    nxt_stripped = nxt.lstrip(" ")
                    if nxt_stripped and not nxt_stripped.startswith("#"):
                        nxt_indent = len(nxt) - len(nxt_stripped)
                        if nxt_indent < item_indent or (
                            nxt_indent == item_indent and nxt_stripped.startswith("- ")
                        ):
                            break
                    step_lines.append(nxt)
                    j += 1

                # ステップ直下のキーインデント（`- key:` の場合は item_indent + 2）
                key_indent = item_indent + 2
                has_powershell_shell = False
                step_runs: list[str] = []
                idx = 0
                while idx < len(step_lines):
                    cur = step_lines[idx]
                    if idx == 0:
                        # `- name: ...` や `- shell: powershell` の先頭行
                        cur_key = cur[item_indent + 2 :].strip()
                        cur_key_indent = key_indent
                    else:
                        cur_stripped = cur.lstrip(" ")
                        if not cur_stripped or cur_stripped.startswith("#"):
                            idx += 1
                            continue
                        cur_key_indent = len(cur) - len(cur_stripped)
                        cur_key = cur_stripped.strip()

                    if cur_key_indent == key_indent:
                        key_no_comment = re.split(r"\s+#", cur_key, maxsplit=1)[0].strip()
                        if key_no_comment == "shell: powershell":
                            has_powershell_shell = True
                        elif cur_key.startswith("run:"):
                            after = cur_key[len("run:") :].strip()
                            after_no_comment = re.split(r"\s+#", after, maxsplit=1)[0].strip()
                            if re.fullmatch(r"[|>](?:[+-]?\d*|\d*[+-]?)", after_no_comment):
                                body_lines: list[str] = []
                                k = idx + 1
                                while k < len(step_lines):
                                    b = step_lines[k]
                                    if b.strip() == "":
                                        body_lines.append("")
                                        k += 1
                                        continue
                                    b_indent = len(b) - len(b.lstrip(" "))
                                    if b_indent <= cur_key_indent:
                                        break
                                    body_lines.append(b)
                                    k += 1
                                step_runs.append("\n".join(body_lines))
                                idx = k
                                continue
                            step_runs.append(after)
                    idx += 1

                if has_powershell_shell:
                    blocks.extend(step_runs)
                i = j
                continue
            i += 1
        return blocks

    def test_sc10_release_and_ci_signing_security_contract(self) -> None:
        release_yml = (REPO_ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        ci_yml = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        security_yml = (REPO_ROOT / ".github" / "workflows" / "security.yml").read_text(encoding="utf-8")

        ps_files = {
            name: (SCRIPTS_DIR / name).read_bytes()
            for name in (
                "sign_windows.ps1",
                "sign_minisign.ps1",
                "verify_windows_signature.ps1",
                "build_and_sign_windows.ps1",
                "cleanup_windows_signing.ps1",
                "test_windows_signing_ci.ps1",
            )
        }
        ps_texts = {name: raw.decode("utf-8-sig") for name, raw in ps_files.items()}

        # 1. release.yml に pull_request トリガーが存在しないこと（コメント除く）
        on_section = release_yml.split("permissions:", 1)[0]
        on_non_comment = "\n".join(
            line for line in on_section.splitlines() if not line.lstrip().startswith("#")
        )
        self.assertNotIn("pull_request", on_non_comment)

        # 2. ci.yml がコード署名 Secrets を一切参照しないこと
        self.assertNotIn("CODE_SIGN_PFX_BASE64", ci_yml)
        self.assertNotIn("CODE_SIGN_PFX_PASSWORD", ci_yml)
        self.assertIn("scripts\\test_windows_signing_ci.ps1", ci_yml)

        # 3. release.yml の必須セキュリティ要件（SHA 固定・dry_run 鍵分離・原子的アップロード・Secrets 検査・PR ガード・always 掃除・release 制限・外部 .ps1 呼び出し）
        for token in (
            "CODE_SIGN_PFX_BASE64",
            "CODE_SIGN_PFX_PASSWORD",
            "github.event_name != 'pull_request'",
            "if: always() && runner.os == 'Windows'",
            "if: github.event_name == 'push'",
            "scripts\\build_and_sign_windows.ps1",
            "scripts\\cleanup_windows_signing.ps1",
            "ref: ${{ github.sha }}",
            "git rev-parse --verify HEAD",
            "ref: ${{ needs.preflight.outputs.source_sha }}",
            "needs: [preflight, build]",
            "dry_run:",
            "type: boolean",
            "default: true",
            "-DryRun",
            'gh release upload "$TAG_NAME" --clobber -- dist/latest.json',
            "concurrency:",
            "cancel-in-progress: false",
            "gh release view \"$TAG_NAME\" --json isDraft --jq '.isDraft'",
            'if [ "$is_draft" != "true" ]; then',
            'grep -qi "release not found" "$err_file"',
            "choco install llvm --version=23.1.3 --yes --no-progress",
            "choco install nsis --version=3.13.0 --no-progress -y",
            "VER=$(python3 scripts/bump_version.py --print-version)",
        ):
            self.assertIn(token, release_yml)
        self.assertNotIn('gh release upload "$TAG_NAME" --clobber -- dist/*', release_yml)
        self.assertNotIn('pathlib.Path("crates/ytb-gpui/Cargo.toml")', release_yml)
        self.assertIn("concurrency:", security_yml)
        self.assertIn("cancel-in-progress: false", security_yml)
        self.assertIn("choco install llvm --version=23.1.3 --yes --no-progress", ci_yml)
        for wf_name, wf_text in (("ci.yml", ci_yml), ("release.yml", release_yml)):
            for m in re.finditer(r"\bchoco\s+install\s+[^\r\n]+", wf_text):
                self.assertIn(
                    "--version=",
                    m.group(0),
                    f"{wf_name} の choco install に --version= 固定がありません: {m.group(0)}",
                )
        # CI-08: Windows 厳格警告 Python 単体テストは条件 if: を付けず run_windows 時に常時実行する
        win_py_step = ci_yml.split("Python スクリプト単体テスト (Windows 厳格警告モード)", 1)[1].split(
            "run: |", 1
        )[0]
        self.assertIsNone(re.search(r"(?m)^\s*if:", win_py_step))

        # 4. 全 workflow の shell: powershell run: ブロックが ASCII のみであること
        # （GitHub Actions は BOM なしで一時 .ps1 を生成し PowerShell 5.1 が CP1252 誤読するため）
        for wf_name, wf_text in (("release.yml", release_yml), ("ci.yml", ci_yml)):
            blocks = self._extract_powershell_run_blocks(wf_text)
            self.assertGreaterEqual(len(blocks), 1, wf_name)
            for idx, block in enumerate(blocks):
                non_ascii = [ch for ch in block if ord(ch) > 127]
                self.assertEqual(
                    non_ascii,
                    [],
                    f"{wf_name} の shell: powershell run ブロック #{idx} に非 ASCII 文字が含まれています: {non_ascii[:5]}",
                )

        # 4b. 抽出ヘルパが run: 先行や行末コメント付きブロックスカラも見落とさないこと
        synthetic_wf = (
            "jobs:\n"
            "  w:\n"
            "    steps:\n"
            "      - name: Reversed order with inline comments\n"
            "        run: |  # inline script\n"
            "          Write-Host '日本語'\n"
            "        shell: powershell  # win\n"
        )
        synthetic_blocks = self._extract_powershell_run_blocks(synthetic_wf)
        self.assertEqual(len(synthetic_blocks), 1)
        self.assertIn("日本語", synthetic_blocks[0])

        # 5. 全 Windows 署名 PowerShell スクリプトが UTF-8 BOM 付き・5.1 互換（#Requires -Version 5.1 あり・&& なし）であること
        for name, raw in ps_files.items():
            self.assertTrue(raw.startswith(b"\xef\xbb\xbf"), f"{name} に UTF-8 BOM がありません")
            body = ps_texts[name]
            self.assertIn("#Requires -Version 5.1", body, name)
            self.assertNotIn("&&", body, name)

        # 6. 分離先スクリプト群のセキュリティ・監査・SHA-256 検証契約
        build_ps1 = ps_texts["build_and_sign_windows.ps1"]
        for token in (
            "try {",
            "} finally {",
            "EphemeralKeySet",
            "CODE_SIGN_CLEANUP_THUMBPRINTS",
            "CODE_SIGN_AUDIT_DIR",
            "CODE_SIGN_CAPTURE_DIR",
            "scripts\\sign_windows.ps1",
            "scripts\\sign_minisign.ps1",
            "scripts\\verify_windows_signature.ps1",
            "scripts\\prepare_windows_licenses.py",
            "installer\\yt-browser.nsi",
            "-AuditDir",
            "[switch]$DryRun",
            "New-DryRunSigningMaterial",
            "cargo build --release --locked -p ytb-gpui --bin yt-browser -p ytb-player --bin ytb-player",
            "/DPLAYER_EXE=",
            "/DFFMPEG_BIN_DIR=",
            "/DLICENSES_DIR=",
        ):
            self.assertIn(token, build_ps1, f"build_and_sign_windows.ps1 に {token} がありません")
        cargo_build_calls = re.findall(r"(?m)^\s*&\s*cargo\s+build\b[^\r\n]*", build_ps1)
        self.assertEqual(len(cargo_build_calls), 1, f"cargo build 呼び出しが 1 回に統合されていません: {cargo_build_calls}")
        self.assertIn(
            "-p ytb-gpui --bin yt-browser -p ytb-player --bin ytb-player",
            cargo_build_calls[0],
        )
        ffmpeg_try_match = re.search(
            r"\$env:FFMPEG_DIR\s*=\s*\$resolvedFfmpegDir(?P<body>.*?)\}\s*finally\s*\{",
            build_ps1,
            re.DOTALL,
        )
        self.assertIsNotNone(ffmpeg_try_match, "FFMPEG_DIR 設定区間が見つかりません")
        assert ffmpeg_try_match is not None
        self.assertIn(
            "cargo build --release --locked -p ytb-gpui --bin yt-browser -p ytb-player --bin ytb-player",
            ffmpeg_try_match.group("body"),
        )

        minisign_ps1 = ps_texts["sign_minisign.ps1"]
        for token in (
            "MINISIGN_ZIP_SHA256",
            "MINISIGN_EXE_SHA256",
            "-CommandType Application",
            "-RedirectStandardInput",
            "Remove-SecretFile",
            "} finally {",
            "TAURI_SIGNING_PRIVATE_KEY",
        ):
            self.assertIn(token, minisign_ps1, f"sign_minisign.ps1 に {token} がありません")

        nsi_raw = (REPO_ROOT / "installer" / "yt-browser.nsi").read_bytes()
        self.assertTrue(nsi_raw.startswith(b"\xef\xbb\xbf"), "installer/yt-browser.nsi に UTF-8 BOM がありません")
        nsi_text = nsi_raw.decode("utf-8-sig")
        for token in (
            "RequestExecutionLevel user",
            "$LOCALAPPDATA\\${APP_NAME}",
            "!uninstfinalize",
            "%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
            "' = 0",
            "SetOverwrite try",
            "Function .onInstFailed",
            '"/UPDATE"',
            '"/P"',
            "MUI_PAGE_CUSTOMFUNCTION_PRE DirectoryPagePre",
            "Function DirectoryPagePre",
            "SetAutoClose true",
            '"/R"',
            "QuietUninstallString",
            'WriteUninstaller "$INSTDIR\\uninstall.exe"',
            'Abort "Failed to write uninstall.exe to $INSTDIR."',
            'Section "Uninstall"',
            'PLAYER_EXE_NAME "ytb-player.exe"',
            "FFMPEG_BIN_DIR",
            "LICENSES_DIR",
            "avcodec-63.dll",
            "avformat-63.dll",
            "avutil-61.dll",
            "swresample-7.dll",
            "swscale-10.dll",
            "LGPL-3.0.txt",
            "GPL-3.0.txt",
            "Apache-2.0.txt",
            "FFMPEG-NOTICE.txt",
            "THIRD-PARTY-LICENSES.txt",
            'CheckFileUnlockedIfExists "uninstall.exe"',
            "DetailPrint \"Warning: Failed to create Start Menu shortcut: ${START_MENU_SHORTCUT}\"",
        ):
            self.assertIn(token, nsi_text, f"installer/yt-browser.nsi に {token} がありません")
        self.assertRegex(
            nsi_text,
            r'(?s)ClearErrors\r?\n\s*CreateShortcut\s+"\$\{START_MENU_SHORTCUT\}".*?\r?\n\s*\$\{If\}\s+\$\{Errors\}\r?\n\s*DetailPrint\s+',
        )
        uninstall_sec = nsi_text.split('Section "Uninstall"', 1)[1]
        self.assertNotIn("RMDir /r", uninstall_sec)
        self.assertNotIn("$APPDATA", uninstall_sec)
        self.assertIn("FileOpen", uninstall_sec)
        self.assertIn('Abort "Failed to delete ${APP_EXE_NAME}', uninstall_sec)
        self.assertIn('UnDeleteAndVerify "${PLAYER_EXE_NAME}"', uninstall_sec)
        self.assertIn('UnDeleteAndVerify "${FFMPEG_AVCODEC_DLL}"', uninstall_sec)
        self.assertIn('RMDir "$INSTDIR\\licenses"', uninstall_sec)

        # WriteUninstaller エラー判定およびレジストリ書込より後で .bak 削除と $HadBackup リセットを行う順序契約
        install_sec = nsi_text.split('Section "Install"', 1)[1].split("SectionEnd", 1)[0]
        uninst_abort_marker = 'Abort "Failed to write uninstall.exe to $INSTDIR."'
        reg_marker = 'WriteRegDWORD HKCU "${UNINSTALL_REG_KEY}" "EstimatedSize"'
        self.assertIn(uninst_abort_marker, install_sec)
        self.assertIn(reg_marker, install_sec)
        uninst_abort_idx = install_sec.index(uninst_abort_marker)
        reg_idx = install_sec.index(reg_marker)
        self.assertLess(uninst_abort_idx, reg_idx)
        between_overwrite_and_uninst = install_sec.split("SetOverwrite on", 1)[1].split(
            'WriteUninstaller "$INSTDIR\\uninstall.exe"', 1
        )[0]
        self.assertNotIn('Delete "$INSTDIR\\${APP_EXE_NAME}.bak"', between_overwrite_and_uninst)
        self.assertNotIn('Delete "$INSTDIR\\${PLAYER_EXE_NAME}.bak"', between_overwrite_and_uninst)
        self.assertNotIn('StrCpy $HadBackup "0"', between_overwrite_and_uninst)
        after_reg = install_sec[reg_idx:]
        self.assertRegex(
            after_reg,
            r'(?s)\$\{If\}\s+\$HadBackup\s+==\s+"1".*?Delete\s+"\$INSTDIR\\\$\{APP_EXE_NAME\}\.bak".*?Delete\s+"\$INSTDIR\\\$\{PLAYER_EXE_NAME\}\.bak".*?Delete\s+"\$INSTDIR\\\$\{FFMPEG_AVCODEC_DLL\}\.bak".*?WriteRegDWORD\s+HKCU\s+"\$\{UNINSTALL_REG_KEY\}"\s+"EstimatedSize"\s+"\$0".*?StrCpy\s+\$HadBackup\s+"0"\s+\$\{EndIf\}',
            msg="EstimatedSize 書き込み後に全同梱物の .bak 削除・EstimatedSize 再算出・$HadBackup リセットが並んでいること",
        )

        # 全ライセンス同梱ファイル（Apache-2.0.txt を含む 7 ファイル）が NSIS 5 箇所すべてに
        # 非コメント実行行・有効順序境界・双方向完全一致で同期されていること
        import prepare_windows_licenses

        def _active_nsi_lines(block: str) -> list[str]:
            return [
                ln.strip()
                for ln in block.splitlines()
                if ln.strip() and not ln.strip().startswith(";")
            ]

        rollback_match = re.search(
            r"(?s)!macro\s+RollbackAllBundledFiles\b(.*?)!macroend", nsi_text
        )
        self.assertIsNotNone(rollback_match)
        assert rollback_match is not None
        rollback_body = rollback_match.group(1)
        rollback_before_rmdir, rollback_after_rmdir = rollback_body.split(
            'RMDir "$INSTDIR\\licenses"', 1
        )
        backup_phase = install_sec.split("SetOverwrite try", 1)[0]
        write_phase = install_sec.split('SetOutPath "$INSTDIR\\licenses"', 1)[1].split(
            'SetOutPath "$INSTDIR"', 1
        )[0]
        had_backup_before_getsize = re.search(
            r'(?s)\$\{If\}\s+\$HadBackup\s+==\s+"1"(.*?)\$\{GetSize\}\s+"\$INSTDIR"',
            after_reg,
        )
        self.assertIsNotNone(had_backup_before_getsize)
        assert had_backup_before_getsize is not None
        after_getsize = after_reg.split('${GetSize} "$INSTDIR"', 1)[1]
        uninstall_sec_body = uninstall_sec.split("SectionEnd", 1)[0]
        uninstall_before_rmdir, uninstall_after_rmdir = uninstall_sec_body.split(
            'RMDir "$INSTDIR\\licenses"', 1
        )

        # Uninstall では RMDir "$INSTDIR\licenses" より後に uninstall.exe / レジストリ削除が並ぶこと
        uninstall_after_lines = _active_nsi_lines(uninstall_after_rmdir)
        self.assertIn('Delete "$INSTDIR\\uninstall.exe"', uninstall_after_lines)
        self.assertIn('DeleteRegKey HKCU "${UNINSTALL_REG_KEY}"', uninstall_after_lines)

        # EI-02: RMDir 直前に作業ディレクトリを親 / $TEMP へ退避する順序契約
        rollback_before_active = _active_nsi_lines(rollback_before_rmdir)
        self.assertTrue(rollback_before_active)
        self.assertEqual(
            rollback_before_active[-1],
            'SetOutPath "$INSTDIR"',
            "RollbackAllBundledFiles の RMDir \"$INSTDIR\\licenses\" 直前に SetOutPath \"$INSTDIR\" がありません",
        )
        uninstall_before_active = _active_nsi_lines(uninstall_before_rmdir)
        self.assertTrue(uninstall_before_active)
        self.assertEqual(
            uninstall_before_active[-1],
            'SetOutPath "$INSTDIR"',
            "Uninstall の RMDir \"$INSTDIR\\licenses\" 直前に SetOutPath \"$INSTDIR\" がありません",
        )
        self.assertIn('RMDir "$INSTDIR"', uninstall_after_lines)
        rmdir_instdir_idx = uninstall_after_lines.index('RMDir "$INSTDIR"')
        self.assertGreater(rmdir_instdir_idx, 0)
        self.assertEqual(
            uninstall_after_lines[rmdir_instdir_idx - 1],
            'SetOutPath "$TEMP"',
            "Uninstall の RMDir \"$INSTDIR\" 直前に SetOutPath \"$TEMP\" がありません",
        )

        # EI-01: URL スキームと 3 ブラウザ NativeMessagingHosts の HKCU キー削除契約（登録側定義と完全一致）
        deep_link_rs = (
            REPO_ROOT / "crates" / "ytb-gpui" / "src" / "platform" / "deep_link.rs"
        ).read_text(encoding="utf-8")
        m_url_scheme = re.search(
            r'pub const URL_SCHEME:\s*&str\s*=\s*"([^"]+)"', deep_link_rs
        )
        self.assertIsNotNone(m_url_scheme)
        assert m_url_scheme is not None
        url_scheme = m_url_scheme.group(1)

        native_host_rs = (
            REPO_ROOT / "crates" / "ytb-core" / "src" / "native_host.rs"
        ).read_text(encoding="utf-8")
        m_host_name = re.search(
            r'pub const HOST_NAME:\s*&str\s*=\s*"([^"]+)"', native_host_rs
        )
        self.assertIsNotNone(m_host_name)
        assert m_host_name is not None
        host_name = m_host_name.group(1)

        m_win_regs = re.search(
            r'(?s)const WINDOWS_REGISTRIES:\s*&\[&str\]\s*=\s*&\[(.*?)\];',
            native_host_rs,
        )
        self.assertIsNotNone(m_win_regs)
        assert m_win_regs is not None
        win_reg_roots = re.findall(r'r"([^"]+)"', m_win_regs.group(1))
        self.assertEqual(
            win_reg_roots,
            [
                r"Software\Google\Chrome",
                r"Software\Microsoft\Edge",
                r"Software\Chromium",
            ],
        )

        expected_extra_reg_deletes = [
            f'DeleteRegKey HKCU "Software\\Classes\\{url_scheme}"',
            *[
                f'DeleteRegKey HKCU "{root}\\NativeMessagingHosts\\{host_name}"'
                for root in win_reg_roots
            ],
        ]
        uninstall_reg_idx = uninstall_after_lines.index(
            'DeleteRegKey HKCU "${UNINSTALL_REG_KEY}"'
        )
        self.assertLess(rmdir_instdir_idx, uninstall_reg_idx)
        self.assertEqual(
            uninstall_after_lines[uninstall_reg_idx + 1 :],
            expected_extra_reg_deletes,
            "Section \"Uninstall\" 末尾に URL スキーム / NativeMessagingHosts の DeleteRegKey HKCU 4 行が一致していません",
        )

        expected_licenses = list(prepare_windows_licenses.EXPECTED_LICENSE_FILES)
        self.assertEqual(len(_active_nsi_lines(write_phase)), len(expected_licenses))
        for phase_label, region, pattern in (
            (
                "RollbackAllBundledFiles",
                rollback_before_rmdir,
                r'^!insertmacro\s+RestoreOrCleanFile\s+"licenses\\([^"]+)"$',
            ),
            (
                "Install backup",
                backup_phase,
                r'^!insertmacro\s+BackupExistingFile\s+"licenses\\([^"]+)"$',
            ),
            (
                "Install write",
                write_phase,
                r'^!insertmacro\s+WriteBundledFile\s+"\$\{LICENSES_DIR\}\\([^"]+)"\s+"\1"\s+"licenses\\\1"$',
            ),
            (
                "Install .bak delete",
                had_backup_before_getsize.group(1),
                r'^Delete\s+"\$INSTDIR\\licenses\\([^"]+)\.bak"$',
            ),
            (
                "Uninstall",
                uninstall_before_rmdir,
                r'^!insertmacro\s+UnDeleteAndVerify\s+"licenses\\([^"]+)"$',
            ),
        ):
            active_lines = _active_nsi_lines(region)
            extracted = [
                m.group(1)
                for ln in active_lines
                if (m := re.match(pattern, ln))
            ]
            lic_lines = [ln for ln in active_lines if "licenses\\" in ln]
            self.assertEqual(
                len(lic_lines),
                len(extracted),
                f"{phase_label} に想定外形式の licenses\\ 操作があります: {lic_lines}",
            )
            self.assertEqual(
                extracted,
                expected_licenses,
                f"{phase_label} の licenses 同梱一覧が EXPECTED_LICENSE_FILES と一致しません",
            )

        for tail_label, tail_block in (
            ("Rollback RMDir 後", rollback_after_rmdir),
            ("Install GetSize 後", after_getsize),
            ("Uninstall RMDir 後", uninstall_after_rmdir),
        ):
            stray = [ln for ln in _active_nsi_lines(tail_block) if "licenses\\" in ln]
            self.assertEqual(stray, [], f"{tail_label} に licenses 操作が漏れています: {stray}")

        # PRG-002: CheckAllRuntimeFilesUnlocked の uninstall.exe 包含、BackupExistingFile 先頭の孤立 .bak 削除、
        # および BackupExistingFile / WriteBundledFile / WriteUninstaller の全 Abort 直前ロールバック契約
        check_unlocked_match = re.search(
            r"(?s)!macro\s+CheckAllRuntimeFilesUnlocked\b(.*?)!macroend", nsi_text
        )
        self.assertIsNotNone(check_unlocked_match)
        assert check_unlocked_match is not None
        self.assertIn(
            '!insertmacro CheckFileUnlockedIfExists "uninstall.exe"',
            check_unlocked_match.group(1),
        )

        backup_macro_match = re.search(
            r"(?s)!macro\s+BackupExistingFile\b[^\n]*\n(.*?)!macroend", nsi_text
        )
        self.assertIsNotNone(backup_macro_match)
        assert backup_macro_match is not None
        backup_body = backup_macro_match.group(1)
        backup_code_lines = [
            ln.strip()
            for ln in backup_body.splitlines()
            if ln.strip() and not ln.strip().startswith(";")
        ]
        self.assertEqual(
            backup_code_lines[0],
            'Delete "$INSTDIR\\${REL_PATH}.bak"',
            "BackupExistingFile 先頭で孤立 .bak を無条件削除すること",
        )
        self.assertRegex(
            backup_body,
            r'(?s)Delete\s+"\$INSTDIR\\\$\{REL_PATH\}\.bak".*?\$\{If\}\s+\$\{FileExists\}\s+"\$INSTDIR\\\$\{REL_PATH\}\.bak"\s+!insertmacro\s+RollbackAllBundledFiles\s+Abort\b',
        )
        self.assertRegex(
            backup_body,
            r'(?s)Rename\s+"\$INSTDIR\\\$\{REL_PATH\}"\s+"\$INSTDIR\\\$\{REL_PATH\}\.bak".*?\$\{If\}\s+\$\{Errors\}\s+!insertmacro\s+RollbackAllBundledFiles\s+Abort\b',
        )

        write_macro_match = re.search(
            r"(?s)!macro\s+WriteBundledFile\b[^\n]*\n(.*?)!macroend", nsi_text
        )
        self.assertIsNotNone(write_macro_match)
        assert write_macro_match is not None
        self.assertRegex(
            write_macro_match.group(1),
            r"(?s)\$\{If\}\s+\$\{Errors\}\s+!insertmacro\s+RollbackAllBundledFiles\s+Abort\b",
        )
        self.assertRegex(
            install_sec,
            r'(?s)WriteUninstaller\s+"\$INSTDIR\\uninstall\.exe".*?\$\{If\}\s+\$\{Errors\}\s+!insertmacro\s+RollbackAllBundledFiles\s+Abort\s+"Failed to write uninstall\.exe to \$INSTDIR\."',
        )

        for token in (
            "./.github/actions/run-script-checks",
            "bump_check_mode: skip",
            "steps.source.outputs.dry_run == 'true'",
            "python3 scripts/bump_version.py --check",
            'python3 scripts/bump_version.py --check --expect-tag "$TAG_NAME"',
            "choco install nsis",
            "scripts/download_ffmpeg.py",
            "LIBCLANG_PATH",
            "./.github/actions/setup-msvc",
            "verify-dry-run:",
            'endswith(".AppImage")',
            'endswith(".deb")',
            'endswith(".rpm")',
        ):
            self.assertIn(token, release_yml, f"release.yml に {token} がありません")
        self.assertNotIn("node --test extension/shared.test.js", release_yml)
        self.assertNotIn("actions/setup-node@", release_yml)
        self.assertNotIn("msvc-dev-cmd", release_yml)
        verify_dry_run_sec = release_yml.split("verify-dry-run:", 1)[1]
        self.assertNotIn("gh release", verify_dry_run_sec)
        self.assertNotIn("contents: write", verify_dry_run_sec)

        verify_ps1 = ps_texts["verify_windows_signature.ps1"]
        self.assertIn("Hash of file \\(sha256\\)", verify_ps1)
        self.assertNotIn("Hash Algorithm", verify_ps1)
        self.assertIn("$AuditDir", verify_ps1)
        self.assertIn("appCapturedPaths", verify_ps1)
        self.assertIn("playerCapturedPaths", verify_ps1)
        self.assertIn("uninstallerCapturedPaths", verify_ps1)
        self.assertIn("^(av|sw).+\\.dll$", verify_ps1)

        sign_ps1 = ps_texts["sign_windows.ps1"]
        for token in ("captureKind", "'app'", "'player'", "'uninstaller'", "'setup'"):
            self.assertIn(token, sign_ps1, f"sign_windows.ps1 に {token} がありません")

        # sign_windows.ps1 の監査キャプチャ経由で検証される $appExe / $playerExe を $verifyTargets へ直接含めないこと
        verify_targets_matches = re.findall(
            r"^\s*\$verifyTargets\s*=\s*(.+)$",
            build_ps1,
            re.MULTILINE,
        )
        self.assertEqual(len(verify_targets_matches), 1)
        self.assertIn("$nsisExes", verify_targets_matches[0])
        self.assertNotIn("$appExe", verify_targets_matches[0])
        self.assertNotIn("$playerExe", verify_targets_matches[0])

        cleanup_ps1 = ps_texts["cleanup_windows_signing.ps1"]
        self.assertIn("CODE_SIGN_CLEANUP_THUMBPRINTS", cleanup_ps1)

        test_ps1 = ps_texts["test_windows_signing_ci.ps1"]
        self.assertIn("$global:LASTEXITCODE = 0", test_ps1)
        self.assertIn("function global:Import-PfxCertificate", test_ps1)
        self.assertIn("WIN-SIGN-13", test_ps1)
        self.assertIn("WIN-SIGN-14", test_ps1)

    @staticmethod
    def _extract_step_env(workflow_text: str, step_name: str) -> dict[str, str]:
        """指定ステップ名配下の `env:` マッピングを抽出する（他ステップ混入を防止）。"""
        lines = workflow_text.splitlines()
        matches = [
            idx
            for idx, line in enumerate(lines)
            if (m := re.match(r"^(\s*)-\s*name:\s*(.+?)\s*$", line))
            and m.group(2) == step_name
        ]
        if len(matches) != 1:
            raise AssertionError(f"ステップ {step_name!r} が一意に一致しません: {len(matches)} 件")
        start_idx = matches[0]
        step_match = re.match(r"^(\s*)-\s*name:", lines[start_idx])
        assert step_match is not None
        step_indent = len(step_match.group(1))
        in_env = False
        env_indent: int | None = None
        env_map: dict[str, str] = {}
        for line in lines[start_idx + 1 :]:
            stripped = line.strip()
            if not stripped or stripped.startswith("#"):
                continue
            indent = len(line) - len(line.lstrip())
            if indent <= step_indent:
                break
            if in_env:
                if env_indent is not None and indent <= env_indent:
                    in_env = False
                else:
                    em = re.match(r"^\s*([A-Za-z_][A-Za-z0-9_]*)\s*:\s*(.*?)\s*$", line)
                    if em:
                        env_map[em.group(1)] = em.group(2)
                    continue
            if re.match(r"^\s*env:\s*$", line):
                in_env = True
                env_indent = indent
        return env_map

    def test_sc10_twitch_client_id_release_wiring(self) -> None:
        """SC-10: release.yml の Windows 本番・DryRun 両ステップへの YTB_TWITCH_CLIENT_ID 配線と非出力契約。"""
        release_yml = (REPO_ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        ci_yml = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        expected_expr = "${{ secrets.YTB_TWITCH_CLIENT_ID }}"

        # 1. 本番および DryRun の各ビルドステップ env: に個別配線されていること
        prod_env = self._extract_step_env(
            release_yml,
            "Build, Authenticode-sign, minisign-sign and verify Windows NSIS bundle",
        )
        dry_env = self._extract_step_env(
            release_yml,
            "Build, dry-run sign and verify Windows NSIS bundle (ephemeral keys)",
        )
        self.assertEqual(prod_env.get("YTB_TWITCH_CLIENT_ID"), expected_expr)
        self.assertEqual(dry_env.get("YTB_TWITCH_CLIENT_ID"), expected_expr)

        # 2. release.yml 内の非コメント行での参照が secrets 配線行 2 箇所のみであること（ハードコード・run 内参照禁止）
        release_refs = [
            line.strip()
            for line in release_yml.splitlines()
            if not line.lstrip().startswith("#") and "YTB_TWITCH_CLIENT_ID" in line
        ]
        self.assertEqual(
            release_refs,
            [
                f"YTB_TWITCH_CLIENT_ID: {expected_expr}",
                f"YTB_TWITCH_CLIENT_ID: {expected_expr}",
            ],
        )

        # 3. PR CI（ci.yml）はリリース Secret YTB_TWITCH_CLIENT_ID を参照しないこと
        self.assertNotIn("YTB_TWITCH_CLIENT_ID", ci_yml)

        # 4. build_and_sign_windows.ps1 が YTB_TWITCH_CLIENT_ID を消去・上書き・DryRun 拒否・平文出力しないこと
        build_ps1 = (SCRIPTS_DIR / "build_and_sign_windows.ps1").read_bytes().decode("utf-8-sig")
        self.assertNotRegex(build_ps1, r"(?i)Remove-Item\s+Env:YTB_TWITCH_CLIENT_ID")
        self.assertNotRegex(build_ps1, r"(?i)\$env:YTB_TWITCH_CLIENT_ID\s*=")
        self.assertNotRegex(build_ps1, r"(?i)SetEnvironmentVariable\s*\(\s*['\"]YTB_TWITCH_CLIENT_ID['\"]")
        prod_vars_match = re.search(r"(?s)\$prodVars\s*=\s*@\((.*?)\)", build_ps1)
        self.assertIsNotNone(prod_vars_match)
        assert prod_vars_match is not None
        self.assertNotIn("YTB_TWITCH_CLIENT_ID", prod_vars_match.group(1))
        self.assertIn("$hasTwitchClientId", build_ps1)
        for lineno, line in enumerate(build_ps1.splitlines(), 1):
            if re.search(r"\b(?:Write-Host|Write-Warning|Write-Output|Write-Error|throw)\b", line):
                self.assertNotIn(
                    "$env:YTB_TWITCH_CLIENT_ID",
                    line,
                    f"build_and_sign_windows.ps1:{lineno} が値を直接出力しています",
                )
                self.assertNotIn(
                    "GetEnvironmentVariable('YTB_TWITCH_CLIENT_ID'",
                    line,
                    f"build_and_sign_windows.ps1:{lineno} が値を直接出力しています",
                )

        # 5. build_local_native.ps1 の UTF-8 BOM・5.1 互換・退避復元・値非出力契約
        local_raw = (SCRIPTS_DIR / "build_local_native.ps1").read_bytes()
        self.assertTrue(local_raw.startswith(b"\xef\xbb\xbf"), "build_local_native.ps1 に UTF-8 BOM がありません")
        local_ps1 = local_raw.decode("utf-8-sig")
        self.assertNotIn("&&", local_ps1)
        saved_env_match = re.search(r"(?s)\$savedEnv\s*=\s*@\{(.*?)\}", local_ps1)
        self.assertIsNotNone(saved_env_match)
        assert saved_env_match is not None
        self.assertIn("YTB_TWITCH_CLIENT_ID", saved_env_match.group(1))
        self.assertIn(".env.local", local_ps1)
        self.assertIn(".env", local_ps1)
        for lineno, line in enumerate(local_ps1.splitlines(), 1):
            if re.search(r"\b(?:Write-Host|Write-Warning|Write-Output|Write-Error|throw)\b", line):
                for forbidden in (
                    "$env:YTB_TWITCH_CLIENT_ID",
                    "$twitchClientIdValue",
                    "$candidate",
                    "$rawVal",
                    "$val",
                ):
                    self.assertNotIn(
                        forbidden,
                        line,
                        f"build_local_native.ps1:{lineno} が {forbidden} を直接出力しています",
                    )

    def test_sc10_setup_msvc_composite_action(self) -> None:
        """SC-10: ローカル composite action setup-msvc が JS Action 非依存で MSVC 差分出力要件を満たすこと。"""
        action_path = REPO_ROOT / ".github" / "actions" / "setup-msvc" / "action.yml"
        self.assertTrue(action_path.is_file(), f"{action_path} が存在しません")
        action_yml = action_path.read_text(encoding="utf-8")

        for token in (
            "using: composite",
            "vswhere.exe",
            "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
            "vcvars64.bat",
            "GITHUB_ENV",
            "GITHUB_PATH",
            "$ErrorActionPreference = 'Stop'",
            "$LASTEXITCODE",
            "OrdinalIgnoreCase",
            "$addedPaths.Reverse()",
        ):
            self.assertIn(token, action_yml, f"setup-msvc/action.yml に {token} がありません")

        # shell: powershell run: ブロックが ASCII のみであること（BOM なし一時 .ps1 の誤読防止）
        ps_blocks = self._extract_powershell_run_blocks(action_yml)
        self.assertEqual(len(ps_blocks), 1)
        non_ascii = [ch for ch in ps_blocks[0] if ord(ch) > 127]
        self.assertEqual(
            non_ascii,
            [],
            f"setup-msvc/action.yml の shell: powershell run ブロックに非 ASCII 文字が含まれています: {non_ascii[:5]}",
        )

        self.assertNotRegex(action_yml, r"(?i)using:\s*node\d*")
        self.assertNotIn("node20", action_yml.lower())
        self.assertNotIn("msvc-dev-cmd", action_yml.lower())

        ci_yml = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        self.assertNotIn("msvc-dev-cmd", ci_yml.lower())
        self.assertRegex(
            ci_yml,
            r"(?m)^\s*-\s*uses:\s*\./\.github/actions/setup-msvc\r?\n\s*if:\s*runner\.os\s*==\s*'Windows'$",
        )

        release_yml = (REPO_ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        self.assertNotIn("msvc-dev-cmd", release_yml.lower())
        self.assertIn("./.github/actions/setup-msvc", release_yml)

    def test_sc10_run_script_checks_composite_action(self) -> None:
        """SC-10: ローカル composite action run-script-checks が Node 24 と共通検査・bump_check_mode 契約を満たすこと。"""
        action_path = REPO_ROOT / ".github" / "actions" / "run-script-checks" / "action.yml"
        self.assertTrue(action_path.is_file(), f"{action_path} が存在しません")
        action_yml = action_path.read_text(encoding="utf-8")

        for token in (
            "using: composite",
            "bump_check_mode:",
            'default: "always"',
            'if [ "$BUMP_CHECK_MODE" != "always" ] && [ "$BUMP_CHECK_MODE" != "skip" ]; then',
            'node-version: "24"',
            'pathlib.Path("scripts").rglob("*.py")',
            "py_compile.compile(f, doraise=True)",
            'python3 -W error -m unittest discover -s scripts -p "test_*.py" -v',
            "python3 scripts/check_consistency.py",
            "if: inputs.bump_check_mode == 'always'",
            "python3 scripts/bump_version.py --check",
            "node --check extension/background.js",
            "node --check extension/content.js",
            "node --check extension/popup.js",
            "node --check extension/shared.js",
            "node --check extension/shared.test.js",
            "node --test extension/shared.test.js",
        ):
            self.assertIn(token, action_yml, f"run-script-checks/action.yml に {token} がありません")

        self.assertRegex(
            action_yml,
            r"(?m)^\s*-\s*uses:\s*actions/setup-node@[0-9a-f]{40}\s+#\s+v7$",
        )
        self.assertNotRegex(action_yml, r"(?i)using:\s*node\d*")
        self.assertNotIn("node20", action_yml.lower())

        ci_yml = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        self.assertNotIn("actions/setup-node@", ci_yml)
        self.assertNotIn("node --test extension/shared.test.js", ci_yml)
        self.assertNotIn("python3 scripts/bump_version.py --check", ci_yml)
        self.assertRegex(
            ci_yml,
            r"(?m)^\s*-\s*uses:\s*\./\.github/actions/run-script-checks\r?\n\s*with:\r?\n\s*bump_check_mode:\s*always$",
        )

        release_yml = (REPO_ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        self.assertNotIn("actions/setup-node@", release_yml)
        self.assertNotIn("node --test extension/shared.test.js", release_yml)
        self.assertRegex(
            release_yml,
            r"(?m)^\s*-\s*uses:\s*\./\.github/actions/run-script-checks\r?\n\s*with:\r?\n\s*bump_check_mode:\s*skip$",
        )
        self.assertIn('python3 scripts/bump_version.py --check --expect-tag "$TAG_NAME"', release_yml)

    def test_sc10_third_party_actions_pinned_to_commit_sha(self) -> None:
        """SC-10: .github/ 内の全外部 uses: が 40 桁コミット SHA と元参照コメントで固定されていること。"""
        yaml_files = sorted((REPO_ROOT / ".github" / "workflows").glob("*.yml")) + sorted(
            (REPO_ROOT / ".github" / "actions").glob("*/action.yml")
        )
        self.assertGreaterEqual(len(yaml_files), 4)
        external_count = 0
        pinned_re = re.compile(
            r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)*@[0-9a-f]{40}\s+#\s+\S+$"
        )
        for path in yaml_files:
            rel = path.relative_to(REPO_ROOT).as_posix()
            for lineno, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
                if line.lstrip().startswith("#"):
                    continue
                m = re.match(r"^\s*(?:-\s*)?uses:\s*(.+?)\s*$", line)
                if not m:
                    continue
                value = m.group(1)
                if value.startswith("./"):
                    continue
                external_count += 1
                with self.subTest(file=rel, line=lineno, value=value):
                    self.assertRegex(
                        value,
                        pinned_re,
                        f"{rel}:{lineno} の外部 Action が SHA 固定 + '# <ref>' 形式ではありません: {value}",
                    )
        self.assertGreaterEqual(external_count, 27)

    def test_sc10_win_sign_01_covers_all_root_ps1_scripts(self) -> None:
        """SC-10: リポジトリ内の全 scripts/*.ps1 が WIN-SIGN-01 の $psScripts に漏れなく収録されていること。"""
        test_ps1_path = REPO_ROOT / "scripts" / "test_windows_signing_ci.ps1"
        raw = test_ps1_path.read_bytes()
        self.assertTrue(raw.startswith(b"\xef\xbb\xbf"), "test_windows_signing_ci.ps1 に UTF-8 BOM が必要です")
        text = raw.decode("utf-8-sig")
        block_match = re.search(r"(?s)\$psScripts\s*=\s*@\((.*?)\)", text)
        self.assertIsNotNone(block_match, "test_windows_signing_ci.ps1 に $psScripts 配列が見つかりません")
        assert block_match is not None
        listed = [p.replace("\\", "/") for p in re.findall(r"'([^']+)'", block_match.group(1))]
        self.assertEqual(len(listed), len(set(listed)), "$psScripts に重複エントリがあります")
        actual = sorted(p.relative_to(REPO_ROOT).as_posix() for p in (REPO_ROOT / "scripts").glob("*.ps1"))
        self.assertEqual(sorted(listed), actual)

    def test_sc10_prepare_windows_licenses_bundle(self) -> None:
        """SC-10: prepare_windows_licenses.py が LGPLv3/GPLv3/Apache-2.0/Notice/Third-Party の 7 ファイル一式を生成し異常入力を拒否すること。"""
        import prepare_windows_licenses

        # 実リポジトリ同梱の installer/licenses/Apache-2.0.txt が公式原本であり特定著作権行を含まないこと
        repo_apache_text = (REPO_ROOT / "installer/licenses/Apache-2.0.txt").read_text(encoding="utf-8")
        self.assertIn("Apache License", repo_apache_text)
        self.assertIn("Version 2.0, January 2004", repo_apache_text)
        self.assertIn("END OF TERMS AND CONDITIONS", repo_apache_text)
        self.assertNotIn("Zed Industries", repo_apache_text)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            ffmpeg = root / "ffmpeg"
            out_dir = root / "out"
            _write_text(repo / "LICENSE", "MIT License\nCopyright (c) 2026 Tkg-tamagohan\n")
            _write_text(
                repo / "installer/licenses/GPL-3.0.txt",
                "GNU GENERAL PUBLIC LICENSE\nVersion 3, 29 June 2007\n",
            )
            apache_stub = "Apache License\nVersion 2.0, January 2004\nhttp://www.apache.org/licenses/\n"
            _write_text(repo / "installer/licenses/Apache-2.0.txt", apache_stub)
            _write_text(
                ffmpeg / "LICENSE.txt",
                "GNU LESSER GENERAL PUBLIC LICENSE\nVersion 3, 29 June 2007\n",
            )
            for dll in prepare_windows_licenses.REQUIRED_FFMPEG_DLLS:
                (ffmpeg / "bin").mkdir(parents=True, exist_ok=True)
                (ffmpeg / "bin" / dll).write_bytes(b"MZstub")
            manifest = {
                "ffmpeg_series": "9.1",
                "release_tag": "autobuild-2026-11-30-12-45",
                "asset_url": "https://example.invalid/ffmpeg.zip",
                "sha256": "a" * 64,
                "lgpl_version": "LGPLv3",
                "configuration": "--enable-shared --enable-version3 --disable-static",
                "version_line": "ffmpeg version n9.1-7-gb19b76de55-20261130",
            }
            _write_text(ffmpeg / "ytb-ffmpeg-manifest.json", json.dumps(manifest))
            meta = {
                "packages": [
                    {
                        "id": "ytb-core 0.18.2",
                        "name": "ytb-core",
                        "version": "0.18.2",
                        "license": None,
                        "source": None,
                        "dependencies": [{"name": "windows", "kind": None}],
                    },
                    {
                        "id": "ytb-gpui 0.18.2",
                        "name": "ytb-gpui",
                        "version": "0.18.2",
                        "license": "MIT",
                        "source": None,
                        "dependencies": [
                            {"name": "gpui", "kind": None},
                            {"name": "gpui_platform", "kind": None},
                        ],
                    },
                    {
                        "id": "ytb-player 0.18.2",
                        "name": "ytb-player",
                        "version": "0.18.2",
                        "license": "MIT",
                        "source": None,
                        "dependencies": [{"name": "ffmpeg-next", "kind": None}],
                    },
                    {
                        "id": "gpui 0.3.0",
                        "name": "gpui",
                        "version": "0.3.0",
                        "license": "Apache-2.0",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "repository": "https://github.com/zed-industries/zed",
                        "dependencies": [],
                    },
                    {
                        "id": "gpui_platform 0.3.0",
                        "name": "gpui_platform",
                        "version": "0.3.0",
                        "license": "Apache-2.0",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "repository": "https://github.com/zed-industries/zed",
                        "dependencies": [],
                    },
                    {
                        "id": "ffmpeg-next 9.1.0",
                        "name": "ffmpeg-next",
                        "version": "9.1.0",
                        "license": "WTFPL",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "repository": "https://github.com/zmwangx/rust-ffmpeg",
                        "dependencies": [],
                    },
                    {
                        "id": "windows 0.61.3",
                        "name": "windows",
                        "version": "0.61.3",
                        "license": "MIT OR Apache-2.0",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "repository": "https://github.com/microsoft/windows-rs",
                        "dependencies": [],
                    },
                    {
                        "id": "windows 0.62.2",
                        "name": "windows",
                        "version": "0.62.2",
                        "license": "MIT OR Apache-2.0",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "repository": "https://github.com/microsoft/windows-rs",
                        "dependencies": [],
                    },
                    {
                        "id": "ring 0.17.14",
                        "name": "ring",
                        "version": "0.17.14",
                        "license": None,
                        "license_file": r"C:\Users\builder\.cargo\registry\src\index.crates.io-abc\ring-0.17.14\LICENSE",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "repository": "https://github.com/briansmith/ring",
                        "dependencies": [],
                    },
                ],
                "resolve": {
                    "nodes": [
                        {
                            "id": "ytb-core 0.18.2",
                            "deps": [
                                {"pkg": "windows 0.61.3", "dep_kinds": [{"kind": None}]},
                            ],
                        },
                        {
                            "id": "ytb-gpui 0.18.2",
                            "deps": [
                                {"pkg": "gpui 0.3.0", "dep_kinds": [{"kind": None}]},
                                {"pkg": "gpui_platform 0.3.0", "dep_kinds": [{"kind": None}]},
                            ],
                        },
                        {
                            "id": "ytb-player 0.18.2",
                            "deps": [
                                {"pkg": "ffmpeg-next 9.1.0", "dep_kinds": [{"kind": None}]},
                            ],
                        },
                    ]
                },
            }
            meta_path = root / "cargo-metadata.json"
            _write_text(meta_path, json.dumps(meta))

            written = prepare_windows_licenses.prepare_licenses(
                repo_root=repo,
                ffmpeg_dir=ffmpeg,
                output_dir=out_dir,
                metadata_json=meta_path,
            )
            self.assertEqual(len(written), 7)
            self.assertEqual(
                [p.name for p in written],
                list(prepare_windows_licenses.EXPECTED_LICENSE_FILES),
            )
            self.assertEqual(
                (out_dir / "Apache-2.0.txt").read_text(encoding="utf-8"),
                apache_stub,
            )
            notice = (out_dir / "FFMPEG-NOTICE.txt").read_text(encoding="utf-8")
            self.assertIn("autobuild-2026-11-30-12-45", notice)
            self.assertIn("avcodec-63.dll", notice)
            self.assertIn("GPL-3.0.txt", notice)
            tp = (out_dir / "THIRD-PARTY-LICENSES.txt").read_text(encoding="utf-8")
            notes_sec = tp.split("License Texts and Attribution Notes", 1)[1].split(
                "Workspace Packages", 1
            )[0]
            self.assertIn("Apache-2.0.txt", notes_sec)
            self.assertIn("Copyright 2022 - 2025 Zed Industries, Inc.", notes_sec)
            self.assertIn("gpui / gpui_platform", notes_sec)
            self.assertIn("NOTICE", notes_sec)
            ws_sec = tp.split("Workspace Packages", 1)[1].split(
                "Direct External Dependencies", 1
            )[0]
            self.assertIn("- ytb-core 0.18.2 | MIT", ws_sec)
            self.assertIn("- ytb-gpui 0.18.2 | MIT", ws_sec)
            self.assertNotIn("| None", tp)
            self.assertIn("ring 0.17.14 | SEE LICENSE IN LICENSE", tp)
            self.assertNotIn("C:\\Users\\builder", tp)
            direct_sec = tp.split("Direct External Dependencies", 1)[1].split(
                "All Resolved Third-Party Rust Crates", 1
            )[0]
            self.assertIn("gpui 0.3.0 | Apache-2.0", direct_sec)
            self.assertIn("gpui_platform 0.3.0 | Apache-2.0", direct_sec)
            self.assertIn("ffmpeg-next 9.1.0", direct_sec)
            self.assertIn("windows 0.61.3", direct_sec)
            self.assertNotIn("windows 0.62.2", direct_sec)
            all_sec = tp.split("All Resolved Third-Party Rust Crates", 1)[1]
            self.assertIn("gpui 0.3.0 | Apache-2.0", all_sec)
            self.assertIn("windows 0.62.2", all_sec)

            # Apache-2.0.txt が不正な条文の場合は拒否する
            _write_text(repo / "installer/licenses/Apache-2.0.txt", "Not an Apache 2.0 text\n")
            with self.assertRaises(RuntimeError):
                prepare_windows_licenses.prepare_licenses(repo, ffmpeg, out_dir, meta_path)

            # Apache-2.0.txt が欠落している場合は拒否する
            (repo / "installer/licenses/Apache-2.0.txt").unlink()
            with self.assertRaises(RuntimeError):
                prepare_windows_licenses.prepare_licenses(repo, ffmpeg, out_dir, meta_path)
            _write_text(repo / "installer/licenses/Apache-2.0.txt", apache_stub)

            # GPL 有効マニフェストは拒否する
            bad_manifest = dict(manifest, configuration="--enable-shared --enable-gpl")
            _write_text(ffmpeg / "ytb-ffmpeg-manifest.json", json.dumps(bad_manifest))
            with self.assertRaises(RuntimeError):
                prepare_windows_licenses.prepare_licenses(repo, ffmpeg, out_dir, meta_path)

            # 必須 DLL 欠落は拒否する
            _write_text(ffmpeg / "ytb-ffmpeg-manifest.json", json.dumps(manifest))
            (ffmpeg / "bin" / "swscale-10.dll").unlink()
            with self.assertRaises(RuntimeError):
                prepare_windows_licenses.prepare_licenses(repo, ffmpeg, out_dir, meta_path)


class TestDownloadFfmpeg(unittest.TestCase):
    """SC-13: download_ffmpeg のキャッシュキー生成・LGPL 構成検査。"""

    def test_sc13_cache_key_and_inspect_ffmpeg(self) -> None:
        from unittest import mock

        win_key = download_ffmpeg.cache_key("windows")
        lin_key = download_ffmpeg.cache_key("linux")
        self.assertIn("windows", win_key)
        self.assertIn(download_ffmpeg.TAG, win_key)
        self.assertIn(download_ffmpeg.ASSETS["windows"]["sha256"][:16], win_key)
        self.assertIn("linux", lin_key)
        self.assertNotEqual(win_key, lin_key)

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "bin").mkdir()
            (root / "lib").mkdir()
            if download_ffmpeg.host_key() == "windows":
                (root / "bin" / "avcodec-63.dll").write_bytes(b"dll")
            else:
                (root / "lib" / "libavcodec.so.63").write_bytes(b"so")

            def _mock_version(cfg: str) -> subprocess.CompletedProcess[str]:
                return subprocess.CompletedProcess(
                    ["ffmpeg"],
                    0,
                    stdout=f"ffmpeg version n9.1\nconfiguration: {cfg}\n",
                    stderr="",
                )

            # LGPLv3 (--enable-version3 + --enable-shared) は受理し lgpl_version=LGPLv3 を記録
            with mock.patch.object(
                download_ffmpeg.subprocess,
                "run",
                return_value=_mock_version("--enable-version3 --enable-shared"),
            ):
                info_v3 = download_ffmpeg.inspect_ffmpeg(root)
            self.assertEqual(info_v3["lgpl_version"], "LGPLv3")

            # LGPLv2.1+ (--enable-shared のみ) は lgpl_version=LGPLv2.1+ を記録
            with mock.patch.object(
                download_ffmpeg.subprocess,
                "run",
                return_value=_mock_version("--enable-shared"),
            ):
                info_v2 = download_ffmpeg.inspect_ffmpeg(root)
            self.assertEqual(info_v2["lgpl_version"], "LGPLv2.1+")

            # --enable-gpl / --enable-nonfree / --enable-shared 欠落は拒否
            for bad_cfg in (
                "--enable-gpl --enable-shared",
                "--enable-nonfree --enable-shared",
                "--enable-version3 --disable-shared",
            ):
                with self.subTest(bad_cfg=bad_cfg):
                    with mock.patch.object(
                        download_ffmpeg.subprocess,
                        "run",
                        return_value=_mock_version(bad_cfg),
                    ):
                        with self.assertRaises(RuntimeError):
                            download_ffmpeg.inspect_ffmpeg(root)

    def test_sc13_validate_release_tag_retention(self) -> None:
        from unittest import mock

        for valid_tag in (
            "autobuild-2026-11-30-12-45",
            "autobuild-2024-02-29-12-00",
            "autobuild-2026-02-28-23-59",
            "autobuild-2026-12-31-00-00",
        ):
            with self.subTest(valid_tag=valid_tag):
                download_ffmpeg.validate_release_tag_retention(valid_tag)

        for bad_tag in (
            "autobuild-2026-12-02-15-56",
            "latest",
            "autobuild-2026-02-29-12-00",
            "autobuild-2026-11-31-12-00",
            "autobuild-2026-13-01-12-00",
            "autobuild-2026-11-30-25-00",
            "v9.1",
            "",
        ):
            with self.subTest(bad_tag=bad_tag):
                with self.assertRaises(ValueError):
                    download_ffmpeg.validate_release_tag_retention(bad_tag)

        for rejected_tag in ("autobuild-2026-12-02-15-56", "latest"):
            with self.subTest(entry_guard=rejected_tag):
                with mock.patch.object(download_ffmpeg, "TAG", rejected_tag):
                    with self.assertRaises(ValueError):
                        download_ffmpeg.cache_key("windows")
                    with self.assertRaises(ValueError):
                        download_ffmpeg.main(["--print-cache-key"])

    def test_sc13_download_error_diagnostics_and_base_url(self) -> None:
        import os
        import urllib.error
        from email.message import Message
        from unittest import mock

        url = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45/test.zip"
        with tempfile.TemporaryDirectory() as td:
            dest = Path(td) / "test.zip"
            http_err = urllib.error.HTTPError(url, 404, "Not Found", Message(), None)
            fake_opener = mock.Mock()
            fake_opener.open.side_effect = http_err
            with mock.patch.object(
                download_ffmpeg.urllib.request, "build_opener", return_value=fake_opener
            ):
                with self.assertRaises(RuntimeError) as ctx:
                    download_ffmpeg.download(url, dest)
            msg = str(ctx.exception)
            self.assertIn("404", msg)
            self.assertIn(url, msg)
            self.assertIn("YTB_FFMPEG_BASE_URL", msg)
            self.assertIn("FFMPEG_DIR", msg)

            url_err = urllib.error.URLError("connection reset")
            fake_opener.open.side_effect = url_err
            with mock.patch.object(
                download_ffmpeg.urllib.request, "build_opener", return_value=fake_opener
            ):
                with self.assertRaises(RuntimeError) as ctx:
                    download_ffmpeg.download(url, dest)
            url_msg = str(ctx.exception)
            self.assertIn(url, url_msg)
            self.assertIn("YTB_FFMPEG_BASE_URL", url_msg)
            self.assertIn("FFMPEG_DIR", url_msg)

        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertEqual(
                download_ffmpeg.resolve_base_url(),
                f"{download_ffmpeg.DEFAULT_BASE_ROOT}/{download_ffmpeg.TAG}",
            )
        with mock.patch.dict(
            os.environ,
            {"YTB_FFMPEG_BASE_URL": "https://mirror.example.com/ffmpeg///"},
            clear=True,
        ):
            self.assertEqual(
                download_ffmpeg.resolve_base_url(),
                "https://mirror.example.com/ffmpeg",
            )
        for bad_url in (
            "http://mirror.example.com/ffmpeg",
            "file:///tmp/ffmpeg",
            "ftp://mirror.example.com/ffmpeg",
            "https://",
            "https://mirror.example.com/ffmpeg?token=1",
            "https://mirror.example.com/ffmpeg#frag",
            "https://mirror.example.com/ffmpeg?",
            "https://mirror.example.com/ffmpeg#",
            "https://mirror.example.com/ffmpeg?/",
            "https://mirror.example.com/ffmpeg;v=1",
        ):
            with self.subTest(bad_url=bad_url):
                with mock.patch.dict(os.environ, {"YTB_FFMPEG_BASE_URL": bad_url}, clear=True):
                    with self.assertRaises(ValueError):
                        download_ffmpeg.resolve_base_url()

        # ミラー利用時も固定 SHA-256 との照合を常に強制する
        key = download_ffmpeg.host_key()
        with tempfile.TemporaryDirectory() as td:
            wt_root = Path(td) / "wt"
            wt_root.mkdir()
            def _fake_download(dl_url: str, target: Path) -> None:
                self.assertTrue(dl_url.startswith("https://mirror.example.com/ffmpeg/"))
                target.write_bytes(b"tampered-payload")

            with mock.patch.object(download_ffmpeg, "ROOT", wt_root), mock.patch.dict(
                os.environ,
                {"YTB_FFMPEG_BASE_URL": "https://mirror.example.com/ffmpeg/"},
                clear=True,
            ), mock.patch.object(
                download_ffmpeg, "find_common_worktree_cache", return_value=None
            ), mock.patch.object(
                download_ffmpeg, "download", side_effect=_fake_download
            ):
                with self.assertRaises(RuntimeError) as ctx:
                    download_ffmpeg.main([])
            self.assertIn("SHA-256 mismatch", str(ctx.exception))
            self.assertIn(download_ffmpeg.ASSETS[key]["sha256"], str(ctx.exception))

    def test_sc13_download_redirect_and_size_guards(self) -> None:
        import os
        import urllib.error
        import urllib.request
        from unittest import mock

        gh_url = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45/test.zip"
        gh_allowed = download_ffmpeg._allowed_endpoints_for_url(gh_url)
        handler = download_ffmpeg._SafeRedirectHandler(gh_allowed)
        req = urllib.request.Request(gh_url)

        for ok_target in (
            "https://objects.githubusercontent.com/bucket/test.zip",
            "https://release-assets.githubusercontent.com/bucket/test.zip",
            "https://github.com:443/bucket/test.zip",
            "/relative/path/test.zip",
        ):
            with self.subTest(ok_target=ok_target):
                redirected = handler.redirect_request(req, None, 302, "Found", {}, ok_target)
                self.assertIsNotNone(redirected)
                assert redirected is not None
                self.assertTrue(redirected.full_url.startswith("https://"))

        # 相対 URL の解決結果検証
        rel_redirect = handler.redirect_request(req, None, 307, "Temporary Redirect", {}, "/v2/test.zip")
        self.assertIsNotNone(rel_redirect)
        assert rel_redirect is not None
        self.assertEqual(rel_redirect.full_url, "https://github.com/v2/test.zip")

        for bad_target in (
            "https://evil.example.com/test.zip",
            "//evil.example.com/test.zip",
            "https://notgithubusercontent.com/test.zip",
            "http://objects.githubusercontent.com/test.zip",
            "https://objects.githubusercontent.com:8443/test.zip",
            "https://objects.githubusercontent.com:99999/test.zip",
            "https://objects.githubusercontent.com/a\r\nX-Evil: 1",
            "https://user:SECRET_PW@objects.githubusercontent.com/test.zip?X-Amz-Signature=SECRET_SIG",
            "file:///etc/passwd",
        ):
            with self.subTest(bad_target=bad_target):
                h = download_ffmpeg._SafeRedirectHandler(gh_allowed)
                with self.assertRaises(urllib.error.URLError) as ctx:
                    h.redirect_request(req, None, 302, "Found", {}, bad_target)
                self.assertNotIn("SECRET_PW", str(ctx.exception))
                self.assertNotIn("SECRET_SIG", str(ctx.exception))

        # GitHub 初期 URL は 443 以外を拒否
        with self.assertRaises(ValueError):
            download_ffmpeg._allowed_endpoints_for_url("https://github.com:8443/a/b.zip")

        # カスタムミラーは同一ホスト・同一ポート以外へのリダイレクトを拒否
        mirror_url = "https://mirror.example.com:8443/ffmpeg/test.zip"
        mirror_handler = download_ffmpeg._SafeRedirectHandler(
            download_ffmpeg._allowed_endpoints_for_url(mirror_url)
        )
        mirror_req = urllib.request.Request(mirror_url)
        self.assertIsNotNone(
            mirror_handler.redirect_request(
                mirror_req, None, 302, "Found", {}, "https://mirror.example.com:8443/v2/test.zip"
            )
        )
        for bad_mirror_target in (
            "https://mirror.example.com/v2/test.zip",
            "https://objects.githubusercontent.com/test.zip",
        ):
            with self.subTest(bad_mirror_target=bad_mirror_target):
                with self.assertRaises(urllib.error.URLError):
                    mirror_handler.redirect_request(
                        mirror_req, None, 302, "Found", {}, bad_mirror_target
                    )

        # リダイレクト回数上限超過を拒否しクエリ秘匿値を伏せる
        loop_handler = download_ffmpeg._SafeRedirectHandler(gh_allowed, max_redirects=2)
        loop_handler.redirect_request(req, None, 302, "Found", {}, gh_url)
        loop_handler.redirect_request(req, None, 302, "Found", {}, gh_url)
        with self.assertRaises(urllib.error.URLError) as loop_ctx:
            loop_handler.redirect_request(
                req, None, 302, "Found", {}, f"{gh_url}?X-Amz-Signature=LOOP_SECRET"
            )
        self.assertNotIn("LOOP_SECRET", str(loop_ctx.exception))

        # resolve_base_url も userinfo・@ 欠落非数値ポート・ホスト欠落・範囲外ポート・GitHub 非 443 ポートを伏せ字化して拒否
        secret_tok = "BASE_" + "SECRET"
        for bad_base in (
            f"https://user:{secret_tok}@mirror.example.com/ffmpeg",
            f"https://user:{secret_tok}/ffmpeg",
            "https://:443/ffmpeg",
            "https://mirror.example.com:99999/ffmpeg",
            "https://mirror.example.com:0/ffmpeg",
            "https://github.com:8443/ffmpeg",
            "https://[unclosed/ffmpeg",
        ):
            with self.subTest(bad_base=bad_base):
                with mock.patch.dict(
                    os.environ,
                    {"YTB_FFMPEG_BASE_URL": bad_base},
                    clear=True,
                ):
                    with self.assertRaises(ValueError) as base_ctx:
                        download_ffmpeg.resolve_base_url()
                    self.assertNotIn(secret_tok, str(base_ctx.exception))
                    self.assertNotIn("Port could not be cast", str(base_ctx.exception))
                    self.assertIsNone(base_ctx.exception.__cause__)
                    if base_ctx.exception.__context__ is not None:
                        self.assertTrue(base_ctx.exception.__suppress_context__)
                    import traceback

                    formatted = "".join(traceback.format_exception(base_ctx.exception))
                    self.assertNotIn(secret_tok, formatted)
                    self.assertNotIn("Port could not be cast", formatted)

        # _parse_https_endpoint 直接呼び出しでも @ 欠落非数値ポート・ホスト欠落・範囲外ポートで秘匿値を露出しない
        for bad_ep in (
            f"https://user:{secret_tok}/ffmpeg",
            "https://:443/ffmpeg",
            "https://mirror.example.com:99999/ffmpeg",
            "https://[unclosed/ffmpeg",
        ):
            with self.subTest(bad_ep=bad_ep):
                with self.assertRaises(ValueError) as ep_ctx:
                    download_ffmpeg._parse_https_endpoint(bad_ep)
                self.assertNotIn(secret_tok, str(ep_ctx.exception))
                self.assertNotIn("Port could not be cast", str(ep_ctx.exception))
                self.assertIsNone(ep_ctx.exception.__cause__)
                if ep_ctx.exception.__context__ is not None:
                    self.assertTrue(ep_ctx.exception.__suppress_context__)
                import traceback

                formatted = "".join(traceback.format_exception(ep_ctx.exception))
                self.assertNotIn(secret_tok, formatted)
                self.assertNotIn("Port could not be cast", formatted)

        # main() のダウンロードログでも _safe_url_for_log 経由の出力となること
        key = download_ffmpeg.host_key()
        with tempfile.TemporaryDirectory() as td:
            wt_root = Path(td) / "wt_log"
            wt_root.mkdir()
            log_buf = io.StringIO()
            with redirect_stdout(log_buf), mock.patch.object(
                download_ffmpeg, "ROOT", wt_root
            ), mock.patch.dict(
                os.environ,
                {"YTB_FFMPEG_BASE_URL": "https://mirror.example.com/ffmpeg"},
                clear=True,
            ), mock.patch.object(
                download_ffmpeg, "find_common_worktree_cache", return_value=None
            ), mock.patch.object(
                download_ffmpeg, "download", side_effect=RuntimeError("stop")
            ), mock.patch.object(
                download_ffmpeg, "_safe_url_for_log", return_value="<sanitized-url>"
            ):
                with self.assertRaises(RuntimeError):
                    download_ffmpeg.main([])
            self.assertIn("[INFO] downloading <sanitized-url>", log_buf.getvalue())
            self.assertNotIn("mirror.example.com", log_buf.getvalue())

        # opener.open() / HTTPRedirectHandler.http_error_302() 経由で制御文字・空白・複数 Location を拒否し fp をクローズする
        from email.message import Message
        from urllib.response import addinfourl

        class _ClosableBytesIO(io.BytesIO):
            pass

        orig_build_opener = urllib.request.build_opener

        def _run_opener_redirect(raw_headers: list[tuple[str, str]]) -> tuple[RuntimeError | None, _ClosableBytesIO, bytes | None]:
            resp_fp = _ClosableBytesIO(b"redirect-body")
            calls = {"count": 0}

            class _FakeHTTPSHandler(urllib.request.HTTPSHandler):
                def https_open(self, request):  # type: ignore[no-untyped-def]
                    calls["count"] += 1
                    if calls["count"] == 1:
                        hdrs = Message()
                        for hk, hv in raw_headers:
                            hdrs.add_header(hk, hv)
                        redir_resp = addinfourl(resp_fp, hdrs, request.full_url, code=302)
                        redir_resp.msg = "Found"  # type: ignore[attr-defined]
                        return redir_resp
                    ok_hdrs = Message()
                    ok_resp = addinfourl(io.BytesIO(b"final-ok"), ok_hdrs, request.full_url, code=200)
                    ok_resp.msg = "OK"  # type: ignore[attr-defined]
                    return ok_resp

            def _wrapped_build_opener(*handlers):  # type: ignore[no-untyped-def]
                return orig_build_opener(_FakeHTTPSHandler(), *handlers)

            with tempfile.TemporaryDirectory() as td_r:
                dest_r = Path(td_r) / "redir.zip"
                with mock.patch.object(
                    download_ffmpeg.urllib.request, "build_opener", side_effect=_wrapped_build_opener
                ):
                    try:
                        download_ffmpeg.download(gh_url, dest_r, max_bytes=64)
                        return None, resp_fp, dest_r.read_bytes()
                    except RuntimeError as exc:
                        return exc, resp_fp, None

        for label, bad_hdrs in (
            ("tab_in_location", [("Location", "https://objects.githubusercontent.com/a\tb/test.zip")]),
            ("vt_in_location", [("Location", "https://objects.githubusercontent.com/a\x0bb/test.zip")]),
            ("space_in_location", [("Location", "https://objects.githubusercontent.com/a b/test.zip")]),
            ("crlf_in_location", [("Location", "https://objects.githubusercontent.com/a\r\nX-Evil: 1")]),
            ("tab_in_uri", [("URI", "https://objects.githubusercontent.com/a\tb/test.zip")]),
            (
                "multiple_location",
                [
                    ("Location", "https://objects.githubusercontent.com/first.zip"),
                    ("Location", "https://objects.githubusercontent.com/second.zip"),
                ],
            ),
            ("disallowed_host", [("Location", "https://evil.example.com/test.zip")]),
        ):
            with self.subTest(redirect_case=label):
                err, fp_obj, payload = _run_opener_redirect(bad_hdrs)
                self.assertIsNotNone(err, f"{label} が拒否されなかった")
                self.assertIsNone(payload)
                self.assertTrue(fp_obj.closed, f"{label} 拒否時に 30x 応答 fp がクローズされていない")

        ok_err, ok_fp, ok_payload = _run_opener_redirect(
            [("Location", "https://objects.githubusercontent.com/bucket/test.zip")]
        )
        self.assertIsNone(ok_err)
        self.assertEqual(ok_payload, b"final-ok")
        self.assertTrue(ok_fp.closed)

        class _FakeResponse:
            def __init__(self, payload: bytes, final_url: str, headers: dict[str, str] | None = None):
                self._buf = io.BytesIO(payload)
                self._final_url = final_url
                self.headers = headers or {}

            def geturl(self) -> str:
                return self._final_url

            def read(self, size: int = -1) -> bytes:
                return self._buf.read(size)

            def __enter__(self) -> "_FakeResponse":
                return self

            def __exit__(self, *args: object) -> None:
                return None

        with tempfile.TemporaryDirectory() as td:
            dest = Path(td) / "ffmpeg.zip"

            # max_bytes <= 0 を拒否
            for bad_max in (0, -1):
                with self.assertRaises(ValueError):
                    download_ffmpeg.download(gh_url, dest, max_bytes=bad_max)

            # 初期 URL の http:// や userinfo を拒否し秘匿値を露出しない
            for bad_initial in (
                "http://github.com/a",
                "https://u:INIT_SECRET@github.com/a?sig=INIT_QS",
                "https://github.com/a\r\nb",
            ):
                with self.assertRaises(ValueError) as init_ctx:
                    download_ffmpeg.download(bad_initial, dest)
                self.assertNotIn("INIT_SECRET", str(init_ctx.exception))
                self.assertNotIn("INIT_QS", str(init_ctx.exception))

            # build_opener に _SafeRedirectHandler が実際に渡されることを検証
            fake_opener = mock.Mock()
            fake_opener.open.return_value = _FakeResponse(b"ok", gh_url)
            with mock.patch.object(
                download_ffmpeg.urllib.request, "build_opener", return_value=fake_opener
            ) as mock_build_opener:
                download_ffmpeg.download(gh_url, dest, max_bytes=16)
            self.assertEqual(mock_build_opener.call_count, 1)
            passed_handlers = mock_build_opener.call_args[0]
            self.assertEqual(len(passed_handlers), 1)
            self.assertIsInstance(passed_handlers[0], download_ffmpeg._SafeRedirectHandler)
            self.assertEqual(passed_handlers[0]._allowed_endpoints, gh_allowed)
            self.assertEqual(dest.read_bytes(), b"ok")
            dest.unlink()

            # 最終 URL が許可ホスト外なら拒否し部分ファイルを残さない
            fake_opener.open.return_value = _FakeResponse(
                b"ok", "https://evil.example.com/x.zip?sig=FINAL_SECRET"
            )
            with mock.patch.object(
                download_ffmpeg.urllib.request, "build_opener", return_value=fake_opener
            ):
                with self.assertRaises(RuntimeError) as final_ctx:
                    download_ffmpeg.download(gh_url, dest, max_bytes=16)
            self.assertNotIn("FINAL_SECRET", str(final_ctx.exception))
            self.assertFalse(dest.exists())

            # Content-Length 負値・上限超過を拒否し部分ファイルを残さない
            fake_opener.open.return_value = _FakeResponse(
                b"1234", gh_url, headers={"Content-Length": "-5"}
            )
            with mock.patch.object(
                download_ffmpeg.urllib.request, "build_opener", return_value=fake_opener
            ):
                with self.assertRaises(RuntimeError) as neg_ctx:
                    download_ffmpeg.download(gh_url, dest, max_bytes=16)
            self.assertIn("negative Content-Length", str(neg_ctx.exception))
            self.assertFalse(dest.exists())

            fake_opener.open.return_value = _FakeResponse(
                b"1234", gh_url, headers={"Content-Length": "100"}
            )
            with mock.patch.object(
                download_ffmpeg.urllib.request, "build_opener", return_value=fake_opener
            ):
                with self.assertRaises(RuntimeError) as ctx:
                    download_ffmpeg.download(gh_url, dest, max_bytes=16)
            self.assertIn("maximum allowed size", str(ctx.exception))
            self.assertFalse(dest.exists())

            # アンダースコア付き不正 Content-Length は数値解釈せず実読取上限で判定
            fake_opener.open.return_value = _FakeResponse(
                b"ok", gh_url, headers={"Content-Length": "1_000"}
            )
            with mock.patch.object(
                download_ffmpeg.urllib.request, "build_opener", return_value=fake_opener
            ):
                download_ffmpeg.download(gh_url, dest, max_bytes=16)
            self.assertEqual(dest.read_bytes(), b"ok")
            dest.unlink()

            # Content-Length 欠落時の実読取バイト超過を拒否し部分ファイルを削除
            fake_opener.open.return_value = _FakeResponse(b"x" * 17, gh_url)
            with mock.patch.object(
                download_ffmpeg.urllib.request, "build_opener", return_value=fake_opener
            ):
                with self.assertRaises(RuntimeError) as ctx:
                    download_ffmpeg.download(gh_url, dest, max_bytes=16)
            self.assertIn("maximum allowed size", str(ctx.exception))
            self.assertFalse(dest.exists())

            # 上限ちょうどは成功
            fake_opener.open.return_value = _FakeResponse(b"y" * 16, gh_url)
            with mock.patch.object(
                download_ffmpeg.urllib.request, "build_opener", return_value=fake_opener
            ):
                download_ffmpeg.download(gh_url, dest, max_bytes=16)
            self.assertEqual(dest.read_bytes(), b"y" * 16)

    def test_sc13_reuse_parent_worktree_cache(self) -> None:
        import os
        from unittest import mock

        key = download_ffmpeg.host_key()
        expected_sha = download_ffmpeg.ASSETS[key]["sha256"]

        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            parent_root = base / "main-repo"
            wt_root = base / "wt-repo"
            wt_root.mkdir()
            parent_ffmpeg = parent_root / ".ffmpeg-cache" / key / "ffmpeg"
            (parent_ffmpeg / "bin").mkdir(parents=True)
            (parent_ffmpeg / "lib").mkdir(parents=True)
            if key == "windows":
                (parent_ffmpeg / "bin" / "avcodec-63.dll").write_bytes(b"dll")
            else:
                (parent_ffmpeg / "lib" / "libavcodec.so.63").write_bytes(b"so")
            (parent_ffmpeg / ".ytb-ffmpeg-sha256").write_text(expected_sha + "\n", encoding="utf-8")

            def _mock_subprocess_run(cmd: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
                if "rev-parse" in cmd:
                    return subprocess.CompletedProcess(
                        cmd, 0, stdout=f"{parent_root / '.git'}\n", stderr=""
                    )
                return subprocess.CompletedProcess(
                    cmd,
                    0,
                    stdout="ffmpeg version n9.1\nconfiguration: --enable-version3 --enable-shared\n",
                    stderr="",
                )

            with mock.patch.object(download_ffmpeg, "ROOT", wt_root), mock.patch.dict(
                os.environ, {}, clear=True
            ), mock.patch.object(
                download_ffmpeg.subprocess, "run", side_effect=_mock_subprocess_run
            ), mock.patch.object(download_ffmpeg, "download") as mock_download:
                rc = download_ffmpeg.main([])

            self.assertEqual(rc, 0)
            mock_download.assert_not_called()
            target = wt_root / ".ffmpeg-cache" / key / "ffmpeg"
            self.assertEqual((target / ".ytb-ffmpeg-sha256").read_text(encoding="utf-8").strip(), expected_sha)
            manifest = json.loads((target / "ytb-ffmpeg-manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["release_tag"], download_ffmpeg.TAG)
            self.assertEqual(manifest["sha256"], expected_sha)
            self.assertEqual(manifest["lgpl_version"], "LGPLv3")

            # SHA-256 不一致の親キャッシュは再利用せずダウンロード経路へ進む
            (parent_ffmpeg / ".ytb-ffmpeg-sha256").write_text("0" * 64 + "\n", encoding="utf-8")
            wt_root_mismatch = base / "wt-mismatch"
            wt_root_mismatch.mkdir()
            with mock.patch.object(download_ffmpeg, "ROOT", wt_root_mismatch), mock.patch.dict(
                os.environ, {}, clear=True
            ), mock.patch.object(
                download_ffmpeg.subprocess, "run", side_effect=_mock_subprocess_run
            ), mock.patch.object(
                download_ffmpeg, "download", side_effect=RuntimeError("download-invoked")
            ):
                with self.assertRaisesRegex(RuntimeError, "download-invoked"):
                    download_ffmpeg.main([])

    def test_sc13_reuse_env_ffmpeg_dir(self) -> None:
        import os
        from unittest import mock

        key = download_ffmpeg.host_key()
        expected_sha = download_ffmpeg.ASSETS[key]["sha256"]

        def _make_ffmpeg_dir(path: Path) -> None:
            (path / "bin").mkdir(parents=True, exist_ok=True)
            (path / "lib").mkdir(parents=True, exist_ok=True)
            if key == "windows":
                (path / "bin" / "avcodec-63.dll").write_bytes(b"dll")
            else:
                (path / "lib" / "libavcodec.so.63").write_bytes(b"so")

        def _mock_version(cfg: str) -> subprocess.CompletedProcess[str]:
            return subprocess.CompletedProcess(
                ["ffmpeg"],
                0,
                stdout=f"ffmpeg version n9.1\nconfiguration: {cfg}\n",
                stderr="",
            )

        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            wt_root = base / "wt"
            wt_root.mkdir()
            env_ffmpeg = base / "env-ffmpeg"
            _make_ffmpeg_dir(env_ffmpeg)

            # ローカル限定: LGPL 検査通過かつ ytb-ffmpeg-manifest.json を書き出さない
            with mock.patch.object(download_ffmpeg, "ROOT", wt_root), mock.patch.dict(
                os.environ, {"FFMPEG_DIR": str(env_ffmpeg)}, clear=True
            ), mock.patch.object(
                download_ffmpeg.subprocess,
                "run",
                return_value=_mock_version("--enable-version3 --enable-shared"),
            ), mock.patch.object(download_ffmpeg, "download") as mock_download:
                rc = download_ffmpeg.main(["--reuse-env-ffmpeg-dir"])
            self.assertEqual(rc, 0)
            mock_download.assert_not_called()
            target = wt_root / ".ffmpeg-cache" / key / "ffmpeg"
            self.assertFalse((target / "ytb-ffmpeg-manifest.json").exists())
            self.assertFalse((env_ffmpeg / "ytb-ffmpeg-manifest.json").exists())

            # GPL ビルドはフェイルクローズ拒否しダウンロードへフォールバックしない
            with mock.patch.object(download_ffmpeg, "ROOT", wt_root), mock.patch.dict(
                os.environ, {"FFMPEG_DIR": str(env_ffmpeg)}, clear=True
            ), mock.patch.object(
                download_ffmpeg.subprocess,
                "run",
                return_value=_mock_version("--enable-gpl --enable-shared"),
            ), mock.patch.object(download_ffmpeg, "download") as mock_download:
                with self.assertRaisesRegex(RuntimeError, "GPL-enabled"):
                    download_ffmpeg.main(["--reuse-env-ffmpeg-dir"])
            mock_download.assert_not_called()

            # GITHUB_ACTIONS=true では --reuse-env-ffmpeg-dir を無効化して取得経路へ進む
            with mock.patch.object(download_ffmpeg, "ROOT", wt_root), mock.patch.dict(
                os.environ,
                {"FFMPEG_DIR": str(env_ffmpeg), "GITHUB_ACTIONS": "true"},
                clear=True,
            ), mock.patch.object(
                download_ffmpeg, "find_common_worktree_cache", return_value=None
            ), mock.patch.object(
                download_ffmpeg, "download", side_effect=RuntimeError("ci-download-invoked")
            ):
                with self.assertRaisesRegex(RuntimeError, "ci-download-invoked"):
                    download_ffmpeg.main(["--reuse-env-ffmpeg-dir"])

            # target に SHA-256 一致マーカーがある場合は FFMPEG_DIR より target を優先し manifest を出力する
            _make_ffmpeg_dir(target)
            (target / ".ytb-ffmpeg-sha256").write_text(expected_sha + "\n", encoding="utf-8")
            with mock.patch.object(download_ffmpeg, "ROOT", wt_root), mock.patch.dict(
                os.environ, {"FFMPEG_DIR": str(env_ffmpeg)}, clear=True
            ), mock.patch.object(
                download_ffmpeg,
                "inspect_ffmpeg",
                return_value={
                    "lgpl_version": "LGPLv3",
                    "configuration": "--enable-version3 --enable-shared",
                    "version_line": "ffmpeg version n9.1",
                },
            ) as mock_inspect, mock.patch.object(download_ffmpeg, "download") as mock_download:
                rc = download_ffmpeg.main(["--reuse-env-ffmpeg-dir"])
            self.assertEqual(rc, 0)
            mock_download.assert_not_called()
            mock_inspect.assert_called_once_with(target)
            self.assertTrue((target / "ytb-ffmpeg-manifest.json").is_file())

    def test_sc13_resolve_player_ffmpeg_dir_precedence(self) -> None:
        key = download_ffmpeg.host_key()
        expected_sha = download_ffmpeg.ASSETS[key]["sha256"]

        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            repo = base / "repo"
            env_ffmpeg = base / "env-ffmpeg"
            env_ffmpeg.mkdir(parents=True)
            target = repo / ".ffmpeg-cache" / key / "ffmpeg"
            target.mkdir(parents=True)
            marker = target / ".ytb-ffmpeg-sha256"

            # マーカー未配置: ローカルでは FFMPEG_DIR を選択
            self.assertEqual(
                download_ffmpeg.resolve_player_ffmpeg_dir(
                    repo,
                    key,
                    base_env={"FFMPEG_DIR": str(env_ffmpeg)},
                ),
                (env_ffmpeg, True),
            )
            # reuse_env_ffmpeg_dir=False では固定キャッシュ予定先を返す
            self.assertEqual(
                download_ffmpeg.resolve_player_ffmpeg_dir(
                    repo,
                    key,
                    base_env={"FFMPEG_DIR": str(env_ffmpeg)},
                    reuse_env_ffmpeg_dir=False,
                ),
                (target, False),
            )
            # GITHUB_ACTIONS=true では固定キャッシュを強制
            self.assertEqual(
                download_ffmpeg.resolve_player_ffmpeg_dir(
                    repo,
                    key,
                    base_env={"FFMPEG_DIR": str(env_ffmpeg), "GITHUB_ACTIONS": "true"},
                ),
                (target, False),
            )
            # マーカー不一致: ローカルでは FFMPEG_DIR を選択
            marker.write_text("0" * 64 + "\n", encoding="utf-8")
            self.assertEqual(
                download_ffmpeg.resolve_player_ffmpeg_dir(
                    repo,
                    key,
                    base_env={"FFMPEG_DIR": str(env_ffmpeg)},
                ),
                (env_ffmpeg, True),
            )
            # マーカー一致: 実在する FFMPEG_DIR より固定キャッシュを優先
            marker.write_text(expected_sha + "\n", encoding="utf-8")
            self.assertEqual(
                download_ffmpeg.resolve_player_ffmpeg_dir(
                    repo,
                    key,
                    base_env={"FFMPEG_DIR": str(env_ffmpeg)},
                ),
                (target, False),
            )

if __name__ == "__main__":
    unittest.main()
