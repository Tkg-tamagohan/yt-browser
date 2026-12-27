#!/usr/bin/env python3
"""ci_changes およびワークフロー・不変条件契約の単体テスト。

テスト ID:
  SC-01: ci_changes のパス分類と出力生成
  SC-02: ci_changes.detect_changed_files の実 git リポジトリ検証
  SC-11: Ubuntu ランナー版固定・ci_changes 実在パス・invariants.json path_globs
"""

from __future__ import annotations

import io
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import ci_changes  # noqa: E402
import download_ffmpeg  # noqa: E402
from _test_support import (  # noqa: E402
    REPO_ROOT,
    _git_run,
    _strip_yaml_inline_comment,
    _write_text,
)


class TestCiChanges(unittest.TestCase):
    """SC-01 / SC-02: ci_changes の二層判定・5 フラグ分類・ローカル検証モード。"""

    @staticmethod
    def _flags(**overrides: bool) -> dict[str, bool]:
        base = ci_changes.all_false_flags()
        base.update(overrides)
        return base

    def test_sc01_classification_matrix(self) -> None:
        all_false = ci_changes.all_false_flags()
        all_true = ci_changes.all_true_flags()

        # 1. docs / meta / 拡張はすべて False（consistency 常時実行）
        self.assertEqual(
            ci_changes.classify_paths(
                [
                    "docs/user-guide.md",
                    "./README.md",
                    "AGENTS.md",
                    "LICENSE",
                    "scripts\\README.md",
                    ".devin/skills/sample/SKILL.md",
                    ".vscode/settings.json",
                    ".agents/invariants.json",
                    "extension/popup.js",
                    "extension/manifest.json",
                ]
            ),
            all_false,
        )

        # 1b. 補助 Python スクリプト（ci_changes.py / download_ffmpeg.py / 署名経路除く）は
        # Windows 厳格警告 Python 単体テスト用に run_windows のみ True（CI-08）
        for py_path in (
            "scripts/check_consistency.py",
            "scripts/test_ci_changes.py",
            "scripts/bump_version.py",
            "scripts/verify_release.py",
            "scripts/_test_support/__init__.py",
            "scripts/_test_support/helpers.py",
            "scripts/_consistency/__init__.py",
            "scripts/_consistency/rust_lex.py",
            "scripts/_bench/__init__.py",
            "scripts/_bench/summary.py",
        ):
            with self.subTest(path=py_path):
                self.assertEqual(
                    ci_changes.classify_paths([py_path]),
                    self._flags(run_windows=True),
                )

        # 2. Windows 署名 PowerShell スクリプト・同梱文書生成 Python・NSIS インストーラ定義単独
        for win_sign_path in (
            "scripts/sign_windows.ps1",
            "scripts/sign_minisign.ps1",
            "scripts/test_windows_signing_ci.ps1",
            "scripts/prepare_windows_licenses.py",
            "installer/yt-browser.nsi",
        ):
            with self.subTest(path=win_sign_path):
                self.assertEqual(
                    ci_changes.classify_paths([win_sign_path]),
                    self._flags(run_windows=True, run_windows_signing=True),
                )

        # 3. CI 判定本体・ワークフロー・ローカルアクションは全 5 フラグ True
        for ci_path in (
            "scripts/ci_changes.py",
            ".github/workflows/ci.yml",
            ".github/workflows/release.yml",
            ".github/actions/setup-msvc/action.yml",
        ):
            with self.subTest(path=ci_path):
                self.assertEqual(ci_changes.classify_paths([ci_path]), all_true)
        self.assertIsNone(
            ci_changes.select_player_integration_tests([".github/actions/setup-msvc/action.yml"])
        )

        # 4. Rust ワークスペース共通基盤（ytb-core / ytb-gpui / ytb-player 全クレートへ波及）
        rust_common_expected = self._flags(
            run_rustfmt=True,
            run_rust=True,
            run_windows=True,
            run_windows_gpui=True,
            run_player=True,
        )
        for path in (
            "Cargo.toml",
            "Cargo.lock",
            "clippy.toml",
            ".cargo/config.toml",
            "rust-toolchain",
            "rust-toolchain.toml",
        ):
            with self.subTest(path=path):
                self.assertEqual(ci_changes.classify_paths([path]), rust_common_expected)

        # 4b. 共有コア ytb-core 単独（ytb-gpui へ波及、独立ワーカー ytb-player には波及しない）
        self.assertEqual(
            ci_changes.classify_paths(["crates/ytb-core/src/lib.rs"]),
            self._flags(
                run_rustfmt=True,
                run_rust=True,
                run_windows=True,
                run_windows_gpui=True,
            ),
        )

        # 5. GPUI 上位クレート単独（run_player=False）
        self.assertEqual(
            ci_changes.classify_paths(["crates/ytb-gpui/src/main.rs"]),
            self._flags(run_rustfmt=True, run_windows=True, run_windows_gpui=True),
        )

        # 5b. ytb-player 単独および scripts/download_ffmpeg.py
        self.assertEqual(
            ci_changes.classify_paths(["crates/ytb-player/src/hdr.rs"]),
            self._flags(run_rustfmt=True, run_player=True),
        )
        self.assertEqual(
            ci_changes.classify_paths(["scripts/download_ffmpeg.py"]),
            self._flags(run_player=True, run_windows=True),
        )

        # 6. 複合変更の論理和（OR）
        self.assertEqual(
            ci_changes.classify_paths(
                [
                    "crates/ytb-gpui/src/main.rs",
                    "scripts/sign_windows.ps1",
                ]
            ),
            self._flags(
                run_rustfmt=True,
                run_windows=True,
                run_windows_gpui=True,
                run_windows_signing=True,
            ),
        )

        # 7. 未知パス・None・空列はフェイルセーフで全 5 フラグ True
        for unknown in (
            ["unknown-root-file.txt"],
            ["crates/ytb-future/src/lib.rs"],
            ["scripts/subdir/tool.py"],
            ["scripts/_test_support/nested/tool.py"],
            ["scripts/_consistency/nested/tool.py"],
            ["scripts/_bench/nested/tool.py"],
            ["scripts/helper.sh"],
        ):
            with self.subTest(unknown=unknown):
                self.assertEqual(ci_changes.classify_paths(unknown), all_true)
        for empty in (None, [], [""]):
            self.assertEqual(ci_changes.classify_paths(empty), all_true)

    def test_sc01_write_github_outputs(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out = Path(td) / "github_output.txt"
            flags = self._flags(run_rustfmt=True, run_windows=True, run_windows_gpui=True)
            ci_changes.write_github_outputs(flags, out)
            self.assertEqual(
                out.read_text(encoding="utf-8"),
                (
                    "run_rustfmt=true\n"
                    "run_rust=false\n"
                    "run_windows=true\n"
                    "run_windows_gpui=true\n"
                    "run_windows_signing=false\n"
                    "run_player=false\n"
                ),
            )

    def test_sc01_player_test_subset_mapping_and_coverage(self) -> None:
        """SC-01: ytb-player のモジュール→結合テスト決定論的写像と実ファイル網羅。"""
        # 実リポジトリの全 src モジュール（*.rs および */mod.rs）と全結合テストが写像表で網羅されていること
        src_mods = {
            p.stem
            for p in (REPO_ROOT / "crates/ytb-player/src").glob("*.rs")
            if not p.stem.endswith("_tests")
        } | {
            p.parent.name for p in (REPO_ROOT / "crates/ytb-player/src").glob("*/mod.rs")
        }
        test_parent_mods = {
            p.stem[: -len("_tests")]
            for p in (REPO_ROOT / "crates/ytb-player/src").glob("*_tests.rs")
        }
        self.assertLessEqual(test_parent_mods, src_mods)
        mapped_mods = set(ci_changes.PLAYER_FULL_MODULES) | set(
            ci_changes.PLAYER_DOMAIN_TESTS
        )
        self.assertEqual(src_mods, mapped_mods)
        tests_root = REPO_ROOT / "crates/ytb-player/tests"
        test_stems = {p.stem for p in tests_root.glob("*.rs")}
        self.assertEqual(test_stems, set(ci_changes.PLAYER_INTEGRATION_TESTS))

        # tests/ 直下のサブディレクトリが既知スイートまたは common のみであり、
        # 独立バイナリ化する main.rs が無く、各スイート配下の *.rs が親エントリへ漏れなく配線されていること
        test_subdirs = {p.name for p in tests_root.iterdir() if p.is_dir()}
        self.assertLessEqual(
            test_subdirs,
            set(ci_changes.PLAYER_INTEGRATION_TESTS) | {"common"},
        )
        for subdir_name in sorted(test_subdirs):
            subdir = tests_root / subdir_name
            self.assertFalse(
                (subdir / "main.rs").exists(),
                f"tests/{subdir_name}/main.rs は独立バイナリになるため禁止",
            )
            if subdir_name == "common":
                continue
            entry_text = (tests_root / f"{subdir_name}.rs").read_text(encoding="utf-8")
            wired_paths = set(
                re.findall(
                    r'#\[path\s*=\s*"([^"]+)"\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+[A-Za-z_][A-Za-z0-9_]*\s*;',
                    entry_text,
                )
            )
            actual_children = {
                p.relative_to(tests_root).as_posix() for p in subdir.rglob("*.rs")
            }
            self.assertEqual(
                actual_children,
                wired_paths,
                f"tests/{subdir_name}.rs のサブモジュール配線が実ファイルと一致しない",
            )

        # 個別ドメイン変更はサブセット、共有層・統合層・共通基盤・None はフル（None）
        self.assertEqual(
            ci_changes.select_player_integration_tests(["crates/ytb-player/src/hdr.rs"]),
            ("it_render_hdr_gpu",),
        )
        self.assertEqual(
            ci_changes.select_player_integration_tests(
                ["crates/ytb-player/src/ffmpeg/tests.rs"]
            ),
            tuple(sorted(ci_changes.PLAYER_DOMAIN_TESTS["ffmpeg"])),
        )
        self.assertEqual(
            ci_changes.select_player_integration_tests(
                ["crates/ytb-player/src/ffmpeg/decoder.rs"]
            ),
            tuple(sorted(ci_changes.PLAYER_DOMAIN_TESTS["ffmpeg"])),
        )
        self.assertIsNone(
            ci_changes.select_player_integration_tests(
                ["crates/ytb-player/src/session/tests.rs"]
            )
        )
        self.assertEqual(
            ci_changes.build_player_test_args(("it_render_hdr_gpu",)),
            ["--lib", "--test", "it_render_hdr_gpu"],
        )
        self.assertEqual(
            ci_changes.select_player_integration_tests(
                ["crates/ytb-player/src/subtitle.rs", "docs/ffmpeg-lgpl.md"]
            ),
            ("it_ipc_cli",),
        )
        self.assertEqual(
            ci_changes.select_player_integration_tests(
                ["crates/ytb-player/src/cli.rs", "crates/ytb-core/src/lib.rs"]
            ),
            ("it_ipc_cli",),
        )
        self.assertEqual(
            ci_changes.select_player_integration_tests(
                ["crates/ytb-player/tests/it_render_hdr_gpu.rs"]
            ),
            ("it_render_hdr_gpu",),
        )
        self.assertEqual(
            ci_changes.select_player_integration_tests(
                ["crates/ytb-player/tests/it_render_hdr_gpu/hwdecode.rs"]
            ),
            ("it_render_hdr_gpu",),
        )
        self.assertEqual(
            ci_changes.select_player_integration_tests(
                ["crates/ytb-player/tests/it_decode_playback/playback.rs"]
            ),
            ("it_decode_playback",),
        )
        self.assertEqual(
            ci_changes.select_player_integration_tests(["crates/ytb-core/src/lib.rs"]),
            (),
        )
        for full_paths in (
            None,
            [],
            ["crates/ytb-player/src/model.rs"],
            ["crates/ytb-player/src/error.rs"],
            ["crates/ytb-player/src/session/mod.rs"],
            ["crates/ytb-player/src/session/playback_loop.rs"],
            ["crates/ytb-player/Cargo.toml"],
            ["Cargo.toml"],
            ["scripts/download_ffmpeg.py"],
            ["crates/ytb-player/src/new_unmapped.rs"],
            ["crates/ytb-player/tests/new_test.rs"],
            ["crates/ytb-player/tests/common/mod.rs"],
            ["crates/ytb-player/tests/common/ipc.rs"],
        ):
            with self.subTest(full_paths=full_paths):
                self.assertIsNone(ci_changes.select_player_integration_tests(full_paths))
                self.assertEqual(ci_changes.build_player_test_args(None), ["--all-targets"])

    def test_sc02_detect_changed_files_with_real_git(self) -> None:
        """SC-02: 一時 git リポジトリでの二層イベント判定・リネーム保護・全件フォールバック。"""
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            _git_run(repo, "init", "-b", "main")
            _git_run(repo, "config", "user.name", "CI Test")
            _git_run(repo, "config", "user.email", "ci-test@example.invalid")

            _write_text(repo / "README.md", "# title\n")
            _write_text(repo / "crates/ytb-core/src/lib.rs", "pub const V: u32 = 1;\n")
            _write_text(repo / "crates/ytb-gpui/src/movable.rs", "// identical text for rename test\n// line2\n// line3\n")
            _git_run(repo, "add", ".")
            _git_run(repo, "commit", "-m", "initial")
            base_first = _git_run(repo, "rev-parse", "HEAD")

            # feature ブランチを切り docs のみ変更
            _git_run(repo, "checkout", "-b", "feat-docs")
            _write_text(repo / "docs/note.md", "# note\n")
            _git_run(repo, "add", ".")
            _git_run(repo, "commit", "-m", "docs only")
            docs_head = _git_run(repo, "rev-parse", "HEAD")

            # GPUI 単独変更ブランチ
            _git_run(repo, "checkout", "-b", "feat-gpui", base_first)
            _write_text(repo / "crates/ytb-gpui/src/main.rs", "fn main() {}\n")
            _git_run(repo, "add", ".")
            _git_run(repo, "commit", "-m", "gpui only")
            gpui_head = _git_run(repo, "rev-parse", "HEAD")

            # main 側だけ別コードが進んでも merge-base 比較でスコープ判定されること
            _git_run(repo, "checkout", "main")
            _write_text(repo / "crates/ytb-core/src/lib.rs", "pub const V: u32 = 2;\n")
            _git_run(repo, "add", ".")
            _git_run(repo, "commit", "-m", "main advance")
            main_head = _git_run(repo, "rev-parse", "HEAD")

            pr_files = ci_changes.detect_changed_files(
                event="pull_request",
                base=main_head,
                head=docs_head,
                repo_root=repo,
            )
            self.assertEqual(pr_files, ["docs/note.md"])
            self.assertEqual(
                ci_changes.classify_paths(pr_files),
                ci_changes.all_false_flags(),
            )

            gpui_files = ci_changes.detect_changed_files(
                event="pull_request",
                base=main_head,
                head=gpui_head,
                repo_root=repo,
            )
            self.assertEqual(gpui_files, ["crates/ytb-gpui/src/main.rs"])
            self.assertEqual(
                ci_changes.classify_paths(gpui_files),
                self._flags(run_rustfmt=True, run_windows=True, run_windows_gpui=True),
            )

            # コードファイルを内容そのまま docs/ へ移動しても、--no-renames により
            # 削除された元パスが返り、docs 専用として誤スキップしないこと
            _git_run(repo, "checkout", "-b", "feat-rename", base_first)
            (repo / "docs").mkdir(parents=True, exist_ok=True)
            _git_run(repo, "mv", "crates/ytb-gpui/src/movable.rs", "docs/moved.md")
            _git_run(repo, "commit", "-m", "move code to docs without content edit")
            rename_head = _git_run(repo, "rev-parse", "HEAD")
            rename_files = ci_changes.detect_changed_files(
                event="pull_request",
                base=main_head,
                head=rename_head,
                repo_root=repo,
            )
            self.assertEqual(
                sorted(rename_files or []),
                ["crates/ytb-gpui/src/movable.rs", "docs/moved.md"],
            )
            self.assertEqual(
                ci_changes.classify_paths(rename_files),
                self._flags(run_rustfmt=True, run_windows=True, run_windows_gpui=True),
            )

            # 第 2 層統合ゲートイベント（push / merge_group / workflow_dispatch / 未知）および
            # 差分取得不能は常に None を返し、classify_paths で全 5 フラグ True になること
            for ev_kwargs in (
                {"event": "push", "before": base_first, "after": main_head},
                {"event": "push", "before": ci_changes.ZERO_SHA, "after": main_head},
                {"event": "push", "before": "deadbeef" * 5, "after": main_head},
                {"event": "merge_group", "base": base_first, "head": main_head},
                {"event": "workflow_dispatch"},
                {"event": "schedule"},
                {"event": "pull_request", "base": "", "head": docs_head},
                {"event": "pull_request", "base": "--fork-point", "head": docs_head},
                {"event": "pull_request", "base": main_head, "head": "--all"},
            ):
                with self.subTest(event_kwargs=ev_kwargs):
                    detected = ci_changes.detect_changed_files(repo_root=repo, **ev_kwargs)
                    self.assertIsNone(detected)
                    self.assertEqual(ci_changes.classify_paths(detected), ci_changes.all_true_flags())

    def test_sc02_local_inner_loop_plan_dirty_and_full(self) -> None:
        """SC-02: ローカル検証モード（--local-base / --plan / --full / ステージ済み・未追跡・不正 ref）。"""
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            _git_run(repo, "init", "-b", "main")
            _git_run(repo, "config", "user.name", "CI Test")
            _git_run(repo, "config", "user.email", "ci-test@example.invalid")

            _write_text(repo / "README.md", "# title\n")
            _write_text(repo / "scripts/ci_changes.py", "# stub\n")
            _write_text(repo / "scripts/sign_windows.ps1", "# stub\n")
            _git_run(repo, "add", ".")
            _git_run(repo, "commit", "-m", "initial")

            _git_run(repo, "checkout", "-b", "feat-local")
            _write_text(repo / "crates/ytb-gpui/src/main.rs", "fn main() {}\n")
            _git_run(repo, "add", ".")
            _git_run(repo, "commit", "-m", "gpui change")
            head_sha = _git_run(repo, "rev-parse", "HEAD")

            # クリーン状態では dirty=False・GPUI 単独のみ検出
            changed_clean, sha_clean, dirty_clean = ci_changes.detect_local_changed_files(
                "main", repo_root=repo
            )
            self.assertEqual(changed_clean, ["crates/ytb-gpui/src/main.rs"])
            self.assertEqual(sha_clean, head_sha)
            self.assertFalse(dirty_clean)

            # 先頭 `-` の ref はオプション解釈せず None（フェイルセーフ）を返すこと
            bad_ref_changed, _, _ = ci_changes.detect_local_changed_files(
                "--fork-point", repo_root=repo
            )
            self.assertIsNone(bad_ref_changed)

            # ステージ済みだが作業ツリー側だけ merge-base 相当へ戻された変更も取りこぼさないこと
            _write_text(repo / "scripts/sign_windows.ps1", "# changed\n")
            _git_run(repo, "add", "scripts/sign_windows.ps1")
            _write_text(repo / "scripts/sign_windows.ps1", "# stub\n")
            changed_staged, _, dirty_staged = ci_changes.detect_local_changed_files(
                "main", repo_root=repo
            )
            self.assertEqual(
                changed_staged,
                ["crates/ytb-gpui/src/main.rs", "scripts/sign_windows.ps1"],
            )
            self.assertTrue(dirty_staged)
            self.assertTrue(ci_changes.classify_paths(changed_staged)["run_windows_signing"])
            _git_run(repo, "reset", "HEAD", "scripts/sign_windows.ps1")

            # 未追跡 NSIS ファイルを追加すると dirty=True かつ和集合へ取り込まれる
            _write_text(repo / "installer/extra.nsi", "; test\n")
            changed_dirty, _, dirty_flag = ci_changes.detect_local_changed_files(
                "main", repo_root=repo
            )
            self.assertEqual(
                changed_dirty,
                ["crates/ytb-gpui/src/main.rs", "installer/extra.nsi"],
            )
            self.assertTrue(dirty_flag)

            # Windows 向け --plan 出力（rustfmt + workspace clippy/test + 署名スクリプト検証）
            buf_win = io.StringIO()
            with redirect_stdout(buf_win):
                rc = ci_changes.run_local_mode(
                    base_ref="main",
                    run_steps=False,
                    full=False,
                    repo_root=repo,
                    platform="win32",
                )
            self.assertEqual(rc, 0)
            out_win = buf_win.getvalue()
            self.assertIn(head_sha[:7], out_win)
            self.assertIn(head_sha, out_win)
            self.assertIn("`dirty`: `true`", out_win)
            self.assertIn("`run_windows_gpui=true`", out_win)
            self.assertIn("`run_windows_signing=true`", out_win)
            self.assertIn("`run_player=false`", out_win)
            self.assertIn("cargo fmt --all --check", out_win)
            self.assertIn(
                "cargo clippy -p ytb-core -p ytb-gpui --all-targets --locked -- -D warnings",
                out_win,
            )
            self.assertIn("cargo test -p ytb-core -p ytb-gpui --locked", out_win)
            self.assertIn("test_windows_signing_ci.ps1", out_win)
            self.assertNotIn("player:clippy", out_win)

            # 既定 --local-base の動的解決（特定開発ブランチ名ハードコードなし）
            self.assertEqual(ci_changes.resolve_default_local_base(repo_root=repo), "main")

            # --full 指定時は全 6 フラグ True（ytb-player 含む）
            buf_full = io.StringIO()
            with redirect_stdout(buf_full):
                rc_full = ci_changes.run_local_mode(
                    base_ref="main",
                    run_steps=False,
                    full=True,
                    repo_root=repo,
                    platform="win32",
                )
            self.assertEqual(rc_full, 0)
            out_full = buf_full.getvalue()
            self.assertIn("`full=true`", out_full)
            self.assertIn(
                "cargo clippy -p ytb-core -p ytb-gpui --all-targets --locked -- -D warnings",
                out_full,
            )
            self.assertIn("test_windows_signing_ci.ps1", out_full)
            self.assertIn("player:download-ffmpeg", out_full)
            self.assertIn(
                "cargo clippy -p ytb-player --locked --all-targets -- -D warnings",
                out_full,
            )
            self.assertIn("cargo test -p ytb-player --locked --all-targets", out_full)

            # player:clippy / player:test の env_overrides へ FFMPEG_DIR / PATH / LD_LIBRARY_PATH が注入されること
            win_plan = ci_changes.build_local_verification_plan(
                ci_changes.all_true_flags(), platform="win32", repo_root=repo
            )
            win_by_name = {s.name: s for s in win_plan}
            expected_win_root = str((repo / ".ffmpeg-cache" / "windows" / "ffmpeg").resolve())
            expected_win_bin = str((repo / ".ffmpeg-cache" / "windows" / "ffmpeg" / "bin").resolve())
            for step_name in ("player:clippy", "player:test"):
                env_map = win_by_name[step_name].env_overrides
                self.assertEqual(env_map.get("FFMPEG_DIR"), expected_win_root)
                self.assertTrue(env_map.get("PATH", "").startswith(expected_win_bin))
                self.assertNotIn("LD_LIBRARY_PATH", env_map)

            lin_env = ci_changes._build_player_ffmpeg_env(
                repo, "linux", base_env={"PATH": "/usr/bin", "LD_LIBRARY_PATH": "/usr/lib"}
            )
            expected_lin_root = str((repo / ".ffmpeg-cache" / "linux" / "ffmpeg").resolve())
            self.assertEqual(lin_env["FFMPEG_DIR"], expected_lin_root)
            self.assertEqual(
                lin_env["PATH"],
                f"{(repo / '.ffmpeg-cache' / 'linux' / 'ffmpeg' / 'bin').resolve()}:/usr/bin",
            )
            self.assertEqual(
                lin_env["LD_LIBRARY_PATH"],
                f"{(repo / '.ffmpeg-cache' / 'linux' / 'ffmpeg' / 'lib').resolve()}:/usr/lib",
            )

            # 非 Windows 環境では Windows 専用項目を SKIP (non-Windows) として明示する
            buf_linux = io.StringIO()
            with redirect_stdout(buf_linux):
                rc_linux = ci_changes.run_local_mode(
                    base_ref="main",
                    run_steps=False,
                    full=False,
                    repo_root=repo,
                    platform="linux",
                )
            self.assertEqual(rc_linux, 0)
            self.assertIn("SKIP (non-Windows)", buf_linux.getvalue())

    def test_sc02_player_ffmpeg_env_respects_local_ffmpeg_dir(self) -> None:
        """ローカル実行時は実在する FFMPEG_DIR を尊重し、--reuse-env-ffmpeg-dir を付与する。"""
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td) / "repo"
            local_ffmpeg = Path(td) / "local-ffmpeg"
            repo.mkdir()
            local_ffmpeg.mkdir()
            expected_root = str(local_ffmpeg.resolve())
            expected_bin = str((local_ffmpeg / "bin").resolve())
            expected_lib = str((local_ffmpeg / "lib").resolve())

            win_env = ci_changes._build_player_ffmpeg_env(
                repo,
                "win32",
                base_env={"FFMPEG_DIR": str(local_ffmpeg), "PATH": r"C:\Windows\System32"},
            )
            self.assertEqual(win_env["FFMPEG_DIR"], expected_root)
            self.assertEqual(win_env["PATH"], f"{expected_bin};C:\\Windows\\System32")

            lin_env = ci_changes._build_player_ffmpeg_env(
                repo,
                "linux",
                base_env={
                    "FFMPEG_DIR": str(local_ffmpeg),
                    "PATH": "/usr/bin",
                    "LD_LIBRARY_PATH": "/usr/lib",
                },
            )
            self.assertEqual(lin_env["FFMPEG_DIR"], expected_root)
            self.assertEqual(lin_env["PATH"], f"{expected_bin}:/usr/bin")
            self.assertEqual(lin_env["LD_LIBRARY_PATH"], f"{expected_lib}:/usr/lib")

            # 非実在の FFMPEG_DIR は .ffmpeg-cache へフォールバックする
            missing_env = ci_changes._build_player_ffmpeg_env(
                repo,
                "win32",
                base_env={"FFMPEG_DIR": str(Path(td) / "missing"), "PATH": r"C:\Windows\System32"},
            )
            self.assertEqual(
                missing_env["FFMPEG_DIR"],
                str((repo / ".ffmpeg-cache" / "windows" / "ffmpeg").resolve()),
            )

            plan = ci_changes.build_local_verification_plan(
                ci_changes.all_true_flags(), platform="win32", repo_root=repo
            )
            dl_step = next(s for s in plan if s.name == "player:download-ffmpeg")
            self.assertIn("--reuse-env-ffmpeg-dir", dl_step.argv)
            self.assertIn("--reuse-env-ffmpeg-dir", dl_step.display_command)

    def test_sc02_player_ffmpeg_env_forces_cache_in_github_actions(self) -> None:
        """GITHUB_ACTIONS=true では FFMPEG_DIR が実在しても .ffmpeg-cache を強制する。"""
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td) / "repo"
            local_ffmpeg = Path(td) / "local-ffmpeg"
            repo.mkdir()
            local_ffmpeg.mkdir()

            win_env = ci_changes._build_player_ffmpeg_env(
                repo,
                "win32",
                base_env={
                    "GITHUB_ACTIONS": "true",
                    "FFMPEG_DIR": str(local_ffmpeg),
                    "PATH": r"C:\Windows\System32",
                },
            )
            self.assertEqual(
                win_env["FFMPEG_DIR"],
                str((repo / ".ffmpeg-cache" / "windows" / "ffmpeg").resolve()),
            )

            lin_env = ci_changes._build_player_ffmpeg_env(
                repo,
                "linux",
                base_env={
                    "GITHUB_ACTIONS": "true",
                    "FFMPEG_DIR": str(local_ffmpeg),
                    "PATH": "/usr/bin",
                    "LD_LIBRARY_PATH": "/usr/lib",
                },
            )
            expected_lin_root = (repo / ".ffmpeg-cache" / "linux" / "ffmpeg").resolve()
            self.assertEqual(lin_env["FFMPEG_DIR"], str(expected_lin_root))
            self.assertEqual(lin_env["LD_LIBRARY_PATH"], f"{expected_lin_root / 'lib'}:/usr/lib")

    def test_sc02_player_ffmpeg_env_prefers_pinned_cache_over_env(self) -> None:
        """SHA-256 一致マーカー付き固定キャッシュと FFMPEG_DIR の両方がある場合は固定キャッシュを優先する。"""
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td) / "repo"
            local_ffmpeg = Path(td) / "local-ffmpeg"
            repo.mkdir()
            local_ffmpeg.mkdir()
            expected_env_root = str(local_ffmpeg.resolve())
            expected_env_bin = str((local_ffmpeg / "bin").resolve())

            for platform, host, path_val in (
                ("win32", "windows", r"C:\Windows\System32"),
                ("linux", "linux", "/usr/bin"),
            ):
                with self.subTest(platform=platform):
                    cache_root = repo / ".ffmpeg-cache" / host / "ffmpeg"
                    cache_root.mkdir(parents=True, exist_ok=True)
                    marker = cache_root / ".ytb-ffmpeg-sha256"
                    expected_cache_root = str(cache_root.resolve())
                    expected_cache_bin = str((cache_root / "bin").resolve())
                    env_dict = {"FFMPEG_DIR": str(local_ffmpeg), "PATH": path_val}
                    if platform != "win32":
                        env_dict["LD_LIBRARY_PATH"] = "/usr/lib"

                    # マーカー一致時は _build_player_ffmpeg_env と両 Cargo ステップとも固定キャッシュを選択
                    marker.write_text(
                        download_ffmpeg.ASSETS[host]["sha256"] + "\n",
                        encoding="utf-8",
                    )
                    pinned_env = ci_changes._build_player_ffmpeg_env(
                        repo, platform, base_env=env_dict
                    )
                    self.assertEqual(pinned_env["FFMPEG_DIR"], expected_cache_root)
                    self.assertTrue(pinned_env["PATH"].startswith(expected_cache_bin))
                    if platform != "win32":
                        self.assertEqual(
                            pinned_env["LD_LIBRARY_PATH"],
                            f"{(cache_root / 'lib').resolve()}:/usr/lib",
                        )
                    with mock.patch.dict(os.environ, env_dict, clear=True):
                        pinned_plan = ci_changes.build_local_verification_plan(
                            ci_changes.all_true_flags(),
                            platform=platform,
                            repo_root=repo,
                        )
                    pinned_by_name = {s.name: s for s in pinned_plan}
                    for step_name in ("player:clippy", "player:test"):
                        step_env = pinned_by_name[step_name].env_overrides
                        self.assertEqual(step_env.get("FFMPEG_DIR"), expected_cache_root)
                        self.assertTrue(step_env.get("PATH", "").startswith(expected_cache_bin))

                    # マーカー不一致時は FFMPEG_DIR を選択
                    marker.write_text("0" * 64 + "\n", encoding="utf-8")
                    stale_env = ci_changes._build_player_ffmpeg_env(
                        repo, platform, base_env=env_dict
                    )
                    self.assertEqual(stale_env["FFMPEG_DIR"], expected_env_root)
                    self.assertTrue(stale_env["PATH"].startswith(expected_env_bin))
                    with mock.patch.dict(os.environ, env_dict, clear=True):
                        stale_plan = ci_changes.build_local_verification_plan(
                            ci_changes.all_true_flags(),
                            platform=platform,
                            repo_root=repo,
                        )
                    stale_by_name = {s.name: s for s in stale_plan}
                    for step_name in ("player:clippy", "player:test"):
                        step_env = stale_by_name[step_name].env_overrides
                        self.assertEqual(step_env.get("FFMPEG_DIR"), expected_env_root)
                        self.assertTrue(step_env.get("PATH", "").startswith(expected_env_bin))

                    # マーカー未配置時は FFMPEG_DIR を選択
                    marker.unlink()
                    missing_env = ci_changes._build_player_ffmpeg_env(
                        repo, platform, base_env=env_dict
                    )
                    self.assertEqual(missing_env["FFMPEG_DIR"], expected_env_root)
                    with mock.patch.dict(os.environ, env_dict, clear=True):
                        missing_plan = ci_changes.build_local_verification_plan(
                            ci_changes.all_true_flags(),
                            platform=platform,
                            repo_root=repo,
                        )
                    missing_by_name = {s.name: s for s in missing_plan}
                    for step_name in ("player:clippy", "player:test"):
                        step_env = missing_by_name[step_name].env_overrides
                        self.assertEqual(step_env.get("FFMPEG_DIR"), expected_env_root)
                        self.assertTrue(step_env.get("PATH", "").startswith(expected_env_bin))

    def test_sc02_local_run_mode_and_win32_tool_resolution(self) -> None:
        """SC-02: --run の正常・途中失敗・OSError 捕捉および Windows シム優先解決。"""
        from contextlib import redirect_stderr
        from unittest import mock

        # Windows では .ps1 より .exe / .cmd / .bat を優先解決する
        def fake_which(name: str) -> str | None:
            mapping = {
                "pnpm.cmd": r"C:\npm\pnpm.cmd",
                "pnpm": r"C:\npm\pnpm.ps1",
            }
            return mapping.get(name)

        with mock.patch.object(ci_changes.shutil, "which", side_effect=fake_which):
            self.assertEqual(ci_changes._resolve_tool("pnpm", "win32"), r"C:\npm\pnpm.cmd")

        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            _git_run(repo, "init", "-b", "main")
            _git_run(repo, "config", "user.name", "CI Test")
            _git_run(repo, "config", "user.email", "ci-test@example.invalid")
            _write_text(repo / "README.md", "# title\n")
            _git_run(repo, "add", ".")
            _git_run(repo, "commit", "-m", "initial")

            # 1. 正常通過
            ok_steps = [
                ci_changes.VerificationStep(
                    name="step:ok",
                    display_command="python -c pass",
                    argv=(sys.executable, "-c", "pass"),
                ),
                ci_changes.VerificationStep(
                    name="step:skip",
                    display_command="win only",
                    skip_reason="non-Windows",
                ),
            ]
            buf_ok = io.StringIO()
            with (
                mock.patch.object(ci_changes, "build_local_verification_plan", return_value=ok_steps),
                redirect_stdout(buf_ok),
            ):
                rc_ok = ci_changes.run_local_mode(
                    base_ref="main", run_steps=True, full=False, repo_root=repo, platform="win32"
                )
            self.assertEqual(rc_ok, 0)
            self.assertIn("| `step:ok` | `python -c pass` | `PASS` |", buf_ok.getvalue())
            self.assertIn("`SKIP (non-Windows)`", buf_ok.getvalue())

            # 2. 途中失敗時は後続を SKIP (aborted) としサマリを出力して非ゼロ終了
            fail_steps = [
                ci_changes.VerificationStep(
                    name="step:fail",
                    display_command="python -c sys.exit(3)",
                    argv=(sys.executable, "-c", "import sys; sys.exit(3)"),
                ),
                ci_changes.VerificationStep(
                    name="step:after",
                    display_command="python -c pass",
                    argv=(sys.executable, "-c", "pass"),
                ),
            ]
            buf_fail = io.StringIO()
            with (
                mock.patch.object(ci_changes, "build_local_verification_plan", return_value=fail_steps),
                redirect_stdout(buf_fail),
            ):
                rc_fail = ci_changes.run_local_mode(
                    base_ref="main", run_steps=True, full=False, repo_root=repo, platform="win32"
                )
            self.assertEqual(rc_fail, 3)
            out_fail = buf_fail.getvalue()
            self.assertIn("### Local Verification Summary", out_fail)
            self.assertIn("`FAIL (exit 3)`", out_fail)
            self.assertIn("`SKIP (aborted)`", out_fail)

            # 3. 起動不能コマンド（FileNotFoundError / OSError）でもクラッシュせずサマリ出力・exit 127
            missing_steps = [
                ci_changes.VerificationStep(
                    name="step:missing",
                    display_command="missing-cmd",
                    argv=("__definitely_nonexistent_binary_ytb__",),
                ),
                ci_changes.VerificationStep(
                    name="step:after-missing",
                    display_command="python -c pass",
                    argv=(sys.executable, "-c", "pass"),
                ),
            ]
            buf_missing = io.StringIO()
            err_missing = io.StringIO()
            with (
                mock.patch.object(ci_changes, "build_local_verification_plan", return_value=missing_steps),
                redirect_stdout(buf_missing),
                redirect_stderr(err_missing),
            ):
                rc_missing = ci_changes.run_local_mode(
                    base_ref="main", run_steps=True, full=False, repo_root=repo, platform="win32"
                )
            self.assertEqual(rc_missing, 127)
            out_missing = buf_missing.getvalue()
            self.assertIn("### Local Verification Summary", out_missing)
            self.assertIn("`FAIL (FileNotFoundError)`", out_missing)
            self.assertIn("`SKIP (aborted)`", out_missing)

        # 4. Node.js 24+ メジャーバージョン案内（不足・未起動時は案内を返し、24+ では None）
        with mock.patch.object(
            ci_changes.subprocess,
            "run",
            return_value=subprocess.CompletedProcess(["node", "--version"], 0, stdout="v24.1.0\n", stderr=""),
        ):
            self.assertIsNone(ci_changes.check_node_major_version("node"))

        with mock.patch.object(
            ci_changes.subprocess,
            "run",
            return_value=subprocess.CompletedProcess(["node", "--version"], 0, stdout="v22.18.0\n", stderr=""),
        ):
            notice_old = ci_changes.check_node_major_version("node")
            self.assertIsNotNone(notice_old)
            assert notice_old is not None
            self.assertIn("24+", notice_old)

        with mock.patch.object(ci_changes.subprocess, "run", side_effect=FileNotFoundError("no node")):
            notice_missing = ci_changes.check_node_major_version("node")
            self.assertIsNotNone(notice_missing)
            assert notice_missing is not None
            self.assertIn("24+", notice_missing)

        with mock.patch.object(
            ci_changes.subprocess,
            "run",
            side_effect=subprocess.TimeoutExpired(["node", "--version"], 10),
        ):
            notice_timeout = ci_changes.check_node_major_version("node")
            self.assertIsNotNone(notice_timeout)
            assert notice_timeout is not None
            self.assertIn("NOTE:", notice_timeout)
            self.assertIn("24+", notice_timeout)

        # 4b. run_local_mode で node --version が TimeoutExpired でも異常終了せず本処理へ進むこと
        with tempfile.TemporaryDirectory() as td_timeout:
            repo_timeout = Path(td_timeout)
            _git_run(repo_timeout, "init", "-b", "main")
            _git_run(repo_timeout, "config", "user.name", "CI Test")
            _git_run(repo_timeout, "config", "user.email", "ci-test@example.invalid")
            _write_text(repo_timeout / "README.md", "# title\n")
            _git_run(repo_timeout, "add", ".")
            _git_run(repo_timeout, "commit", "-m", "initial")

            ext_steps = [
                ci_changes.VerificationStep(
                    name="consistency:extension-test",
                    display_command="node --test extension/shared.test.js",
                    argv=("node", "--test", "extension/shared.test.js"),
                ),
            ]
            real_subprocess_run = ci_changes.subprocess.run

            def _fake_run_with_node_timeout(
                argv: list[str], **kwargs: object
            ) -> subprocess.CompletedProcess[str]:
                if argv and argv[0] == "node":
                    if len(argv) >= 2 and argv[1] == "--version":
                        raise subprocess.TimeoutExpired(argv, 10)
                    return subprocess.CompletedProcess(argv, 0)
                return real_subprocess_run(argv, **kwargs)  # type: ignore[arg-type]

            buf_timeout = io.StringIO()
            err_timeout = io.StringIO()
            with (
                mock.patch.object(ci_changes, "build_local_verification_plan", return_value=ext_steps),
                mock.patch.object(ci_changes.subprocess, "run", side_effect=_fake_run_with_node_timeout),
                redirect_stdout(buf_timeout),
                redirect_stderr(err_timeout),
            ):
                rc_timeout = ci_changes.run_local_mode(
                    base_ref="main", run_steps=True, full=False, repo_root=repo_timeout, platform="win32"
                )
            self.assertEqual(rc_timeout, 0)
            self.assertIn("NOTE:", err_timeout.getvalue())
            self.assertIn("24+", err_timeout.getvalue())
            self.assertIn(
                "| `consistency:extension-test` | `node --test extension/shared.test.js` | `PASS` |",
                buf_timeout.getvalue(),
            )


class TestInvariantsAndWorkflowContracts(unittest.TestCase):
    """SC-11: Ubuntu ランナー版固定・ci_changes 実在パス・invariants.json path_globs を検証する。"""

    def test_sc11_ubuntu_runners_ci_changes_and_invariants_globs(self) -> None:
        # 1. .github/workflows/{ci,release,security}.yml の Ubuntu ランナー版固定（仕様決定 AI）
        expected_runners = {
            "ci.yml": "ubuntu-26.04",
            "security.yml": "ubuntu-26.04",
            "release.yml": "ubuntu-26.04",
        }
        self.assertEqual(
            _strip_yaml_inline_comment("runs-on: ubuntu-24.04 # ubuntu-latest へ戻さない"),
            "runs-on: ubuntu-24.04",
        )
        self.assertEqual(
            _strip_yaml_inline_comment("runs-on: ['ubuntu-24.04'] # matrix"),
            "runs-on: ['ubuntu-24.04']",
        )
        for wf_name, expected_ubuntu in expected_runners.items():
            with self.subTest(workflow=wf_name):
                wf_path = REPO_ROOT / ".github" / "workflows" / wf_name
                wf_text = wf_path.read_text(encoding="utf-8")
                non_comment = "\n".join(
                    _strip_yaml_inline_comment(line)
                    for line in wf_text.splitlines() if not line.lstrip().startswith("#")
                )
                self.assertNotIn("ubuntu-latest", non_comment)
                ubuntu_tokens = re.findall(r"\bubuntu-[A-Za-z0-9_.-]+", non_comment)
                self.assertGreaterEqual(len(ubuntu_tokens), 1, wf_name)
                for tok in ubuntu_tokens:
                    self.assertEqual(tok, expected_ubuntu, f"{wf_name}: {tok} != {expected_ubuntu}")
                if wf_name == "release.yml":
                    self.assertIn("runs-on: windows-latest", wf_text)
                    self.assertNotIn("libwebkit2gtk", wf_text)
                    self.assertNotIn("pnpm", wf_text)

        # 2. scripts/ci_changes.py の NON_CODE_FILES / NON_CODE_PREFIXES / WINDOWS_SIGNING_PYTHON_SCRIPTS が実在すること
        for rel in ci_changes.NON_CODE_FILES:
            with self.subTest(non_code_file=rel):
                self.assertTrue((REPO_ROOT / rel).is_file(), f"NON_CODE_FILES に存在しないパス: {rel}")
        self.assertGreaterEqual(len(ci_changes.WINDOWS_SIGNING_PYTHON_SCRIPTS), 1)
        for rel in sorted(ci_changes.WINDOWS_SIGNING_PYTHON_SCRIPTS):
            with self.subTest(windows_signing_python=rel):
                self.assertTrue(
                    (REPO_ROOT / rel).is_file(),
                    f"WINDOWS_SIGNING_PYTHON_SCRIPTS に存在しないパス: {rel}",
                )
        for prefix in ci_changes.NON_CODE_PREFIXES:
            with self.subTest(non_code_prefix=prefix):
                d = REPO_ROOT / prefix.rstrip("/")
                self.assertTrue(d.is_dir(), f"NON_CODE_PREFIXES に存在しないディレクトリ: {prefix}")
                self.assertTrue(
                    any(p.is_file() for p in d.rglob("*")),
                    f"NON_CODE_PREFIXES 配下にファイルが存在しない: {prefix}",
                )

        # 3. .agents/invariants.json の各エントリの path_globs が少なくとも 1 件の実ファイルに一致すること
        inv_path = REPO_ROOT / ".agents" / "invariants.json"
        inv_data = json.loads(inv_path.read_text(encoding="utf-8"))
        questions = inv_data.get("questions", {})
        self.assertGreaterEqual(len(questions), 1)
        for q_name, q_entry in questions.items():
            globs = q_entry.get("path_globs", [])
            self.assertGreaterEqual(len(globs), 1, f"{q_name} に path_globs が無い")
            for pattern in globs:
                with self.subTest(invariant=q_name, glob=pattern):
                    matches = [p for p in REPO_ROOT.glob(pattern) if p.is_file()]
                    self.assertGreaterEqual(
                        len(matches),
                        1,
                        f"{q_name} の path_globs `{pattern}` に一致する実ファイルが無い",
                    )

        # 4. crates/ytb-player/{src,tests}/**/*.rs の .ffmpeg-cache フォールバック参照は CARGO_MANIFEST_DIR 基準であること
        player_root = REPO_ROOT / "crates" / "ytb-player"
        checked_cache_files = 0
        for subdir in ("src", "tests"):
            for rs_path in sorted((player_root / subdir).rglob("*.rs")):
                src = rs_path.read_text(encoding="utf-8")
                if ".ffmpeg-cache" not in src:
                    continue
                checked_cache_files += 1
                with self.subTest(player_ffmpeg_cache=rs_path.relative_to(REPO_ROOT).as_posix()):
                    self.assertIn(
                        'env!("CARGO_MANIFEST_DIR")',
                        src,
                        f"{rs_path} は .ffmpeg-cache 参照時に env!(\"CARGO_MANIFEST_DIR\") を使用すること",
                    )
                    self.assertNotRegex(
                        src,
                        r'(?:Path::new|PathBuf::from)\(\s*"(?:\./)?\.ffmpeg-cache',
                        f"{rs_path} で .ffmpeg-cache をカレントディレクトリ相対で直指定しないこと",
                    )
        self.assertGreaterEqual(checked_cache_files, 1)

    def test_sc11_ci_player_cargo_steps_do_not_use_bash_on_windows_msvc(self) -> None:
        """SC-11: Windows MSVC 環境セットアップを使う player ジョブの cargo 実行ステップは shell: bash を禁止する。

        Windows の Git Bash は /usr/bin/link.exe（GNU coreutils）を PATH 先頭へ挿入するため、
        MSVC link.exe を使う cargo clippy / cargo test ステップに shell: bash を付けると
        exit code 101 でリンク失敗する回帰を機械検証で防止する。
        """
        ci_text = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        lines = ci_text.splitlines()
        # player ジョブ範囲を抽出
        start = next(i for i, line in enumerate(lines) if line.startswith("  player:"))
        end = next(
            (i for i in range(start + 1, len(lines)) if re.match(r"^  [A-Za-z0-9_-]+:", lines[i])),
            len(lines),
        )
        player_lines = lines[start:end]
        player_block = "\n".join(player_lines)
        self.assertIn("./.github/actions/setup-msvc", player_block)
        self.assertIn("steps.player-args.outputs.args", player_block)

        # ステップ単位へ分割（`      - ` が各ステップの開始）
        steps: list[list[str]] = []
        current: list[str] = []
        for line in player_lines:
            if line.startswith("      - "):
                if current:
                    steps.append(current)
                current = [line]
            elif current:
                current.append(line)
        if current:
            steps.append(current)

        cargo_steps = 0
        for step in steps:
            step_text = "\n".join(step)
            has_bash = any(
                _strip_yaml_inline_comment(l).strip() == "shell: bash"
                for l in step
            )
            # 実行コマンド行として cargo clippy / cargo test を呼ぶステップを判定（echo のみの行は除外）
            runs_cargo = any(
                re.match(r"^(?:run:\s*)?cargo\s+(?:clippy|test|check|build)\b", l.strip())
                for l in step
            )
            if runs_cargo:
                cargo_steps += 1
                self.assertFalse(
                    has_bash,
                    f"player ジョブの cargo 実行ステップに shell: bash が指定されている:\n{step_text}",
                )
        self.assertGreaterEqual(cargo_steps, 2, "player ジョブに clippy / test の cargo ステップが必要")

    def test_sc11_internal_script_packages_synced_in_py_compile_and_ci_changes(self) -> None:
        """SC-11: scripts/_*/ 内部パッケージが py_compile と ci_changes に漏れなく同期されていること。"""
        scripts_dir = REPO_ROOT / "scripts"
        pkg_names = sorted(
            d.name
            for d in scripts_dir.iterdir()
            if d.is_dir()
            and d.name.startswith("_")
            and d.name != "__pycache__"
            and any(d.glob("*.py"))
        )
        self.assertGreaterEqual(len(pkg_names), 1, "scripts/_* 内部パッケージが見つからない")

        action_path = REPO_ROOT / ".github" / "actions" / "run-script-checks" / "action.yml"
        self.assertTrue(action_path.is_file(), f"{action_path} が見つからない")
        action_py_compile_lines = [
            line
            for line in action_path.read_text(encoding="utf-8").splitlines()
            if "py_compile" in line
        ]
        ci_text = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        release_text = (REPO_ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        skill_py_compile_lines = [
            line
            for line in (
                REPO_ROOT / ".devin" / "skills" / "yt-browser-pre-push-verification" / "SKILL.md"
            ).read_text(encoding="utf-8").splitlines()
            if "python3 -W error -m py_compile" in line
        ]
        plan = ci_changes.build_local_verification_plan(ci_changes.all_false_flags())
        py_compile_step = next(s for s in plan if s.name == "consistency:py_compile")

        self.assertGreaterEqual(len(action_py_compile_lines), 1)
        self.assertGreaterEqual(len(skill_py_compile_lines), 1)
        self.assertNotIn("py_compile", ci_text)
        self.assertNotIn("py_compile", release_text)
        self.assertRegex(
            ci_text,
            r"(?m)^\s*-\s*uses:\s*\./\.github/actions/run-script-checks\r?\n\s*with:\r?\n\s*bump_check_mode:\s*always$",
        )
        self.assertRegex(
            release_text,
            r"(?m)^\s*-\s*uses:\s*\./\.github/actions/run-script-checks\r?\n\s*with:\r?\n\s*bump_check_mode:\s*skip$",
        )

        self.assertTrue(
            any('pathlib.Path("scripts").rglob("*.py")' in line for line in action_py_compile_lines),
            '.github/actions/run-script-checks/action.yml の py_compile が scripts/ 再帰列挙になっていない',
        )
        self.assertIn('rglob("*.py")', py_compile_step.display_command)

        for pkg in pkg_names:
            glob_token = f"scripts/{pkg}/*.py"
            with self.subTest(package=pkg):
                self.assertTrue(
                    any(glob_token in line for line in skill_py_compile_lines),
                    f".devin/skills/yt-browser-pre-push-verification/SKILL.md の py_compile に `{glob_token}` が無い",
                )
                expected_pkg_flags = ci_changes.all_false_flags()
                expected_pkg_flags["run_windows"] = True
                self.assertEqual(
                    ci_changes.classify_paths([f"scripts/{pkg}/__init__.py"]),
                    expected_pkg_flags,
                    f"scripts/ci_changes.py の分類で `scripts/{pkg}/__init__.py` が run_windows のみ扱いになっていない",
                )


if __name__ == "__main__":
    unittest.main()
