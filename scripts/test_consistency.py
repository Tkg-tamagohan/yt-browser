#!/usr/bin/env python3
"""check_consistency（C-07: rust-cycles 以外）の単体テスト。

テスト ID:
  SC-06: check_consistency のパーサ・新規静的検査（C-01〜C-06, C-08, C-09）
"""

from __future__ import annotations

import base64
import contextlib
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import check_consistency as cdc  # noqa: E402
from _test_support import (  # noqa: E402
    CONFLICT_BEGIN,
    CONFLICT_END,
    CONFLICT_MID,
    _write_text,
)


class TestConsistencyChecks(unittest.TestCase):
    """SC-06: check_consistency のパーサ・新規検査の単体テスト。"""

    def test_sc06_find_call_open_paren_generics(self) -> None:
        rust_lt = "app.emit_to::<'a, Payload>(\"chat\", \"chat://reset\");"
        open_rs = cdc.find_call_open_paren(
            rust_lt, rust_lt.index("emit_to") + len("emit_to"), rust=True
        )
        self.assertIsNotNone(open_rs)
        assert open_rs is not None
        self.assertEqual(rust_lt[open_rs], "(")

        not_call = "if (invoke < other) { let z = invoke < a; invoke_later(); }"
        self.assertIsNone(cdc.find_call_open_paren(not_call, len("if (invoke")))

    def test_sc06_ci_gate_validation(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ci = Path(td) / "ci.yml"
            _write_text(
                ci,
                """name: CI
jobs:
  changes:
    outputs:
      run_frontend: ${{ steps.c.outputs.run_frontend }}
      run_windows: ${{ steps.c.outputs.run_windows }}
      run_windows_gpui: ${{ steps.c.outputs.run_windows_gpui }}
  consistency:
    runs-on: ubuntu-26.04
  frontend:
    needs: changes
    if: needs.changes.outputs.run_frontend == 'true'
  windows:
    needs:
      - changes
    if: needs.changes.outputs.run_windows == 'true'
    steps:
      - name: GPUI only
        if: needs.changes.outputs.run_windows_gpui == 'true'
        run: echo gpui
  ci-status:
    name: CI
    needs: [changes, consistency, frontend, windows]
    runs-on: ubuntu-26.04
    if: always()
    steps:
      - env:
          EVENT_NAME: ${{ github.event_name }}
        run: |
          conditional = {
              "frontend": "run_frontend",
              "windows": "run_windows",
          }
          if flag not in ("true", "false"):
              pass
          if event_name != "pull_request" and flag != "true":
              pass
""",
            )
            self.assertEqual(cdc.check_ci_gate(ci).worst(), cdc.OK)

            # 存在しない changes output 参照・needs: changes 欠落・steps.outputs typo・非単一 if を ERROR 検出
            _write_text(
                ci,
                """name: CI
jobs:
  changes:
    outputs:
      run_frontend: ${{ steps.c.outputs.run_typo }}
  consistency:
    runs-on: ubuntu-26.04
    if: github.event_name == 'push'
  frontend:
    if: needs.changes.outputs.run_missing == 'true'
  ci-status:
    name: CI
    needs: [consistency, frontend]
    runs-on: ubuntu-26.04
""",
            )
            res = cdc.check_ci_gate(ci)
            self.assertEqual(res.worst(), cdc.ERROR)
            joined = "\n".join(msg for _, msg in res.items)
            self.assertIn("if: always()", joined)
            self.assertIn("changes", joined)
            self.assertIn("run_missing", joined)
            self.assertIn("run_typo", joined)
            self.assertIn("単一フラグ形式", joined)
            self.assertIn("`needs:` に `changes`", joined)

            # conditional 辞書とジョブ直下 if: の不一致（未登録・フラグ不一致・余剰キー）を ERROR 検出
            _write_text(
                ci,
                """name: CI
jobs:
  changes:
    outputs:
      run_frontend: ${{ steps.c.outputs.run_frontend }}
      run_rustfmt: ${{ steps.c.outputs.run_rustfmt }}
  consistency:
    runs-on: ubuntu-26.04
  frontend:
    needs: changes
    if: needs.changes.outputs.run_frontend == 'true'
  rustfmt:
    needs: changes
    if: needs.changes.outputs.run_rustfmt == 'true'
  ci-status:
    name: CI
    needs: [changes, consistency, frontend, rustfmt]
    runs-on: ubuntu-26.04
    if: always()
    steps:
      - run: |
          conditional = {
              "frontend": "run_wrong_flag",
              "consistency": "run_frontend",
          }
""",
            )
            res_cond = cdc.check_ci_gate(ci)
            self.assertEqual(res_cond.worst(), cdc.ERROR)
            joined_cond = "\n".join(msg for _, msg in res_cond.items)
            self.assertIn("rustfmt", joined_cond)
            self.assertIn("run_wrong_flag", joined_cond)
            self.assertIn("consistency", joined_cond)
            self.assertIn("EVENT_NAME", joined_cond)
            self.assertIn("フェイルクローズ", joined_cond)
            self.assertIn("非 `pull_request`", joined_cond)

    def test_sc06_extension_constants_and_text_syntax(self) -> None:
        # 現行リポジトリの鍵が native_host.rs の定数と導出一致すること
        self.assertEqual(cdc.check_extension_constants().worst(), cdc.OK)

        with tempfile.TemporaryDirectory() as td:
            bad_mf = Path(td) / "manifest.json"
            _write_text(
                bad_mf,
                json.dumps(
                    {
                        "key": base64.b64encode(b"tampered-public-key").decode("ascii"),
                        "background": {"service_worker": "missing_bg.js"},
                    }
                ),
            )
            res = cdc.check_extension_constants(manifest_path=bad_mf)
            self.assertEqual(res.worst(), cdc.ERROR)
            msgs = "\n".join(msg for _, msg in res.items)
            self.assertIn("不一致", msgs)
            self.assertIn("missing_bg.js", msgs)

            # managed/mod.rs の APP_IDENTIFIER 不一致・欠落を検出すること
            bad_managed = Path(td) / "managed_mod_mismatch.rs"
            _write_text(
                bad_managed,
                'pub const APP_IDENTIFIER: &str = "io.github.example.other-app";\n',
            )
            res_id = cdc.check_extension_constants(managed_mod_path=bad_managed)
            self.assertEqual(res_id.worst(), cdc.ERROR)
            self.assertIn("不一致", "\n".join(msg for _, msg in res_id.items))

            missing_managed = Path(td) / "managed_mod_missing.rs"
            _write_text(missing_managed, "// no constant\n")
            res_missing = cdc.check_extension_constants(
                managed_mod_path=missing_managed
            )
            self.assertEqual(res_missing.worst(), cdc.ERROR)
            self.assertIn(
                "APP_IDENTIFIER を読めない",
                "\n".join(msg for _, msg in res_missing.items),
            )

            # paths.rs にリテラル重複定義または pub use 欠落がある場合は ERROR とすること
            dup_paths = Path(td) / "paths_dup.rs"
            _write_text(
                dup_paths,
                'pub const APP_IDENTIFIER: &str = "io.github.tkg-tamagohan.yt-browser";\n',
            )
            res_dup = cdc.check_extension_constants(paths_rs_path=dup_paths)
            self.assertEqual(res_dup.worst(), cdc.ERROR)
            self.assertIn("重複定義", "\n".join(msg for _, msg in res_dup.items))

            missing_reexport = Path(td) / "paths_no_reexport.rs"
            _write_text(missing_reexport, "// missing reexport\n")
            res_reexport = cdc.check_extension_constants(
                paths_rs_path=missing_reexport
            )
            self.assertEqual(res_reexport.worst(), cdc.ERROR)
            self.assertIn("pub use", "\n".join(msg for _, msg in res_reexport.items))

        # check_text_and_syntax の不正ファイル検出
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            _write_text(root / "ok.json", '{"ok": true}\n')
            _write_text(root / "bad_utf8.md", f"mojibake: {chr(0xFFFD)}\n")
            _write_text(
                root / "conflict.md",
                f"{CONFLICT_BEGIN}a\n{CONFLICT_MID}b\n{CONFLICT_END}",
            )
            _write_text(root / "broken.json", "{invalid json}\n")
            _write_text(root / "broken.xml", "<root><unclosed></root>\n")
            # .ffmpeg-cache 配下の外部 HTML/JSON は C-06 (text-and-syntax) の走査対象から除外されること
            _write_text(
                root / ".ffmpeg-cache/windows/ffmpeg/doc/ffmpeg.html",
                f"external {chr(0xFFFD)}\n{CONFLICT_MID}",
            )
            _write_text(
                root / ".ffmpeg-cache/windows/ffmpeg/ytb-ffmpeg-manifest.json",
                "{invalid external cache}\n",
            )

            syn = cdc.check_text_and_syntax(root=root)
            self.assertEqual(syn.worst(), cdc.ERROR)
            joined = "\n".join(msg for _, msg in syn.items)
            self.assertIn("bad_utf8.md", joined)
            self.assertIn("conflict.md", joined)
            self.assertIn("broken.json", joined)
            self.assertIn("broken.xml", joined)
            self.assertNotIn(".ffmpeg-cache", joined)

    def test_sc06_iter_repo_text_files_prunes_skip_dirs(self) -> None:
        """SC-06: iter_repo_text_files が通常ファイルのみ昇順で返し SKIP_DIR_NAMES 配下へ降下しないこと。"""
        from _consistency import docs_and_syntax

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            expected = [
                root / "a.md",
                root / "dir" / "b.py",
                root / "dir" / "sub" / "c.json",
                root / "z.toml",
            ]
            for p in expected:
                _write_text(p, "ok\n")
            _write_text(root / "ignored.bin", "binary")
            (root / "dir" / "fake.md").mkdir(parents=True)
            for skip_name in sorted(docs_and_syntax.SKIP_DIR_NAMES):
                _write_text(root / skip_name / "skipped.md", "skip\n")
                _write_text(root / "dir" / skip_name / "nested.py", "skip\n")

            visited_dirs: list[Path] = []
            real_walk = os.walk

            def spy_walk(top: Path | str, *args: object, **kwargs: object):
                for dirpath, dirnames, filenames in real_walk(top, *args, **kwargs):
                    visited_dirs.append(Path(dirpath))
                    yield dirpath, dirnames, filenames

            with mock.patch.object(docs_and_syntax.os, "walk", side_effect=spy_walk):
                result = cdc.iter_repo_text_files(root=root)

            self.assertEqual(result, sorted(expected))
            self.assertTrue(all(p.is_file() for p in result))
            for visited in visited_dirs:
                rel_parts = visited.relative_to(root).parts
                self.assertFalse(
                    any(part in docs_and_syntax.SKIP_DIR_NAMES for part in rel_parts),
                    f"SKIP_DIR_NAMES 配下へ降下した: {visited}",
                )

    def test_sc06_test_ids_duplicates_and_placement(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            src_rs = root / "crates" / "ytb-core" / "src"
            src_tests = root / "crates" / "ytb-core" / "tests"
            _write_text(
                src_rs / "lib.rs",
                """/// DB-OK-01
#[test]
fn db_ok_01() {}
""",
            )
            ok_res = cdc.check_test_ids(src_dir=src_rs, tests_dir=src_tests)
            self.assertEqual(ok_res.worst(), cdc.OK, ok_res.items)

            _write_text(
                src_rs / "dup.rs",
                """/// DB-OK-01
#[test]
fn db_ok_01_dup() {}
""",
            )
            _write_text(
                src_tests / "misplaced.rs",
                """/// DB-BAD-01
fn db_bad_01_without_attr() {}
""",
            )
            err_res = cdc.check_test_ids(src_dir=src_rs, tests_dir=src_tests)
            self.assertEqual(err_res.worst(), cdc.ERROR)
            err_msgs = chr(10).join(msg for _, msg in err_res.items)
            self.assertIn("DB-OK-01` が重複", err_msgs)
            self.assertIn("DB-BAD-01` の直後", err_msgs)

    def test_sc06_dev_assets_and_invariants(self) -> None:
        # 現行リポジトリは C-08 (dev-assets) で ERROR 0 件となること（巨大 invariants の WARN は許容）
        real_res = cdc.check_dev_assets_and_invariants()
        self.assertNotEqual(real_res.worst(), cdc.ERROR, real_res.items)

        def write_valid_fixture(root: Path) -> None:
            _write_text(
                root / ".gitignore",
                ".DS_Store\nnode_modules\n/build\n/target\n/.ffmpeg-cache\n"
                ".env\n.env.*\n!.env.example\n__pycache__/\n*.py[cod]\n",
            )
            _write_text(
                root / "AGENTS.md",
                "# AGENTS.md\n\n- 簡潔な規約。\n",
            )
            _write_text(
                root / ".devin/skills/sample-skill/SKILL.md",
                "---\n"
                "name: sample-skill\n"
                "description: サンプル手順\n"
                "---\n"
                "参照: scripts/tool.py と docs/spec.md\n",
            )
            _write_text(root / "scripts/tool.py", "print('ok')\n")
            _write_text(
                root / "scripts/README.md",
                "# scripts/\n\n## スクリプト一覧\n\n"
                "| スクリプト | 用途 |\n"
                "|---|---|\n"
                "| `tool.py` | 補助 |\n",
            )
            _write_text(root / "docs/spec.md", "# spec\n")
            _write_text(
                root / ".agents/invariants.json",
                json.dumps(
                    {
                        "questions": {
                            "sample_q": {
                                "instructions": "Check added lines in diff.",
                                "criteria": {
                                    "true_description": "Violation introduced in diff.",
                                    "false_description": "No violation introduced.",
                                },
                                "threshold": 0.7,
                                "warn_threshold": 0.4,
                                "path_globs": ["scripts/*.py"],
                            }
                        }
                    }
                )
                + "\n",
            )

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            write_valid_fixture(root)
            self.assertEqual(cdc.check_dev_assets_and_invariants(root).worst(), cdc.OK)

        negative_mutations: tuple[tuple[str, dict[str, str], str], ...] = (
            (
                "skill_name_mismatch",
                {
                    ".devin/skills/sample-skill/SKILL.md": (
                        "---\nname: wrong-name\ndescription: desc\n---\n"
                    )
                },
                "親ディレクトリ名 `sample-skill` と一致しない",
            ),
            (
                "skill_empty_description",
                {
                    ".devin/skills/sample-skill/SKILL.md": (
                        "---\nname: sample-skill\ndescription:   \n---\n"
                    )
                },
                "description が空または未定義",
            ),
            (
                "skill_stale_e2e_backup",
                {
                    ".devin/skills/sample-skill/SKILL.md": (
                        "---\nname: sample-skill\ndescription: desc\n---\n"
                        "退避ファイル .e2e-backup を残す\n"
                    )
                },
                ".e2e-backup",
            ),
            (
                "skill_missing_path_ref",
                {
                    ".devin/skills/sample-skill/SKILL.md": (
                        "---\nname: sample-skill\ndescription: desc\n---\n"
                        "存在しない docs/missing.md を参照\n"
                    )
                },
                "docs/missing.md",
            ),
            (
                "scripts_readme_missing_entry",
                {
                    "scripts/extra.py": "print('extra')\n",
                },
                "scripts/extra.py が scripts/README.md のスクリプト一覧表に未掲載",
            ),
            (
                "scripts_readme_stale_entry",
                {
                    "scripts/README.md": (
                        "# scripts/\n\n## スクリプト一覧\n\n"
                        "| スクリプト | 用途 |\n"
                        "|---|---|\n"
                        "| `tool.py` | 補助 |\n"
                        "| `ghost.ps1` | 存在しない |\n"
                    )
                },
                "`ghost.ps1` が scripts/ に存在しない",
            ),
            (
                "skill_null_description",
                {
                    ".devin/skills/sample-skill/SKILL.md": (
                        "---\nname: sample-skill\ndescription: null\n---\n"
                    )
                },
                "description が空または未定義",
            ),
            (
                "skill_comment_only_continuation_description",
                {
                    ".devin/skills/sample-skill/SKILL.md": (
                        "---\nname: sample-skill\ndescription: # 注釈\n"
                        "  # 説明は後で追加\n---\n参照: docs/spec.md\n"
                    )
                },
                "description が空または未定義",
            ),
            (
                "scripts_readme_blank_line_split",
                {
                    "scripts/extra.py": "print('extra')\n",
                    "scripts/README.md": (
                        "# scripts/\n\n## スクリプト一覧\n\n"
                        "| スクリプト | 用途 |\n"
                        "|---|---|\n"
                        "| `tool.py` | 補助 |\n"
                        "\n"
                        "| `extra.py` | 表の外 |\n"
                    ),
                },
                "scripts/extra.py が scripts/README.md のスクリプト一覧表に未掲載",
            ),
            (
                "script_table_separator_column_mismatch",
                {
                    "scripts/README.md": (
                        "# scripts/\n\n## スクリプト一覧\n\n"
                        "| スクリプト | 用途 |\n"
                        "|---|\n"
                        "| `tool.py` | 補助 |\n"
                    )
                },
                "区切り行の列数が見出しと一致しない",
            ),
            (
                "skill_url_then_missing_repo_path",
                {
                    ".devin/skills/sample-skill/SKILL.md": (
                        "---\nname: sample-skill\ndescription: desc\n---\n"
                        "`https://example.com`、`docs/missing.md` を参照\n"
                    )
                },
                "docs/missing.md",
            ),
            (
                "invariants_broken_path_glob",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "stale_rule": {
                                    "instructions": "Check added lines in diff.",
                                    "criteria": {
                                        "true_description": "Violation introduced.",
                                        "false_description": "No violation.",
                                    },
                                    "threshold": 0.7,
                                    "warn_threshold": 0.4,
                                    "path_globs": ["src-tauri/src/**/*.rs"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "一致する実ファイルが無い",
            ),
            (
                "invariants_missing_criteria",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "bad_rule": {
                                    "instructions": "Check added lines.",
                                    "path_globs": ["scripts/*.py"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "criteria が欠落または不正",
            ),
            (
                "invariants_empty_true_description",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "bad_rule": {
                                    "instructions": "Check added lines.",
                                    "criteria": {
                                        "true_description": "   ",
                                        "false_description": "No violation.",
                                    },
                                    "path_globs": ["scripts/*.py"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "criteria.true_description が空または不正",
            ),
            (
                "invariants_empty_instructions",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "bad_rule": {
                                    "instructions": "",
                                    "criteria": {
                                        "true_description": "Violation.",
                                        "false_description": "No violation.",
                                    },
                                    "path_globs": ["scripts/*.py"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "instructions が空または不正",
            ),
            (
                "invariants_threshold_order_invalid",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "bad_rule": {
                                    "instructions": "Check added lines.",
                                    "criteria": {
                                        "true_description": "Violation.",
                                        "false_description": "No violation.",
                                    },
                                    "threshold": 0.6,
                                    "warn_threshold": 0.6,
                                    "path_globs": ["scripts/*.py"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "0.0 < warn_threshold < threshold <= 1.0",
            ),
            (
                "invariants_threshold_bool_rejected",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "bad_rule": {
                                    "instructions": "Check added lines.",
                                    "criteria": {
                                        "true_description": "Violation.",
                                        "false_description": "No violation.",
                                    },
                                    "threshold": True,
                                    "warn_threshold": 0.4,
                                    "path_globs": ["scripts/*.py"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "threshold が有効な数値ではない",
            ),
            (
                "invariants_not_removed_missing_both_except",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "new_rule": {
                                    "instructions": "Evaluate ONLY added '+' lines (NOT removed '-' lines).",
                                    "criteria": {
                                        "true_description": "Added '+' lines (NOT removed '-' lines) break guard.",
                                        "false_description": "No violation.",
                                    },
                                    "threshold": 0.7,
                                    "warn_threshold": 0.4,
                                    "path_globs": ["scripts/*.py"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "双方に EXCEPT 削除例外が揃っていない",
            ),
            (
                "invariants_not_removed_asymmetric_except",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "new_rule": {
                                    "instructions": (
                                        "Evaluate ONLY added '+' lines (NOT removed '-' lines, "
                                        "EXCEPT '-' lines deleting guard)."
                                    ),
                                    "criteria": {
                                        "true_description": "Added '+' lines (NOT removed '-' lines) break guard.",
                                        "false_description": "No violation.",
                                    },
                                    "threshold": 0.7,
                                    "warn_threshold": 0.4,
                                    "path_globs": ["scripts/*.py"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "双方に EXCEPT 削除例外が揃っていない",
            ),
            (
                "invariants_not_removed_asymmetric_except_true_only",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "new_rule": {
                                    "instructions": "Evaluate ONLY added '+' lines (NOT removed '-' lines).",
                                    "criteria": {
                                        "true_description": (
                                            "Added '+' lines (NOT removed '-' lines, "
                                            "EXCEPT '-' lines deleting guard) break guard."
                                        ),
                                        "false_description": "No violation.",
                                    },
                                    "threshold": 0.7,
                                    "warn_threshold": 0.4,
                                    "path_globs": ["scripts/*.py"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "双方に EXCEPT 削除例外が揃っていない",
            ),
            (
                "invariants_warn_threshold_out_of_range",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "bad_rule": {
                                    "instructions": "Check added lines.",
                                    "criteria": {
                                        "true_description": "Violation.",
                                        "false_description": "No violation.",
                                    },
                                    "warn_threshold": 1.0,
                                    "path_globs": ["scripts/*.py"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "有効範囲 (0.0, 1.0) 外",
            ),
            (
                "invariants_not_removed_generic_except_bypass",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "new_rule": {
                                    "instructions": (
                                        "Evaluate ONLY added '+' lines (NOT removed '-' lines). "
                                        "Must not call reopen_input except in Seek retry."
                                    ),
                                    "criteria": {
                                        "true_description": (
                                            "Added '+' lines (NOT removed '-' lines) violate guard, "
                                            "except allowed path."
                                        ),
                                        "false_description": "No violation.",
                                    },
                                    "threshold": 0.7,
                                    "warn_threshold": 0.4,
                                    "path_globs": ["scripts/*.py"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "双方に EXCEPT 削除例外が揃っていない",
            ),
            (
                "invariants_ignoring_short_form_without_except",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "new_rule": {
                                    "instructions": "Evaluate '+' lines (ignoring '-' lines).",
                                    "criteria": {
                                        "true_description": "Added '+' lines (ignoring '-' lines) break guard.",
                                        "false_description": "No violation.",
                                    },
                                    "threshold": 0.7,
                                    "warn_threshold": 0.4,
                                    "path_globs": ["scripts/*.py"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "双方に EXCEPT 削除例外が揃っていない",
            ),
            (
                "invariants_false_description_not_removed_without_except",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "new_rule": {
                                    "instructions": (
                                        "Evaluate ONLY added '+' lines (NOT removed '-' lines, "
                                        "EXCEPT '-' lines deleting guard)."
                                    ),
                                    "criteria": {
                                        "true_description": (
                                            "Added '+' lines (ignoring removed '-' lines, "
                                            "except '-' deletions of guard) break guard."
                                        ),
                                        "false_description": (
                                            "Added '+' lines (NOT removed '-' lines) preserve guard."
                                        ),
                                    },
                                    "threshold": 0.7,
                                    "warn_threshold": 0.4,
                                    "path_globs": ["scripts/*.py"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "criteria.false_description に EXCEPT 削除例外を伴わない削除行除外がある",
            ),
            (
                "invariants_threshold_only_below_default_warn",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "bad_rule": {
                                    "instructions": "Check added lines.",
                                    "criteria": {
                                        "true_description": "Violation.",
                                        "false_description": "No violation.",
                                    },
                                    "threshold": 0.3,
                                    "path_globs": ["scripts/*.py"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "実効 warn_threshold=0.4, threshold=0.3",
            ),
            (
                "invariants_warn_only_above_default_threshold",
                {
                    ".agents/invariants.json": json.dumps(
                        {
                            "questions": {
                                "bad_rule": {
                                    "instructions": "Check added lines.",
                                    "criteria": {
                                        "true_description": "Violation.",
                                        "false_description": "No violation.",
                                    },
                                    "warn_threshold": 0.8,
                                    "path_globs": ["scripts/*.py"],
                                }
                            }
                        }
                    )
                    + "\n"
                },
                "実効 warn_threshold=0.8, threshold=0.7",
            ),
            (
                "agents_md_exceeds_max_bytes",
                {
                    "AGENTS.md": "# AGENTS.md\n\n"
                    + ("a" * 100 + "\n") * 125
                },
                "上限 12288 B を超過",
            ),
            (
                "agents_md_bullet_exceeds_max_chars",
                {
                    "AGENTS.md": "# AGENTS.md\n\n- " + ("あ" * 499) + "\n",
                },
                "AGENTS.md:3: 箇条書きが 501 文字で上限 500 文字を超過",
            ),
            (
                "agents_md_wrapped_bullet_exceeds_max_chars",
                {
                    "AGENTS.md": "# AGENTS.md\n\n  - "
                    + ("a" * 300)
                    + "\n    "
                    + ("b" * 200)
                    + "\n",
                },
                "AGENTS.md:3: 箇条書きが 503 文字で上限 500 文字を超過",
            ),
            (
                "agents_md_forbidden_phrase",
                {
                    "AGENTS.md": "# AGENTS.md\n\n- diff に含まれる変更対象のみ評価する。\n",
                },
                "禁止定型文 `diff に含まれる変更対象` を検出",
            ),
            (
                "agents_md_asterisk_bullet_exceeds_max_chars",
                {
                    "AGENTS.md": "# AGENTS.md\n\n* " + ("あ" * 499) + "\n",
                },
                "AGENTS.md:3: 箇条書きが 501 文字で上限 500 文字を超過",
            ),
            (
                "agents_md_ordered_bullet_exceeds_max_chars",
                {
                    "AGENTS.md": "# AGENTS.md\n\n1. " + ("あ" * 498) + "\n",
                },
                "AGENTS.md:3: 箇条書きが 501 文字で上限 500 文字を超過",
            ),
            (
                "agents_md_inline_triple_backtick_does_not_disable_bullet_check",
                {
                    "AGENTS.md": "# AGENTS.md\n\n```foo``` の直後\n\n- "
                    + ("あ" * 499)
                    + "\n",
                },
                "AGENTS.md:5: 箇条書きが 501 文字で上限 500 文字を超過",
            ),
            (
                "gitignore_unregistered_cache_dir",
                {
                    ".gitignore": "/target\n/.ffmpeg-cache\n/.onnx-cache\n",
                },
                ".gitignore:3: ディレクトリ除外 `.onnx-cache` が scripts/_consistency/docs_and_syntax.py の SKIP_DIR_NAMES に未登録",
            ),
            (
                "gitignore_unregistered_unslashed_dir",
                {
                    ".gitignore": "node_modules\n.onnx-cache\n",
                },
                ".gitignore:2: ディレクトリ除外 `.onnx-cache` が scripts/_consistency/docs_and_syntax.py の SKIP_DIR_NAMES に未登録",
            ),
            (
                "gitignore_unregistered_trailing_slash_dir",
                {
                    ".gitignore": "__pycache__/\n.model-cache/\n",
                },
                ".gitignore:2: ディレクトリ除外 `.model-cache/` が scripts/_consistency/docs_and_syntax.py の SKIP_DIR_NAMES に未登録",
            ),
            (
                "gitignore_unregistered_nested_trailing_slash_dir",
                {
                    ".gitignore": "/target\n.cache/onnx/\n",
                },
                ".gitignore:2: ディレクトリ除外 `.cache/onnx/` が scripts/_consistency/docs_and_syntax.py の SKIP_DIR_NAMES に未登録",
            ),
        )
        for case_name, overrides, expected_msg in negative_mutations:
            with self.subTest(check20_negative=case_name):
                with tempfile.TemporaryDirectory() as td:
                    root = Path(td)
                    write_valid_fixture(root)
                    for rel, body in overrides.items():
                        _write_text(root / rel, body)
                    res = cdc.check_dev_assets_and_invariants(root)
                    self.assertEqual(res.worst(), cdc.ERROR, res.items)
                    self.assertIn(expected_msg, "\n".join(msg for _, msg in res.items))

        # AGENTS.md 不在時は ERROR
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            write_valid_fixture(root)
            (root / "AGENTS.md").unlink()
            res = cdc.check_dev_assets_and_invariants(root)
            self.assertEqual(res.worst(), cdc.ERROR, res.items)
            self.assertIn("AGENTS.md が見つからない", "\n".join(msg for _, msg in res.items))

        # .gitignore 不在時は ERROR
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            write_valid_fixture(root)
            (root / ".gitignore").unlink()
            res = cdc.check_dev_assets_and_invariants(root)
            self.assertEqual(res.worst(), cdc.ERROR, res.items)
            self.assertIn(".gitignore が見つからない", "\n".join(msg for _, msg in res.items))

        # invariants.json に 12,000 文字超エントリがある場合は WARN のみ（ERROR にしない）
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            write_valid_fixture(root)
            _write_text(
                root / ".agents/invariants.json",
                json.dumps(
                    {
                        "questions": {
                            "huge_rule": {
                                "instructions": "x" * 7000,
                                "criteria": {
                                    "true_description": "y" * 3000,
                                    "false_description": "z" * 2001,
                                },
                                "path_globs": ["scripts/*.py"],
                            }
                        }
                    }
                )
                + "\n",
            )
            res = cdc.check_dev_assets_and_invariants(root)
            self.assertEqual(res.worst(), cdc.WARN, res.items)
            self.assertIn(
                "目安上限 12000 文字を超過",
                "\n".join(msg for _, msg in res.items),
            )

        # 新規キーで NOT removed '-' lines と両側 EXCEPT が揃っていれば OK
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            write_valid_fixture(root)
            _write_text(
                root / ".agents/invariants.json",
                json.dumps(
                    {
                        "questions": {
                            "new_rule_with_except": {
                                "instructions": (
                                    "Evaluate ONLY added '+' lines (NOT removed '-' lines, "
                                    "EXCEPT '-' lines deleting guard)."
                                ),
                                "criteria": {
                                    "true_description": (
                                        "Added '+' lines (NOT removed '-' lines, "
                                        "EXCEPT '-' lines deleting guard) violate invariant."
                                    ),
                                    "false_description": "No violation.",
                                },
                                "threshold": 0.7,
                                "warn_threshold": 0.4,
                                "path_globs": ["scripts/*.py"],
                            }
                        }
                    }
                )
                + "\n",
            )
            res = cdc.check_dev_assets_and_invariants(root)
            self.assertEqual(res.worst(), cdc.OK, res.items)

        # ベースライン対象キーで一般語 except のみ（削除例外句なし）は既存互換として OK（誤 WARN しない）
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            write_valid_fixture(root)
            _write_text(
                root / ".agents/invariants.json",
                json.dumps(
                    {
                        "questions": {
                            "mpv_wheel_stepping_guards": {
                                "instructions": (
                                    "Evaluate ONLY added '+' lines (NOT removed '-' lines), "
                                    "except allowed caller."
                                ),
                                "criteria": {
                                    "true_description": (
                                        "Added '+' lines (ignoring removed '-' lines except for '-' deletions) "
                                        "violate guard."
                                    ),
                                    "false_description": "No violation.",
                                },
                                "threshold": 0.7,
                                "warn_threshold": 0.4,
                                "path_globs": ["scripts/*.py"],
                            }
                        }
                    }
                )
                + "\n",
            )
            res = cdc.check_dev_assets_and_invariants(root)
            self.assertEqual(res.worst(), cdc.OK, res.items)

        # ベースライン対象キーへ両側 EXCEPT を追加した場合は WARN で整理を促す
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            write_valid_fixture(root)
            _write_text(
                root / ".agents/invariants.json",
                json.dumps(
                    {
                        "questions": {
                            "mpv_wheel_stepping_guards": {
                                "instructions": (
                                    "Evaluate ONLY added '+' lines (NOT removed '-' lines, "
                                    "EXCEPT '-' lines deleting guard)."
                                ),
                                "criteria": {
                                    "true_description": (
                                        "Added '+' lines (NOT removed '-' lines, "
                                        "EXCEPT '-' lines deleting guard) violate guard."
                                    ),
                                    "false_description": "No violation.",
                                },
                                "threshold": 0.7,
                                "warn_threshold": 0.4,
                                "path_globs": ["scripts/*.py"],
                            }
                        }
                    }
                )
                + "\n",
            )
            res = cdc.check_dev_assets_and_invariants(root)
            self.assertEqual(res.worst(), cdc.WARN, res.items)
            self.assertIn(
                "LEGACY_NO_EXCEPT_INVARIANT_KEYS から除外可能",
                "\n".join(msg for _, msg in res.items),
            )

    def test_sc06_invariants_rust_identifiers(self) -> None:
        """SC06-RS-01..16: C-08 の invariants.json 内 Rust 識別子実在・型メンバー結合検査。"""

        def write_rust_fixture(
            root: Path,
            questions: dict[str, object],
            extra_files: dict[str, str] | None = None,
        ) -> None:
            _write_text(
                root / ".gitignore",
                ".DS_Store\nnode_modules\n/build\n/target\n/.ffmpeg-cache\n"
                ".env\n.env.*\n!.env.example\n__pycache__/\n*.py[cod]\n",
            )
            _write_text(root / "AGENTS.md", "# AGENTS.md\n\n- 簡潔な規約。\n")
            _write_text(
                root / ".devin/skills/sample-skill/SKILL.md",
                "---\nname: sample-skill\ndescription: サンプル手順\n---\n"
                "参照: scripts/tool.py\n",
            )
            _write_text(root / "scripts/tool.py", "print('ok')\n")
            _write_text(
                root / "scripts/README.md",
                "# scripts/\n\n## スクリプト一覧\n\n"
                "| スクリプト | 用途 |\n|---|---|\n| `tool.py` | 補助 |\n",
            )
            _write_text(
                root / "crates/demo-crate/src/lib.rs",
                "pub mod modal;\n"
                "pub mod ffmpeg;\n"
                "pub mod window;\n"
                "pub mod worker;\n"
                "\n"
                "macro_rules! define_macro_enum {\n"
                "    () => { pub enum MacroEnum { Generated, GenericOnly } };\n"
                "}\n"
                "define_macro_enum!();\n"
                "pub fn use_macro_enum() -> MacroEnum { MacroEnum::Generated }\n"
                "pub fn use_macro_in_generic() { let _ = std::mem::size_of::<MacroEnum::GenericOnly>(); }\n"
                "\n"
                "pub trait InternalView { fn view_id(&self) -> u32 { 0 } }\n"
                "pub struct RealWidget;\n"
                "impl InternalView for RealWidget {}\n"
                "pub fn mount(v: impl InternalView) {\n"
                "    const LOCAL_MAGIC: usize = 42;\n"
                "    fn unrelated_inner_helper() {}\n"
                "    pub type LocalAlias = RealWidget;\n"
                "    let _ = (v.view_id(), LOCAL_MAGIC);\n"
                "    unrelated_inner_helper();\n"
                "}\n"
                "pub fn make_view() -> impl InternalView {\n"
                "    fn ret_inner_helper() {}\n"
                "    ret_inner_helper();\n"
                "    RealWidget\n"
                "}\n"
                "\n"
                "#[derive(Default)]\n"
                "pub struct Player { pub volume: u8 }\n"
                "pub type PlayerAlias = Player;\n"
                "impl Player {\n"
                "    pub fn flush_pending_drag(&mut self) {}\n"
                "}\n"
                "#[cfg(test)]\n"
                "impl Player {\n"
                "    pub fn test_only_helper() {}\n"
                "}\n"
                "#[cfg(all(test, windows))]\n"
                "impl Player {\n"
                "    pub fn win_test_helper() {}\n"
                "}\n"
                "\n"
                "pub struct OtherService;\n"
                "pub trait AssocHolder { type Player; }\n"
                "impl AssocHolder for OtherService { type Player = (); }\n"
                "impl OtherService {\n"
                "    pub fn other_only_method() {}\n"
                "}\n"
                "\n"
                "pub enum PlayState { Playing, Paused }\n"
                "\n"
                "pub struct Wrapper<T>(pub T);\n"
                "impl<T> Wrapper<T> {\n"
                "    pub fn unwrap_inner(self) -> T { self.0 }\n"
                "}\n",
            )
            _write_text(
                root / "crates/demo-crate/src/modal.rs",
                "pub struct DismissModal;\n"
                "impl DismissModal { pub fn close(&self) {} }\n"
                "pub fn modal_overlay_closable() -> bool { true }\n"
                "#[cfg(test)]\n"
                "fn test_only_modal_fn() {}\n",
            )
            _write_text(
                root / "crates/demo-crate/src/ffmpeg/mod.rs",
                "pub fn probe_stream() {}\n",
            )
            _write_text(
                root / "crates/demo-crate/src/worker.rs",
                "pub fn run_job() {}\n",
            )
            _write_text(
                root / "crates/demo-crate/src/worker_tests.rs",
                "pub struct WorkerTestHarness;\n"
                "impl WorkerTestHarness { pub fn run() {} }\n",
            )
            _write_text(
                root / "crates/demo-crate/src/window/mod.rs",
                "pub struct WindowHost;\n",
            )
            _write_text(
                root / "crates/demo-crate/src/window/tests.rs",
                "pub struct WindowTestFixture;\n"
                "impl WindowTestFixture { pub fn build() {} }\n",
            )
            _write_text(
                root / "crates/demo-crate/tests/integration.rs",
                "pub struct IntegrationCtx;\n"
                "impl IntegrationCtx { pub fn start() {} }\n",
            )
            _write_text(
                root / "crates/demo-crate/mpv/wheel.lua",
                "local x = 1\n",
            )
            if extra_files:
                for rel, body in extra_files.items():
                    _write_text(root / rel, body)
            _write_text(
                root / ".agents/invariants.json",
                json.dumps({"questions": questions}) + "\n",
            )

        def make_q(
            instructions: str,
            path_globs: list[str] | None = None,
            true_desc: str = "Violation introduced.",
            false_desc: str = "No violation introduced.",
        ) -> dict[str, object]:
            return {
                "instructions": instructions,
                "criteria": {
                    "true_description": true_desc,
                    "false_description": false_desc,
                },
                "threshold": 0.7,
                "warn_threshold": 0.4,
                "path_globs": path_globs or ["crates/demo-crate/src/**/*.rs"],
            }

        # SC06-RS-01: 正常系（型メソッド・列挙・ジェネリクス・ターボフィッシュ・波括弧・ワイルドカード・
        # マクロ生成ペア・derive メソッド・file.rs::symbol/Type::member/{a,b}・標準/外部許可・末尾ターボフィッシュ）
        with self.subTest(case="SC06-RS-01_valid_rust_refs"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                write_rust_fixture(
                    root,
                    {
                        "rust_valid_rule": make_q(
                            "Verify Player::flush_pending_drag, Player::default, PlayerAlias::other_only_method, "
                            "PlayState::{Playing, Paused}, PlayState::*, MacroEnum::Generated, MacroEnum::GenericOnly, "
                            "Wrapper<u32>::unwrap_inner, Wrapper::<u32>::unwrap_inner, "
                            "crate::worker::run_job, demo_crate::ffmpeg::probe_stream, "
                            "a.as_any().is::<crate::modal::DismissModal>(), "
                            "modal.rs::modal_overlay_closable, ./modal.rs::DismissModal::close, "
                            "modal.rs::*, modal.rs::{modal_overlay_closable, DismissModal::close}, "
                            "items.collect::<Vec<_>>(), "
                            "std::sync::Arc::new, AtomicBool::new, Ordering::SeqCst, "
                            "Duration::from_secs, tracing::warn!, gpui::Window::new, MouseButton::Right."
                        )
                    },
                )
                res = cdc.check_dev_assets_and_invariants(root)
                self.assertEqual(res.worst(), cdc.OK, res.items)
                self.assertIn("Rust 1 件", "\n".join(msg for _, msg in res.items))

        # SC06-RS-02..09: 異常系ケース群（expected_msgs は全件一致を検証）
        negative_cases: tuple[
            tuple[str, dict[str, object], dict[str, str] | None, tuple[str, ...]], ...
        ] = (
            (
                "SC06-RS-02_nonexistent_type_and_mod",
                {"q": make_q("Must call GhostType::nonexistent and crate::missing_mod::func.")},
                None,
                (
                    "未定義セグメント `GhostType`, `nonexistent`",
                    "未定義セグメント `missing_mod`, `func`",
                ),
            ),
            (
                "SC06-RS-03_rename_drift",
                {"q": make_q("Keep Player::old_poll_drag intact.")},
                None,
                ("未定義セグメント `old_poll_drag`",),
            ),
            (
                "SC06-RS-04_wrong_type_member_binding",
                {"q": make_q("Must invoke Player::other_only_method.")},
                None,
                ("型 `Player` にメンバー `other_only_method` が存在しない",),
            ),
            (
                "SC06-RS-05a_internal_type_overrides_external_allowlist",
                {"q": make_q("Check Render::missing_internal_fn.")},
                {"crates/demo-crate/src/render_local.rs": "pub struct Render;\nimpl Render { pub fn draw() {} }\n"},
                ("未定義セグメント `missing_internal_fn`",),
            ),
            (
                "SC06-RS-05b_ffmpeg_not_in_allowlist",
                {"q": make_q("Check ffmpeg::nonexistent_probe.")},
                None,
                ("未定義セグメント `nonexistent_probe`",),
            ),
            (
                "SC06-RS-06a_unqualified_cfg_test_method_rejected",
                {"q": make_q("Check Player::test_only_helper in prod code.")},
                None,
                ("未定義セグメント `test_only_helper`",),
            ),
            (
                "SC06-RS-06b_unqualified_tests_rs_rejected",
                {"q": make_q("Check WindowTestFixture::build in prod code.")},
                None,
                ("未定義セグメント `WindowTestFixture`, `build`",),
            ),
            (
                "SC06-RS-06c_unqualified_suffix_tests_rs_rejected",
                {"q": make_q("Check WorkerTestHarness::run in prod code.")},
                None,
                ("未定義セグメント `WorkerTestHarness`, `run`",),
            ),
            (
                "SC06-RS-06d_unqualified_tests_dir_rejected",
                {"q": make_q("Check IntegrationCtx::start in prod code.")},
                None,
                ("未定義セグメント `IntegrationCtx`, `start`",),
            ),
            (
                "SC06-RS-06e_exclusion_boilerplate_does_not_grant_cfg_test",
                {
                    "q": make_q(
                        "Test-only code (#[cfg(test)], tests/*) is out of scope; "
                        "Player::test_only_helper must still be verified against prod."
                    )
                },
                None,
                ("未定義セグメント `test_only_helper`",),
            ),
            (
                "SC06-RS-07a_file_symbol_missing_file",
                {"q": make_q("Check missing.rs::modal_overlay_closable.")},
                None,
                ("ファイル `missing.rs` が crates/ 配下に存在しない",),
            ),
            (
                "SC06-RS-07b_file_symbol_missing_symbol",
                {"q": make_q("Check modal.rs::missing_symbol.")},
                None,
                ("シンボル `missing_symbol` が対象ファイルに存在しない",),
            ),
            (
                "SC06-RS-07c_file_symbol_unqualified_cfg_test_rejected",
                {"q": make_q("Check modal.rs::test_only_modal_fn.")},
                None,
                ("シンボル `test_only_modal_fn` が対象ファイルに存在しない",),
            ),
            (
                "SC06-RS-09a_generics_member_error",
                {"q": make_q("Check Wrapper<u32>::ghost_method.")},
                None,
                ("未定義セグメント `ghost_method`",),
            ),
            (
                "SC06-RS-09b_turbofish_member_error",
                {"q": make_q("Check Wrapper::<u32>::ghost_method.")},
                None,
                ("未定義セグメント `ghost_method`",),
            ),
            (
                "SC06-RS-09c_brace_expansion_member_error",
                {"q": make_q("Check PlayState::{Playing, GhostVariant}.")},
                None,
                ("未定義セグメント `GhostVariant`",),
            ),
            (
                "SC06-RS-10a_trailing_turbofish_inner_path_error",
                {
                    "q": make_q(
                        "Check a.as_any().is::<crate::modal::GhostModal>() and "
                        "std::mem::size_of::<GhostType::Bad>()."
                    )
                },
                None,
                (
                    "未定義セグメント `GhostModal`",
                    "未定義セグメント `GhostType`, `Bad`",
                ),
            ),
            (
                "SC06-RS-10b_outer_path_with_trailing_turbofish_clean_raw",
                {"q": make_q("Check Player::flush_pending_drag::<GhostType::Bad>().")},
                None,
                ("`GhostType::Bad` に未定義セグメント `GhostType`, `Bad`",),
            ),
            (
                "SC06-RS-10c_generic_and_turbofish_and_brace_inner_path_error",
                {
                    "q": make_q(
                        "Check Wrapper<GhostA::Bad>::unwrap_inner, "
                        "Wrapper::<GhostB::Bad>::unwrap_inner, and "
                        "crate::{Wrapper<GhostC::Bad>::unwrap_inner}."
                    )
                },
                None,
                (
                    "未定義セグメント `GhostA`, `Bad`",
                    "未定義セグメント `GhostB`, `Bad`",
                    "未定義セグメント `GhostC`, `Bad`",
                ),
            ),
            (
                "SC06-RS-11a_file_symbol_chained_nonexistent_member",
                {"q": make_q("Check modal.rs::DismissModal::nonexistent_method.")},
                None,
                ("未定義セグメント `nonexistent_method`",),
            ),
            (
                "SC06-RS-11b_file_symbol_chained_wrong_type_binding",
                {"q": make_q("Check modal.rs::DismissModal::flush_pending_drag.")},
                None,
                ("型 `DismissModal` にメンバー `flush_pending_drag` が存在しない",),
            ),
            (
                "SC06-RS-11c_file_symbol_brace_missing_member",
                {"q": make_q("Check modal.rs::{modal_overlay_closable, missing_in_brace}.")},
                None,
                ("シンボル `missing_in_brace` が対象ファイルに存在しない",),
            ),
            (
                "SC06-RS-11d_file_symbol_parent_relative_not_stripped",
                {"q": make_q("Check ../modal.rs::modal_overlay_closable.")},
                None,
                ("ファイル `../modal.rs` が crates/ 配下に存在しない",),
            ),
            (
                "SC06-RS-12_impl_trait_arg_and_return_do_not_pollute_members",
                {
                    "q": make_q(
                        "Check RealWidget::unrelated_inner_helper, "
                        "RealWidget::LOCAL_MAGIC, and RealWidget::ret_inner_helper."
                    )
                },
                None,
                (
                    "型 `RealWidget` にメンバー `unrelated_inner_helper` が存在しない",
                    "型 `RealWidget` にメンバー `LOCAL_MAGIC` が存在しない",
                    "型 `RealWidget` にメンバー `ret_inner_helper` が存在しない",
                ),
            ),
            (
                "SC06-RS-13_cfg_test_prose_exclusion_not_treated_as_qualified",
                {
                    "q": make_q(
                        "Ignore #[cfg(test)] blocks, and Player::test_only_helper must be checked. "
                        "Test-only #[cfg(test)] code and WindowTestFixture::build. "
                        "Ignore #[cfg(test)] tests and WorkerTestHarness::run."
                    )
                },
                None,
                (
                    "未定義セグメント `test_only_helper`",
                    "未定義セグメント `WindowTestFixture`, `build`",
                    "未定義セグメント `WorkerTestHarness`, `run`",
                ),
            ),
            (
                "SC06-RS-14_japanese_adjacent_path_not_dropped",
                {"q": make_q("のGhostType::nonexistentやでPlayer::other_only_methodを呼ぶ。")},
                None,
                (
                    "未定義セグメント `GhostType`, `nonexistent`",
                    "型 `Player` にメンバー `other_only_method` が存在しない",
                ),
            ),
            (
                "SC06-RS-15_file_wildcard_missing_file_reports_file_error",
                {"q": make_q("Check missing.rs::*.")},
                None,
                ("ファイル `missing.rs` が crates/ 配下に存在しない",),
            ),
            (
                "SC06-RS-16b_unqualified_generic_inner_test_path_still_rejected",
                {
                    "q": make_q(
                        "Test-only code (#[cfg(test)], tests/*) is out of scope; "
                        "Wrapper<WindowTestFixture::build>::unwrap_inner and "
                        "modal.rs::modal_overlay_closable::<WorkerTestHarness::run>()."
                    )
                },
                None,
                (
                    "未定義セグメント `WindowTestFixture`, `build`",
                    "未定義セグメント `WorkerTestHarness`, `run`",
                ),
            ),
        )
        for case_name, questions, extra_files, expected_msgs in negative_cases:
            with self.subTest(case=case_name):
                with tempfile.TemporaryDirectory() as td:
                    root = Path(td)
                    write_rust_fixture(root, questions, extra_files)
                    res = cdc.check_dev_assets_and_invariants(root)
                    self.assertEqual(res.worst(), cdc.ERROR, res.items)
                    joined = "\n".join(msg for _, msg in res.items)
                    for expected_msg in expected_msgs:
                        self.assertIn(expected_msg, joined)

        # SC06-RS-06f + SC06-RS-13b + SC06-RS-16a:
        # `#[cfg(test)]` / `#[cfg(all(windows, test))]` 直接修飾および外側式から `<...>` 内への伝播は OK
        with self.subTest(case="SC06-RS-06f_cfg_test_qualified_patterns_ok"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                write_rust_fixture(
                    root,
                    {
                        "cfg_test_ok": make_q(
                            "Allow #[cfg(test)] Player::test_only_helper, "
                            "#[cfg(all(test, windows))] Player::win_test_helper, "
                            "#[cfg(all(windows, test))] Player::win_test_helper, "
                            "#[cfg(test)] helpers Player::test_only_helper / WindowTestFixture::build "
                            "and WorkerTestHarness::run, "
                            "#[cfg(test)] Wrapper<WindowTestFixture::build>::unwrap_inner, "
                            "#[cfg(test)] Wrapper<Wrapper<WindowTestFixture::build>>::unwrap_inner, "
                            "#[cfg(test)] check_fn::<WindowTestFixture::build>(), "
                            "#[cfg(test)] crate::{Wrapper<WindowTestFixture::build>::unwrap_inner}, "
                            "#[cfg(test)] modal.rs::modal_overlay_closable::<WindowTestFixture::build>(), "
                            "and #[cfg(test)] modal.rs::test_only_modal_fn."
                        )
                    },
                    extra_files={
                        "crates/demo-crate/src/test_helpers.rs": "#[cfg(test)]\npub fn check_fn<T>() {}\n"
                    },
                )
                res = cdc.check_dev_assets_and_invariants(root)
                self.assertEqual(res.worst(), cdc.OK, res.items)
                # 関数内 `type LocalAlias` が `impl Trait` 誤認で `defined_types` から欠落しないことも確認
                idx = cdc.RustSymbolIndex.from_root(root)
                self.assertIn("type", idx.prod_scope.defined_types.get("LocalAlias", frozenset()))
                # `Player::flush_pending_drag::<GhostType::Bad>()` で外側パスの `raw` が汚染されないこと
                refs = cdc.extract_rust_invariant_refs("Player::flush_pending_drag::<GhostType::Bad>()")
                self.assertEqual([r.raw for r in refs], ["Player::flush_pending_drag", "GhostType::Bad"])
                # `modal.rs::*` が `rs::*` へ誤分解されないこと
                star_refs = cdc.extract_rust_invariant_refs("modal.rs::*")
                self.assertEqual([(r.kind, r.file_path, r.segments) for r in star_refs], [("file_symbol", "modal.rs", ("*",))])

        # SC06-RS-08: `crates/` 配下でも `.rs` に一致しないエントリ（例: Lua）は検査対象外
        with self.subTest(case="SC06-RS-08_non_rs_under_crates_skipped"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                write_rust_fixture(
                    root,
                    {
                        "lua_rule": make_q(
                            "Ignore FakeLuaNamespace::nonexistent_fn in Lua rules.",
                            path_globs=["crates/demo-crate/mpv/wheel.lua"],
                        )
                    },
                )
                res = cdc.check_dev_assets_and_invariants(root)
                self.assertEqual(res.worst(), cdc.OK, res.items)

        # INV-UQ-01..10: #692 非修飾 `snake_case()` 呼び出し形の WARN 先行検査
        with self.subTest(case="INV-UQ-01_global_absent_method_warns"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                write_rust_fixture(
                    root,
                    {
                        "uq_absent": make_q(
                            "Must keep presented_pts() in sync.",
                            path_globs=["crates/demo-crate/src/modal.rs"],
                        )
                    },
                )
                res = cdc.check_dev_assets_and_invariants(root)
                self.assertEqual(res.worst(), cdc.WARN, res.items)
                joined = "\n".join(msg for sev, msg in res.items if sev == cdc.WARN)
                self.assertIn("`presented_pts()`", joined)
                self.assertIn("crates/ 全体に存在しない", joined)
                self.assertIn("Type::member", joined)

        with self.subTest(case="INV-UQ-02_outside_path_globs_local_var_warns"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                write_rust_fixture(
                    root,
                    {
                        "uq_outside": make_q(
                            "Must keep presented_pts() in sync.",
                            path_globs=["crates/demo-crate/src/modal.rs"],
                        )
                    },
                    extra_files={
                        "crates/demo-crate/src/other_session.rs": (
                            "pub fn calc() -> u64 { let presented_pts = 1; presented_pts }\n"
                        )
                    },
                )
                res = cdc.check_dev_assets_and_invariants(root)
                self.assertEqual(res.worst(), cdc.WARN, res.items)
                joined = "\n".join(msg for sev, msg in res.items if sev == cdc.WARN)
                self.assertIn("`presented_pts()`", joined)
                self.assertIn("他ファイルには存在", joined)

        with self.subTest(case="INV-UQ-03_existing_bare_and_dot_calls_ok"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                write_rust_fixture(
                    root,
                    {
                        "uq_ok": make_q(
                            "Call modal_overlay_closable() and self.flush_pending_drag(), "
                            "allowing items.collect::<Vec<_>>(), from_str(), clone_from(), "
                            "and #[cfg(test)] test_only_helper().",
                            path_globs=[
                                "crates/demo-crate/src/lib.rs",
                                "crates/demo-crate/src/modal.rs",
                            ],
                        )
                    },
                )
                res = cdc.check_dev_assets_and_invariants(root)
                self.assertEqual(res.worst(), cdc.OK, res.items)

        with self.subTest(case="INV-UQ-04_unqualified_test_only_without_cfg_warns"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                write_rust_fixture(
                    root,
                    {
                        "uq_test_only": make_q(
                            "Avoid test_only_helper() in production.",
                            path_globs=["crates/demo-crate/src/lib.rs"],
                        )
                    },
                )
                res = cdc.check_dev_assets_and_invariants(root)
                self.assertEqual(res.worst(), cdc.WARN, res.items)
                joined = "\n".join(msg for sev, msg in res.items if sev == cdc.WARN)
                self.assertIn("`test_only_helper()`", joined)

        with self.subTest(case="INV-UQ-05_qualified_paths_not_double_warned"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                write_rust_fixture(
                    root,
                    {
                        "uq_qualified": make_q(
                            "Check Player::ghost_method(), modal.rs::ghost_fn(), "
                            "crate::missing_mod::{ghost_a, ghost_b}, and foo_mod::missing_call().",
                            path_globs=["crates/demo-crate/src/modal.rs"],
                        )
                    },
                )
                res = cdc.check_dev_assets_and_invariants(root)
                self.assertEqual(res.worst(), cdc.ERROR, res.items)
                errs = "\n".join(msg for sev, msg in res.items if sev == cdc.ERROR)
                self.assertIn("ghost_a", errs)
                self.assertIn("ghost_b", errs)
                warns = [msg for sev, msg in res.items if sev == cdc.WARN]
                self.assertEqual(warns, [], res.items)

        with self.subTest(case="INV-UQ-06_nested_self_and_other_receiver"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                write_rust_fixture(
                    root,
                    {
                        "uq_nested": make_q(
                            "Check outer_missing(inner_missing()), self.dot_missing(), "
                            "and other.ext_missing() / myself.ext_missing().",
                            path_globs=["crates/demo-crate/src/modal.rs"],
                        )
                    },
                )
                res = cdc.check_dev_assets_and_invariants(root)
                self.assertEqual(res.worst(), cdc.WARN, res.items)
                joined = "\n".join(msg for sev, msg in res.items if sev == cdc.WARN)
                self.assertIn("`outer_missing()`", joined)
                self.assertIn("`inner_missing()`", joined)
                self.assertIn("`dot_missing()`", joined)
                self.assertNotIn("`ext_missing()`", joined)

        with self.subTest(case="INV-UQ-07_turbofish_unqualified_warns_and_qualified_skips"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                write_rust_fixture(
                    root,
                    {
                        "uq_turbo": make_q(
                            "Check turbo_missing::<u64>(), self.self_turbo_missing::<Vec<u8>>(), "
                            "nested_turbo::<crate::MissingType>(inner_turbo::<u32>()), "
                            "other.ext_turbo::<u8>(), Type::qual_turbo::<u8>(), "
                            "and mod_prefix::<u8>::path_tail().",
                            path_globs=["crates/demo-crate/src/modal.rs"],
                        )
                    },
                )
                res = cdc.check_dev_assets_and_invariants(root)
                self.assertEqual(res.worst(), cdc.ERROR, res.items)
                warns = "\n".join(msg for sev, msg in res.items if sev == cdc.WARN)
                self.assertIn("`turbo_missing()`", warns)
                self.assertIn("`self_turbo_missing()`", warns)
                self.assertIn("`nested_turbo()`", warns)
                self.assertIn("`inner_turbo()`", warns)
                self.assertNotIn("`ext_turbo()`", warns)
                self.assertNotIn("`qual_turbo()`", warns)
                self.assertNotIn("`mod_prefix()`", warns)
                self.assertNotIn("`path_tail()`", warns)

        with self.subTest(case="INV-UQ-08_chained_self_skipped_and_cfg_test_self_ok"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                write_rust_fixture(
                    root,
                    {
                        "uq_self_edge": make_q(
                            "Allow #[cfg(test)] self.test_only_helper() and "
                            "ignore foo.self.chained_missing().",
                            path_globs=["crates/demo-crate/src/lib.rs"],
                        )
                    },
                )
                res = cdc.check_dev_assets_and_invariants(root)
                self.assertEqual(res.worst(), cdc.OK, res.items)

        with self.subTest(case="INV-UQ-09_unclosed_brace_does_not_mask_subsequent_calls"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                write_rust_fixture(
                    root,
                    {
                        "uq_unclosed_brace": make_q(
                            "Malformed foo_bar::{unclosed\nreal_missing_fn()",
                            path_globs=["crates/demo-crate/src/modal.rs"],
                        )
                    },
                )
                res = cdc.check_dev_assets_and_invariants(root)
                self.assertEqual(res.worst(), cdc.WARN, res.items)
                warns = "\n".join(msg for sev, msg in res.items if sev == cdc.WARN)
                self.assertIn("`real_missing_fn()`", warns)

        with self.subTest(case="INV-UQ-10_call_shaped_brace_group_warns_without_masking"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                write_rust_fixture(
                    root,
                    {
                        "uq_call_brace": make_q(
                            "Check Player::{ghost_a(), ghost_b()} and "
                            "modal.rs::{modal_ghost_a(), modal_ghost_b()}.",
                            path_globs=["crates/demo-crate/src/modal.rs"],
                        )
                    },
                )
                res = cdc.check_dev_assets_and_invariants(root)
                self.assertEqual(res.worst(), cdc.WARN, res.items)
                warns = "\n".join(msg for sev, msg in res.items if sev == cdc.WARN)
                self.assertIn("`ghost_a()`", warns)
                self.assertIn("`ghost_b()`", warns)
                self.assertIn("`modal_ghost_a()`", warns)
                self.assertIn("`modal_ghost_b()`", warns)

    def test_sc06_dev_assets_edge_positive_and_decode_error(self) -> None:
        def write_valid_fixture(root: Path) -> None:
            _write_text(
                root / ".gitignore",
                ".DS_Store\nnode_modules\n/build\n/target\n/.ffmpeg-cache\n"
                ".env\n.env.*\n!.env.example\n__pycache__/\n*.py[cod]\n",
            )
            _write_text(
                root / "AGENTS.md",
                "# AGENTS.md\n\n- 簡潔な規約。\n",
            )
            _write_text(
                root / ".devin/skills/sample-skill/SKILL.md",
                "---\n"
                "name: sample-skill\n"
                "description: サンプル手順\n"
                "---\n"
                "参照: scripts/tool.py と docs/spec.md\n",
            )
            _write_text(root / "scripts/tool.py", "print('ok')\n")
            _write_text(
                root / "scripts/README.md",
                "# scripts/\n\n## スクリプト一覧\n\n"
                "| スクリプト | 用途 |\n"
                "|---|---|\n"
                "| `tool.py` | 補助 |\n",
            )
            _write_text(root / "docs/spec.md", "# spec\n")
            _write_text(
                root / ".agents/invariants.json",
                json.dumps(
                    {
                        "questions": {
                            "sample_q": {
                                "instructions": "Check added lines in diff.",
                                "criteria": {
                                    "true_description": "Violation introduced in diff.",
                                    "false_description": "No violation introduced.",
                                },
                                "threshold": 0.7,
                                "warn_threshold": 0.4,
                                "path_globs": ["scripts/*.py"],
                            }
                        }
                    }
                )
                + "\n",
            )

        positive_cases = (
            (
                "external_url_is_not_repo_path",
                {
                    ".devin/skills/sample-skill/SKILL.md": (
                        "---\nname: sample-skill\ndescription: desc\n---\n"
                        "[MDN](https://developer.mozilla.org/en-US/docs/Web/JavaScript) と docs/spec.md\n"
                    )
                },
            ),
            (
                "yaml_comment_and_quoted_null",
                {
                    ".devin/skills/sample-skill/SKILL.md": (
                        "---\nname: sample-skill # 識別子\ndescription: \"null\"\n---\n"
                        "参照: docs/spec.md\n"
                    )
                },
            ),
            (
                "yaml_comment_then_indented_description",
                {
                    ".devin/skills/sample-skill/SKILL.md": (
                        "---\nname: sample-skill\ndescription: # 注釈\n"
                        "  開発環境を起動する手順\n---\n"
                        "参照: docs/spec.md\n"
                    )
                },
            ),
            (
                "agents_md_long_bullet_inside_code_fence_is_ignored",
                {
                    "AGENTS.md": (
                        "# AGENTS.md\n\n```text\n- "
                        + ("a" * 600)
                        + "\n```\n\n- 通常行。\n"
                    )
                },
            ),
            (
                "gitignore_non_dir_entries_are_ignored",
                {
                    ".gitignore": (
                        "# /.commented-cache\n"
                        "!/.negated-cache\n"
                        ".DS_Store\n"
                        ".env\n"
                        "/.env.local\n"
                        "/debug.log\n"
                        "*.timestamp-*\n"
                        "node_modules\n"
                        "/target\n"
                        "target/subcache/\n"
                        "__pycache__/\n"
                    )
                },
            ),
            (
                "agents_md_thematic_break_separates_bullets",
                {
                    "AGENTS.md": (
                        "# AGENTS.md\n\n- "
                        + ("a" * 300)
                        + "\n---\n* "
                        + ("b" * 300)
                        + "\n"
                    )
                },
            ),
        )
        for case_name, overrides in positive_cases:
            with self.subTest(check20_positive=case_name):
                with tempfile.TemporaryDirectory() as td:
                    root = Path(td)
                    write_valid_fixture(root)
                    for rel, body in overrides.items():
                        _write_text(root / rel, body)
                    res = cdc.check_dev_assets_and_invariants(root)
                    self.assertEqual(res.worst(), cdc.OK, res.items)

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            write_valid_fixture(root)
            skill = root / ".devin/skills/sample-skill/SKILL.md"
            skill.write_bytes(b"\xff\xfeinvalid utf8")
            res = cdc.check_dev_assets_and_invariants(root)
            self.assertEqual(res.worst(), cdc.ERROR)
            self.assertIn("UTF-8 デコードに失敗", "\n".join(msg for _, msg in res.items))

    def _write_gpui_i18n_fixture(
        self,
        root: Path,
        *,
        ja_entries: tuple[tuple[str, str], ...] = (
            ("a.b", "項目 B"),
            ("a.c", "項目 C"),
            ("a.fmt", "値: {name}"),
            ("a.multi", "範囲: {min}〜{max}（\\\"引用\\\"）"),
        ),
        en_entries: tuple[tuple[str, str], ...] = (
            ("a.b", "Item B"),
            ("a.c", "Item C"),
            ("a.fmt", "Value: {name}"),
            ("a.multi", "Range: {min}-{max} (\\\"quote\\\")"),
        ),
        extra_files: dict[str, str] | None = None,
        split: bool = True,
    ) -> None:
        def fmt_table(name: str, entries: tuple[tuple[str, str], ...], vis: str = "") -> str:
            rows = "\n".join(f'    ("{k}", "{v}"),' for k, v in entries)
            prefix = f"{vis} " if vis else ""
            return f"{prefix}const {name}: &[(&str, &str)] = &[\n{rows}\n];\n"

        if split:
            mod_src = (
                "mod en;\n"
                "mod ja;\n"
                "use en::EN_MESSAGES;\n"
                "use ja::JA_MESSAGES;\n"
                "pub enum Language { Ja, En }\n"
                "#[cfg(test)]\n"
                "mod tests {\n"
                '    const DUMMY: &str = "missing.in.i18n.test";\n'
                "}\n"
            )
            _write_text(root / "crates/ytb-gpui/src/i18n/mod.rs", mod_src)
            _write_text(
                root / "crates/ytb-gpui/src/i18n/ja.rs",
                fmt_table("JA_MESSAGES", ja_entries, "pub(super)"),
            )
            _write_text(
                root / "crates/ytb-gpui/src/i18n/en.rs",
                fmt_table("EN_MESSAGES", en_entries, "pub(super)"),
            )
        else:
            i18n_src = (
                "pub enum Language { Ja, En }\n"
                + fmt_table("JA_MESSAGES", ja_entries)
                + fmt_table("EN_MESSAGES", en_entries)
                + "#[cfg(test)]\n"
                + "mod tests {\n"
                + '    const DUMMY: &str = "missing.in.i18n.test";\n'
                + "}\n"
            )
            _write_text(root / "crates/ytb-gpui/src/i18n.rs", i18n_src)
        for rel, body in (extra_files or {}).items():
            _write_text(root / "crates/ytb-gpui/src" / rel, body)

    def test_sc06_gpui_i18n_real_repo_passes(self) -> None:
        res = cdc.check_gpui_i18n()
        self.assertEqual(res.worst(), cdc.OK, res.items)

    def test_sc06_gpui_i18n_valid_and_false_positive_guards(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self._write_gpui_i18n_fixture(
                root,
                extra_files={
                    "pages/sample.rs": (
                        "use crate::i18n::{t, t_fmt, Language};\n"
                        "struct Preset { label_key: &'static str, action_label_key: Option<&'static str> }\n"
                        "const P: Preset = Preset {\n"
                        '    label_key: "a.b",\n'
                        '    action_label_key: Some("a.c"),\n'
                        "};\n"
                        "fn label_key(x: u8) -> &'static str {\n"
                        "    match x {\n"
                        '        0 => "a.b",\n'
                        '        _ => "a.c",\n'
                        "    }\n"
                        "}\n"
                        "fn sub_label_key(flag: bool) -> &'static str {\n"
                        '    if flag { return "a.b"; }\n'
                        '    "a.c"\n'
                        "}\n"
                        "fn render(lang: Language, cond: bool, s: &str, dyn_k: &str, dyn_args: &[(&str, &str)], pair: (&str, &str)) {\n"
                        '    let _ = t(lang, "a.b");\n'
                        '    let _ = i18n::t(lang, "a.c");\n'
                        '    let _ = crate::i18n::t_fmt(lang, "a.fmt", &[("name", "v")]);\n'
                        '    let _ = t_fmt(lang, "a.multi", &[("min", "1"), ("max", "9"),]);\n'
                        '    let _ = t(lang, if cond { "a.b" } else { "a.c" });\n'
                        '    let _ = t(lang, if s == "literal" { "a.b" } else { "a.c" });\n'
                        '    let _ = t(lang, match s { "pat" => "a.b", _ => "a.c" });\n'
                        '    // t(lang, "comment.line.missing")\n'
                        '    /* t(lang, "comment.block.missing") */\n'
                        '    let _ = obj.t("not.a.key");\n'
                        '    let _ = other_mod::t(lang, "other.mod.key");\n'
                        "    let _ = t(lang, dyn_k);\n"
                        '    let _ = t_fmt(lang, "a.fmt", dyn_args);\n'
                        '    let _ = t_fmt(lang, "a.fmt", &[pair]);\n'
                        "}\n"
                        "fn t(_lang: Language, _key: &str) {}\n"
                        "#[cfg(test)]\n"
                        "mod tests {\n"
                        "    fn helper() {\n"
                        '        let _ = t(Language::Ja, "missing.in.test");\n'
                        '        let _ = "t(lang, \\"missing.in.test.str\\")";\n'
                        "    }\n"
                        "}\n"
                    ),
                },
            )
            res = cdc.check_gpui_i18n(root)
            self.assertEqual(res.worst(), cdc.OK, res.items)

    def test_sc06_gpui_i18n_missing_keys_direct_branch_and_indirect(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self._write_gpui_i18n_fixture(
                root,
                extra_files={
                    "pages/feed.rs": (
                        "fn render(lang: Language, cond: bool, n: u8) {\n"
                        '    let _ = t(lang, "feed.items.loadingMore");\n'
                        '    let _ = t_fmt(lang, "missing.fmt", &[("x", "1")]);\n'
                        '    let _ = t(lang, if cond { "a.b" } else { "missing.branch" });\n'
                        '    let _ = t(lang, match n { 0 => "a.b", _ => "missing.match" });\n'
                        "}\n"
                        "fn label_key(n: u8) -> &'static str {\n"
                        "    match n {\n"
                        '        0 => "a.b",\n'
                        '        _ => "missing.fn",\n'
                        "    }\n"
                        "}\n"
                        "fn make_preset() {\n"
                        "    let _ = Preset {\n"
                        '        label_key: "missing.field",\n'
                        '        action_label_key: Some("missing.action"),\n'
                        "    };\n"
                        "}\n"
                    ),
                },
            )
            res = cdc.check_gpui_i18n(root)
            self.assertEqual(res.worst(), cdc.ERROR)
            error_msgs = [msg for lvl, msg in res.items if lvl == cdc.ERROR]
            joined = "\n".join(error_msgs)
            expected_missing = (
                "feed.items.loadingMore",
                "missing.fmt",
                "missing.branch",
                "missing.match",
                "missing.fn",
                "missing.field",
                "missing.action",
            )
            self.assertEqual(len(error_msgs), len(expected_missing), error_msgs)
            for key in expected_missing:
                self.assertTrue(
                    any(f"`{key}`" in msg and "pages/feed.rs:" in msg for msg in error_msgs),
                    f"missing error for {key}: {error_msgs}",
                )
            self.assertNotIn("`a.b`", joined)

    def test_sc06_gpui_i18n_cfg_test_and_brace_string_resilience(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self._write_gpui_i18n_fixture(
                root,
                extra_files={
                    "pages/resilience.rs": (
                        "fn prod_before(lang: Language) {\n"
                        '    let _brace_open = "{";\n'
                        '    let _brace_close = "}";\n'
                        '    let _fake_attr = "#[cfg(test)] mod fake { fn f() { t(lang, \\"not.code\\"); } }";\n'
                        '    let _ = t(lang, "a.b");\n'
                        "}\n"
                        "#[cfg(test)]\n"
                        "mod tests {\n"
                        "    fn test_with_braces() {\n"
                        '        let _ = "}";\n'
                        '        let _raw = r#"}"#;\n'
                        "        let _ch = '}';\n"
                        '        let _ = t(Language::Ja, "missing.in.test");\n'
                        '        let _ = "t(lang, \\"missing.in.test.str\\")";\n'
                        "    }\n"
                        "}\n"
                        "fn prod_after(lang: Language) {\n"
                        '    let _ = t(lang, "missing.after.test");\n'
                        "}\n"
                    ),
                },
            )
            res = cdc.check_gpui_i18n(root)
            self.assertEqual(res.worst(), cdc.ERROR)
            error_msgs = [msg for lvl, msg in res.items if lvl == cdc.ERROR]
            self.assertEqual(len(error_msgs), 1, error_msgs)
            self.assertIn("`missing.after.test`", error_msgs[0])
            self.assertNotIn("missing.in.test", error_msgs[0])
            self.assertNotIn("not.code", error_msgs[0])

    def test_sc06_gpui_i18n_table_integrity_and_placeholders(self) -> None:
        cases = (
            (
                "ja_only_key",
                dict(
                    ja_entries=(("a.b", "B"), ("only.ja", "JA")),
                    en_entries=(("a.b", "B"),),
                ),
                "only.ja",
            ),
            (
                "en_only_key",
                dict(
                    ja_entries=(("a.b", "B"),),
                    en_entries=(("a.b", "B"), ("only.en", "EN")),
                ),
                "only.en",
            ),
            (
                "duplicate_ja_key",
                dict(
                    ja_entries=(("a.b", "B1"), ("a.b", "B2")),
                    en_entries=(("a.b", "B"),),
                ),
                "重複キー `a.b`",
            ),
            (
                "duplicate_en_key",
                dict(
                    ja_entries=(("a.b", "B"),),
                    en_entries=(("a.b", "B1"), ("a.b", "B2")),
                ),
                "重複キー `a.b`",
            ),
            (
                "placeholder_mismatch_ja_en",
                dict(
                    ja_entries=(("a.fmt", "値: {name}"),),
                    en_entries=(("a.fmt", "Value: {other}"),),
                ),
                "プレースホルダが JA/EN で不一致",
            ),
            (
                "t_fmt_missing_placeholder",
                dict(
                    extra_files={
                        "pages/fmt.rs": 'fn f(lang: Language) { let _ = t_fmt(lang, "a.fmt", &[]); }\n'
                    }
                ),
                "不足=['name']",
            ),
            (
                "t_fmt_extra_placeholder",
                dict(
                    extra_files={
                        "pages/fmt.rs": (
                            'fn f(lang: Language) {\n'
                            '    let _ = t_fmt(lang, "a.fmt", &[("name", "1"), ("extra", "2")]);\n'
                            "}\n"
                        )
                    }
                ),
                "余剰=['extra']",
            ),
        )
        for case_name, kwargs, expected_substr in cases:
            with self.subTest(gpui_i18n_error=case_name):
                with tempfile.TemporaryDirectory() as td:
                    root = Path(td)
                    self._write_gpui_i18n_fixture(root, **kwargs)
                    res = cdc.check_gpui_i18n(root)
                    self.assertEqual(res.worst(), cdc.ERROR, res.items)
                    joined = "\n".join(msg for lvl, msg in res.items if lvl == cdc.ERROR)
                    self.assertIn(expected_substr, joined)

        # i18n ディレクトリ / i18n.rs 不在時は ERROR
        with tempfile.TemporaryDirectory() as td:
            res = cdc.check_gpui_i18n(Path(td))
            self.assertEqual(res.worst(), cdc.ERROR)
            self.assertIn("見つからない", "\n".join(msg for _, msg in res.items))

    def test_sc06_gpui_i18n_split_and_legacy_layouts(self) -> None:
        # 旧単一ファイル構成（i18n.rs）の後方互換: 正常系と未定義キー・不一致検出
        with self.subTest(layout="legacy_valid"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                self._write_gpui_i18n_fixture(
                    root,
                    split=False,
                    extra_files={
                        "pages/sample.rs": 'fn f(lang: Language) { let _ = t(lang, "a.b"); }\n'
                    },
                )
                res = cdc.check_gpui_i18n(root)
                self.assertEqual(res.worst(), cdc.OK, res.items)

        with self.subTest(layout="legacy_missing_and_table_mismatch"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                self._write_gpui_i18n_fixture(
                    root,
                    split=False,
                    ja_entries=(("a.b", "項目 B"), ("only.ja", "JA")),
                    en_entries=(("a.b", "Item B"),),
                    extra_files={
                        "pages/sample.rs": 'fn f(lang: Language) { let _ = t(lang, "missing.legacy"); }\n'
                    },
                )
                res = cdc.check_gpui_i18n(root)
                self.assertEqual(res.worst(), cdc.ERROR, res.items)
                joined = "\n".join(msg for lvl, msg in res.items if lvl == cdc.ERROR)
                self.assertIn("only.ja", joined)
                self.assertIn("`missing.legacy`", joined)

        # 分割構成の参照走査スキップ対象（mod.rs / ja.rs / en.rs）がすべて除外される
        with self.subTest(layout="split_skip_all_three_files"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                self._write_gpui_i18n_fixture(
                    root,
                    split=True,
                    extra_files={
                        "i18n/mod.rs": (
                            "mod en;\nmod ja;\n"
                            "pub enum Language { Ja, En }\n"
                            'fn helper(lang: Language) { let _ = t(lang, "skip.in.mod"); }\n'
                        ),
                        "i18n/ja.rs": (
                            'pub(super) const JA_MESSAGES: &[(&str, &str)] = &[("a.b", "B")];\n'
                            'fn helper(lang: Language) { let _ = t(lang, "skip.in.ja"); }\n'
                        ),
                        "i18n/en.rs": (
                            'pub(super) const EN_MESSAGES: &[(&str, &str)] = &[("a.b", "B")];\n'
                            'fn helper(lang: Language) { let _ = t(lang, "skip.in.en"); }\n'
                        ),
                        "pages/sample.rs": 'fn f(lang: Language) { let _ = t(lang, "a.b"); }\n',
                    },
                )
                res = cdc.check_gpui_i18n(root)
                self.assertEqual(res.worst(), cdc.OK, res.items)

        # 分割構成で一部ファイルのみ欠落時は ERROR
        for missing_name in ("mod.rs", "ja.rs", "en.rs"):
            with self.subTest(layout=f"split_missing_{missing_name}"):
                with tempfile.TemporaryDirectory() as td:
                    root = Path(td)
                    self._write_gpui_i18n_fixture(root, split=True)
                    (root / "crates/ytb-gpui/src/i18n" / missing_name).unlink()
                    res = cdc.check_gpui_i18n(root)
                    self.assertEqual(res.worst(), cdc.ERROR, res.items)
                    joined = "\n".join(msg for lvl, msg in res.items if lvl == cdc.ERROR)
                    self.assertIn("見つからない", joined)
                    self.assertIn(missing_name, joined)

        # 分割構成と単一ファイルの両方が同時に存在する場合は ERROR
        with self.subTest(layout="conflict_both_split_and_legacy"):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                self._write_gpui_i18n_fixture(root, split=True)
                self._write_gpui_i18n_fixture(root, split=False)
                res = cdc.check_gpui_i18n(root)
                self.assertEqual(res.worst(), cdc.ERROR, res.items)
                self.assertIn(
                    "両方に存在する",
                    "\n".join(msg for lvl, msg in res.items if lvl == cdc.ERROR),
                )

        # 分割構成のテーブル抽出失敗時は該当ファイルパスを報告する
        for target_file, target_const in (("ja.rs", "JA_MESSAGES"), ("en.rs", "EN_MESSAGES")):
            with self.subTest(layout=f"split_empty_{target_file}"):
                with tempfile.TemporaryDirectory() as td:
                    root = Path(td)
                    self._write_gpui_i18n_fixture(
                        root,
                        split=True,
                        extra_files={
                            f"i18n/{target_file}": (
                                f"pub(super) const {target_const}: &[(&str, &str)] = &[];\n"
                            )
                        },
                    )
                    res = cdc.check_gpui_i18n(root)
                    self.assertEqual(res.worst(), cdc.ERROR, res.items)
                    joined = "\n".join(msg for lvl, msg in res.items if lvl == cdc.ERROR)
                    self.assertIn(f"crates/ytb-gpui/src/i18n/{target_file}", joined)
                    self.assertIn(target_const, joined)

    def test_sc06_gpui_i18n_local_let_and_key_fn_and_stmt_tail(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self._write_gpui_i18n_fixture(
                root,
                extra_files={
                    "logic/indirect.rs": (
                        "pub fn wait_add_outcome_key(code: u8) -> &'static str {\n"
                        "    match code {\n"
                        '        0 => "a.b",\n'
                        '        1 => { let _ = 1; "missing.stmt_match" },\n'
                        '        _ => "missing.outcome",\n'
                        "    }\n"
                        "}\n"
                        "fn render(lang: Language, cond: bool, n: u8) {\n"
                        '    let k_if = if cond { "missing.let_if" } else { "a.b" };\n'
                        "    let _ = t(lang, k_if);\n"
                        '    let k_match = match n { 0 => "a.b", _ => "missing.let_match" };\n'
                        "    let _ = t(lang, k_match);\n"
                        '    let k_fmt = if cond { "a.fmt" } else { "a.fmt" };\n'
                        '    let _ = t_fmt(lang, k_fmt, &[("wrong", "1")]);\n'
                        '    let _ = t(lang, if cond { let _ = 1; "missing.stmt_if" } else { "a.b" });\n'
                        "}\n"
                    ),
                    "logic/scoping_ok.rs": (
                        "fn scoped(lang: Language, cond: bool, dyn_k: &str) {\n"
                        "    {\n"
                        '        let dyn_k = if cond { "missing.sibling" } else { "a.b" };\n'
                        "        let _ = dyn_k;\n"
                        "    }\n"
                        "    let _ = t(lang, dyn_k);\n"
                        '    let shadowed = if cond { "missing.outer" } else { "a.b" };\n'
                        "    let _ = shadowed;\n"
                        "    {\n"
                        "        let shadowed = get_dynamic();\n"
                        "        let _ = t(lang, shadowed);\n"
                        "    }\n"
                        "}\n"
                    ),
                },
            )
            res = cdc.check_gpui_i18n(root)
            self.assertEqual(res.worst(), cdc.ERROR)
            error_msgs = [msg for lvl, msg in res.items if lvl == cdc.ERROR]
            joined = "\n".join(error_msgs)
            expected_tokens = (
                "`missing.stmt_match`",
                "`missing.outcome`",
                "`missing.let_if`",
                "`missing.let_match`",
                "`missing.stmt_if`",
                "不足=['name'], 余剰=['wrong']",
            )
            self.assertEqual(len(error_msgs), len(expected_tokens), error_msgs)
            for token in expected_tokens:
                self.assertIn(token, joined)
            self.assertNotIn("missing.sibling", joined)
            self.assertNotIn("missing.outer", joined)

    def test_sc06_gpui_i18n_raw_string_args_and_module_prefix(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self._write_gpui_i18n_fixture(
                root,
                extra_files={
                    "pages/raw_args.rs": (
                        "fn render(lang: Language) {\n"
                        '    let _ = t_fmt(lang, "a.fmt", &[("wrong_ph", r"C:\\data\\")]);\n'
                        '    let _ = t(Language::from_setting(Some(r#"foo" ) bar"#)), "missing.after_raw");\n'
                        '    let _ = t_fmt(lang, "a.fmt", &[("name", r#"foo"] , bar"#), ("extra_ph", "1")]);\n'
                        '    let _ = other_mod::i18n::t(lang, "ignored.other_mod");\n'
                        '    let _ = super::super::i18n::t(lang, "missing.super_i18n");\n'
                        "}\n"
                        "fn sample_key(flag: bool) -> &'static str {\n"
                        '    let _b = br#"}"#;\n'
                        '    let _c = cr#"}"#;\n'
                        '    if flag { "a.b" } else { "a.c" }\n'
                        "}\n"
                    ),
                },
            )
            res = cdc.check_gpui_i18n(root)
            self.assertEqual(res.worst(), cdc.ERROR)
            error_msgs = [msg for lvl, msg in res.items if lvl == cdc.ERROR]
            joined = "\n".join(error_msgs)
            self.assertEqual(len(error_msgs), 4, error_msgs)
            self.assertIn("不足=['name'], 余剰=['wrong_ph']", joined)
            self.assertIn("`missing.after_raw`", joined)
            self.assertIn("余剰=['extra_ph']", joined)
            self.assertIn("`missing.super_i18n`", joined)
            self.assertNotIn("ignored.other_mod", joined)

        # 3 要素タプルを明示配列として誤認せずスキップすること
        self.assertIsNone(
            cdc._extract_t_fmt_arg_names('&[("name", "1", "unexpected")]')
        )
        self.assertEqual(
            cdc._extract_t_fmt_arg_names('&[("name", "1",),]'),
            {"name"},
        )

    def test_sc06_gpui_i18n_unicode_escapes_invalid_ph_and_t_misuse(self) -> None:
        # Unicode / 16 進エスケープはデコードされ、{2026} をプレースホルダ誤認しない
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self._write_gpui_i18n_fixture(
                root,
                ja_entries=(
                    ("a.b", "読み込み中\\u{2026}\\x21"),
                    ("a.fmt", "値: {name}"),
                    ("a.multi", "範囲: {min}〜{max}"),
                ),
                en_entries=(
                    ("a.b", "Loading\\u{2026}\\x21"),
                    ("a.fmt", "Value: {name}"),
                    ("a.multi", "Range: {min}-{max}"),
                ),
                extra_files={
                    "pages/ok.rs": (
                        "fn f(lang: Language, cond: bool) {\n"
                        '    let _ = t(lang, "a.b");\n'
                        '    let _ = t_fmt(lang, if cond { "a.fmt" } else { "a.multi" }, &[("name", "v"), ("min", "1"), ("max", "9")]);\n'
                        "}\n"
                    ),
                },
            )
            res = cdc.check_gpui_i18n(root)
            self.assertEqual(res.worst(), cdc.OK, res.items)

        # 不正なプレースホルダ構文（ハイフン・空・未閉鎖）を辞書検証で検出
        for case_name, bad_val in (
            ("hyphen", "値: {video-id}"),
            ("empty", "値: {}"),
            ("unclosed", "値: {name"),
        ):
            with self.subTest(invalid_placeholder=case_name):
                with tempfile.TemporaryDirectory() as td:
                    root = Path(td)
                    self._write_gpui_i18n_fixture(
                        root,
                        ja_entries=(("a.bad", bad_val),),
                        en_entries=(("a.bad", "Valid"),),
                    )
                    res = cdc.check_gpui_i18n(root)
                    self.assertEqual(res.worst(), cdc.ERROR)
                    self.assertIn(
                        "不正なプレースホルダ構文",
                        "\n".join(msg for lvl, msg in res.items if lvl == cdc.ERROR),
                    )

        # プレースホルダ必須キーへの t() 誤用と分岐 t_fmt() の不足検出
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self._write_gpui_i18n_fixture(
                root,
                extra_files={
                    "pages/misuse.rs": (
                        "fn f(lang: Language, cond: bool) {\n"
                        '    let _ = t(lang, "a.fmt");\n'
                        '    let _ = t(lang, if cond { "a.b" } else { "a.fmt" });\n'
                        '    let _ = t_fmt(lang, if cond { "a.fmt" } else { "a.multi" }, &[("name", "v")]);\n'
                        "}\n"
                    ),
                },
            )
            res = cdc.check_gpui_i18n(root)
            self.assertEqual(res.worst(), cdc.ERROR)
            error_msgs = [msg for lvl, msg in res.items if lvl == cdc.ERROR]
            joined = "\n".join(error_msgs)
            self.assertEqual(len(error_msgs), 3, error_msgs)
            self.assertIn("t_fmt ではなく t で参照している", joined)
            self.assertIn("不足=['max', 'min']", joined)

    def test_sc06_gpui_i18n_block_comment_line_numbers_and_nesting(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self._write_gpui_i18n_fixture(
                root,
                extra_files={
                    "pages/comments.rs": (
                        "/*\n"
                        " * 複数行ブロックコメント\n"
                        " * /* ネスト内側コメント */ t(lang, \"missing.in.nested\")\n"
                        " */\n"
                        "fn f(lang: Language) {\n"
                        '    let _ = t(lang, "a.b");\n'
                        '    let _ = t(lang, "missing.on.line7");\n'
                        "}\n"
                    ),
                },
            )
            res = cdc.check_gpui_i18n(root)
            self.assertEqual(res.worst(), cdc.ERROR)
            error_msgs = [msg for lvl, msg in res.items if lvl == cdc.ERROR]
            self.assertEqual(len(error_msgs), 1, error_msgs)
            self.assertIn("pages/comments.rs:7:", error_msgs[0])
            self.assertIn("`missing.on.line7`", error_msgs[0])
            self.assertNotIn("missing.in.nested", error_msgs[0])

    def test_sc06_main_output_labels_and_exit_code(self) -> None:
        check_specs = [
            ("check_gpui_i18n", "C-01 (gpui-i18n): GPUI i18n キー"),
            ("check_test_ids", "C-02 (rust-test-ids): Rust テスト ID"),
            ("check_ci_gate", "C-03 (ci-gate): CI 集約ジョブ"),
            ("check_extension_constants", "C-04 (extension-constants): 拡張・識別子定数"),
            ("check_doc_links", "C-05 (doc-links): 残存 Markdown リンク"),
            ("check_text_and_syntax", "C-06 (text-and-syntax): テキスト健全性と構文"),
            ("check_rust_module_cycles", "C-07 (rust-cycles): Rust モジュール循環依存・層方向"),
            ("check_dev_assets_and_invariants", "C-08 (dev-assets): 開発資産・不変条件整合"),
            ("check_protected_settings_docs", "C-09 (protected-settings-docs): 保護・暗号化設定キー整合"),
        ]
        # 正常系: 各 check_* の固有出力・1 回呼び出し・順序を検証する
        with contextlib.ExitStack() as stack:
            mocks = [
                stack.enter_context(
                    mock.patch.object(
                        cdc,
                        name,
                        return_value=cdc.Findings([(cdc.OK, f"marker:{name}")]),
                    )
                )
                for name, _ in check_specs
            ]
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                rc = cdc.main()
        self.assertEqual(rc, 0)
        for m in mocks:
            m.assert_called_once_with()
        expected_ok_out = "".join(
            f"[OK] {label}\n    OK: marker:{name}\n" for name, label in check_specs
        )
        self.assertEqual(buf.getvalue(), expected_ok_out)

        # WARN のみ: [WARN] 出力かつ終了コード 0 を維持する
        with contextlib.ExitStack() as stack:
            for name, _ in check_specs[:-1]:
                stack.enter_context(
                    mock.patch.object(
                        cdc, name, return_value=cdc.Findings([(cdc.OK, f"ok:{name}")])
                    )
                )
            stack.enter_context(
                mock.patch.object(
                    cdc,
                    check_specs[-1][0],
                    return_value=cdc.Findings([(cdc.WARN, "advisory warning")]),
                )
            )
            buf_warn = io.StringIO()
            with contextlib.redirect_stdout(buf_warn):
                rc_warn = cdc.main()
        self.assertEqual(rc_warn, 0)
        self.assertIn(
            "[WARN] C-09 (protected-settings-docs): 保護・暗号化設定キー整合\n    WARN: advisory warning\n",
            buf_warn.getvalue(),
        )

        # ERROR あり: [ERROR] 出力かつ終了コード 1 を返す
        with contextlib.ExitStack() as stack:
            for name, _ in check_specs[:-1]:
                stack.enter_context(
                    mock.patch.object(
                        cdc, name, return_value=cdc.Findings([(cdc.OK, f"ok:{name}")])
                    )
                )
            stack.enter_context(
                mock.patch.object(
                    cdc,
                    check_specs[-1][0],
                    return_value=cdc.Findings([(cdc.ERROR, "boom")]),
                )
            )
            buf_err = io.StringIO()
            with contextlib.redirect_stdout(buf_err):
                rc_err = cdc.main()
        self.assertEqual(rc_err, 1)
        self.assertIn(
            "[ERROR] C-09 (protected-settings-docs): 保護・暗号化設定キー整合\n    ERROR: boom\n",
            buf_err.getvalue(),
        )

    def test_sc06_protected_settings_docs_real_repo_and_valid_fixture(self) -> None:
        # 現行リポジトリで C-09 (protected-settings-docs) が OK であること
        real = cdc.check_protected_settings_docs()
        self.assertEqual(real.worst(), cdc.OK, real.items)

        # コメント内ダミー配列およびバッククォートなしの注記括弧では誤検知しないこと
        with tempfile.TemporaryDirectory() as td:
            export_rs = Path(td) / "export.rs"
            features_md = Path(td) / "features.md"
            _write_text(
                export_rs,
                """
// pub const LOCAL_PROTECTED_SETTINGS: &[&str] = &["fake.key"];
/* pub const ENCRYPTED_LOCAL_SETTINGS: &[&str] = &["fake.secret"]; */
pub const LOCAL_PROTECTED_SETTINGS: &[&str] = &[
    "alpha.key",
    "beta.key",
    "gamma.key",
];
pub const ENCRYPTED_LOCAL_SETTINGS: &[&str] = &[
    "alpha.key",
];
""",
            )
            _write_text(
                features_md,
                """
ローカル保護 3 キー（`alpha.key`、`beta.key`、`gamma.key`）を除外する。
ローカル保護 3 キーのうち `ENCRYPTED_LOCAL_SETTINGS` 1 キー（`alpha.key`）を暗号化する。
補足: `ENCRYPTED_LOCAL_SETTINGS` 1 キー（Windows DPAPI 暗号化保管）として扱う。
""",
            )
            res = cdc.check_protected_settings_docs(
                export_rs=export_rs, features_md=features_md
            )
            self.assertEqual(res.worst(), cdc.OK, res.items)

    def test_sc06_protected_settings_docs_non_strict_subset_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            export_rs = Path(td) / "export.rs"
            features_md = Path(td) / "features.md"
            _write_text(
                features_md,
                """
ローカル保護 2 キー（`alpha.key`、`beta.key`）を除外する。
`ENCRYPTED_LOCAL_SETTINGS` 2 キー（`alpha.key`、`beta.key`）を暗号化する。
""",
            )
            # 同集合（真部分集合違反）
            _write_text(
                export_rs,
                """
pub const LOCAL_PROTECTED_SETTINGS: &[&str] = &["alpha.key", "beta.key"];
pub const ENCRYPTED_LOCAL_SETTINGS: &[&str] = &["alpha.key", "beta.key"];
""",
            )
            res_eq = cdc.check_protected_settings_docs(
                export_rs=export_rs, features_md=features_md
            )
            self.assertEqual(res_eq.worst(), cdc.ERROR)
            self.assertIn("真部分集合", "\n".join(m for _, m in res_eq.items))

            # 保護集合外のキーを含む場合
            _write_text(
                export_rs,
                """
pub const LOCAL_PROTECTED_SETTINGS: &[&str] = &["alpha.key", "beta.key"];
pub const ENCRYPTED_LOCAL_SETTINGS: &[&str] = &["alpha.key", "outside.secret"];
""",
            )
            res_out = cdc.check_protected_settings_docs(
                export_rs=export_rs, features_md=features_md
            )
            self.assertEqual(res_out.worst(), cdc.ERROR)
            self.assertIn("outside.secret", "\n".join(m for _, m in res_out.items))

    def test_sc06_protected_settings_docs_count_mismatch_and_duplicates_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            export_rs = Path(td) / "export.rs"
            features_md = Path(td) / "features.md"
            _write_text(
                export_rs,
                """
pub const LOCAL_PROTECTED_SETTINGS: &[&str] = &[
    "alpha.key",
    "beta.key",
    "alpha.key",
];
pub const ENCRYPTED_LOCAL_SETTINGS: &[&str] = &["alpha.key"];
""",
            )
            _write_text(
                features_md,
                """
ローカル保護 2 キー（`alpha.key`、`beta.key`）を除外する。
ローカル保護 9 キーのうち `ENCRYPTED_LOCAL_SETTINGS` 4 キー（`alpha.key`）を暗号化する。
""",
            )
            res = cdc.check_protected_settings_docs(
                export_rs=export_rs, features_md=features_md
            )
            self.assertEqual(res.worst(), cdc.ERROR)
            joined = "\n".join(m for _, m in res.items)
            self.assertIn("重複キー", joined)
            self.assertIn("ローカル保護 2 キー", joined)
            self.assertIn("ローカル保護 9 キー", joined)
            self.assertIn("`ENCRYPTED_LOCAL_SETTINGS` 4 キー", joined)

    def test_sc06_protected_settings_docs_key_set_mismatch_and_missing_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            export_rs = Path(td) / "export.rs"
            features_md = Path(td) / "features.md"
            _write_text(
                export_rs,
                """
pub const LOCAL_PROTECTED_SETTINGS: &[&str] = &["alpha.key", "beta.key", "gamma.key"];
pub const ENCRYPTED_LOCAL_SETTINGS: &[&str] = &["alpha.key"];
""",
            )
            # キー過不足と一覧重複
            _write_text(
                features_md,
                """
ローカル保護 3 キー（`alpha.key`、`alpha.key`、`extra.key`）を除外する。
`ENCRYPTED_LOCAL_SETTINGS` 1 キー（`beta.key`）を暗号化する。
""",
            )
            res_mismatch = cdc.check_protected_settings_docs(
                export_rs=export_rs, features_md=features_md
            )
            self.assertEqual(res_mismatch.worst(), cdc.ERROR)
            joined = "\n".join(m for _, m in res_mismatch.items)
            self.assertIn("重複キー", joined)
            self.assertIn("beta.key", joined)
            self.assertIn("gamma.key", joined)
            self.assertIn("extra.key", joined)
            self.assertIn("ENCRYPTED_LOCAL_SETTINGS", joined)

            # キー一覧表記の欠落
            _write_text(features_md, "ローカル保護 3 キー、`ENCRYPTED_LOCAL_SETTINGS` 1 キー。\n")
            res_missing_list = cdc.check_protected_settings_docs(
                export_rs=export_rs, features_md=features_md
            )
            self.assertEqual(res_missing_list.worst(), cdc.ERROR)
            missing_joined = "\n".join(m for _, m in res_missing_list.items)
            self.assertIn("キー一覧表記が見つからない", missing_joined)

            # 定数定義に文字列リテラル以外が混入している場合
            _write_text(
                export_rs,
                """
pub const LOCAL_PROTECTED_SETTINGS: &[&str] = &["alpha.key", OTHER_KEY];
pub const ENCRYPTED_LOCAL_SETTINGS: &[&str] = &["alpha.key"];
""",
            )
            res_bad_rs = cdc.check_protected_settings_docs(
                export_rs=export_rs, features_md=features_md
            )
            self.assertEqual(res_bad_rs.worst(), cdc.ERROR)
            self.assertIn("文字列リテラル以外", "\n".join(m for _, m in res_bad_rs.items))

            # export.rs ファイル欠落
            res_no_file = cdc.check_protected_settings_docs(
                export_rs=Path(td) / "missing.rs", features_md=features_md
            )
            self.assertEqual(res_no_file.worst(), cdc.ERROR)
            self.assertIn("見つからない", "\n".join(m for _, m in res_no_file.items))

    def test_sc06_protected_settings_docs_whitespace_and_newline_gap(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            export_rs = Path(td) / "export.rs"
            features_md = Path(td) / "features.md"
            _write_text(
                export_rs,
                """
pub const LOCAL_PROTECTED_SETTINGS: &[&str] = &["alpha.key", "beta.key", "gamma.key"];
pub const ENCRYPTED_LOCAL_SETTINGS: &[&str] = &["alpha.key"];
""",
            )
            # 同一段落内の空白・単一改行で折り返された正しい一覧は OK となり、
            # 空行を挟んだ別段落のバッククォート付き括弧は誤検知しないこと
            _write_text(
                features_md,
                """
ローカル保護 3 キー
  （`alpha.key`、`beta.key`、`gamma.key`）を除外する。
`ENCRYPTED_LOCAL_SETTINGS` 1 キー （`alpha.key`）を暗号化する。
参照のみの言及: ローカル保護 3 キー

（`unrelated.note`）は別段落の補足。
""",
            )
            res_ok = cdc.check_protected_settings_docs(
                export_rs=export_rs, features_md=features_md
            )
            self.assertEqual(res_ok.worst(), cdc.OK, res_ok.items)

            # 別箇所に正しい一覧が併記されていても、空白・改行を挟んだ誤記一覧を検出すること
            _write_text(
                features_md,
                """
ローカル保護 3 キー（`alpha.key`、`beta.key`、`gamma.key`）を除外する。
再掲: ローカル保護 3 キー （`alpha.key`、`beta.key`、`typo.key`）を除外する。
`ENCRYPTED_LOCAL_SETTINGS` 1 キー（`alpha.key`）を暗号化する。
再掲: `ENCRYPTED_LOCAL_SETTINGS` 1 キー
  （`beta.key`）を暗号化する。
""",
            )
            res_bad = cdc.check_protected_settings_docs(
                export_rs=export_rs, features_md=features_md
            )
            self.assertEqual(res_bad.worst(), cdc.ERROR)
            joined = "\n".join(m for _, m in res_bad.items)
            self.assertIn("typo.key", joined)
            self.assertIn("gamma.key", joined)
            self.assertIn("ENCRYPTED_LOCAL_SETTINGS", joined)
            self.assertIn("beta.key", joined)

            # 空行を挟んだ別段落の括弧しか無い場合は一覧欠落エラーとなること
            _write_text(
                features_md,
                """
ローカル保護 3 キー

（`alpha.key`、`beta.key`、`gamma.key`）
`ENCRYPTED_LOCAL_SETTINGS` 1 キー

（`alpha.key`）
""",
            )
            res_blank = cdc.check_protected_settings_docs(
                export_rs=export_rs, features_md=features_md
            )
            self.assertEqual(res_blank.worst(), cdc.ERROR)
            blank_joined = "\n".join(m for _, m in res_blank.items)
            self.assertIn("LOCAL_PROTECTED_SETTINGS のキー一覧表記が見つからない", blank_joined)
            self.assertIn("ENCRYPTED_LOCAL_SETTINGS のキー一覧表記が見つからない", blank_joined)

            # 見出し直後（空行なし）の括弧付き注記や次箇条書きは別ブロックとして誤検知せず、
            # 正しい一覧・同一段落内 1 行折り返し（箇条書き継続行含む）は引き続き検査されること
            _write_text(
                features_md,
                """
### ローカル保護 3 キー
（`environment.json` を参照）
### `ENCRYPTED_LOCAL_SETTINGS` 1 キー
（`environment.json` を参照）
- ローカル保護 3 キー
- （`other.note` を参照）
- ローカル保護 3 キー
  （`alpha.key`、`beta.key`、`gamma.key`）を除外する。
`ENCRYPTED_LOCAL_SETTINGS` 1 キー
（`alpha.key`）を暗号化する。
""",
            )
            res_heading_ok = cdc.check_protected_settings_docs(
                export_rs=export_rs, features_md=features_md
            )
            self.assertEqual(res_heading_ok.worst(), cdc.OK, res_heading_ok.items)

            # 見出し直後に別ブロック注記を置いた状態でも、誤記された折り返し一覧は見逃さないこと
            _write_text(
                features_md,
                """
### ローカル保護 3 キー
（`environment.json` を参照）
ローカル保護 3 キー
（`alpha.key`、`beta.key`、`typo.key`）を除外する。
`ENCRYPTED_LOCAL_SETTINGS` 1 キー（`alpha.key`）を暗号化する。
""",
            )
            res_heading_bad = cdc.check_protected_settings_docs(
                export_rs=export_rs, features_md=features_md
            )
            self.assertEqual(res_heading_bad.worst(), cdc.ERROR)
            heading_bad_joined = "\n".join(m for _, m in res_heading_bad.items)
            self.assertNotIn("environment.json", heading_bad_joined)
            self.assertIn("typo.key", heading_bad_joined)

    def test_sc06_consistency_package_unified_reexports(self) -> None:
        import rust_cycle_check
        from _consistency import dev_assets, model, rust_cfg, rust_invariants, rust_lex

        self.assertTrue((model.ROOT / "Cargo.toml").is_file())
        self.assertEqual(cdc.ROOT, model.ROOT)
        self.assertEqual(rust_cycle_check.ROOT, model.ROOT)
        self.assertIs(cdc.Findings, model.Findings)
        self.assertIs(rust_cycle_check.Findings, model.Findings)
        self.assertIs(cdc.AGENTS_MD_FORBIDDEN_PHRASES, dev_assets.AGENTS_MD_FORBIDDEN_PHRASES)
        self.assertIs(cdc._blank_rust_comments_and_strings, rust_lex._blank_rust_comments_and_strings)
        self.assertIs(
            rust_cycle_check._blank_rust_comments_and_strings,
            rust_lex._blank_rust_comments_and_strings,
        )
        self.assertIs(cdc._strip_cfg_test_items, rust_lex._strip_cfg_test_items)
        self.assertIs(rust_cycle_check._strip_cfg_test_items, rust_lex._strip_cfg_test_items)
        self.assertIs(cdc._eval_cfg_non_test, rust_cfg._eval_cfg_non_test)
        self.assertIs(rust_cycle_check._eval_cfg_non_test, rust_cfg._eval_cfg_non_test)
        self.assertIs(cdc.RustSymbolIndex, rust_invariants.RustSymbolIndex)
        self.assertIs(cdc.RustInvariantRef, rust_invariants.RustInvariantRef)
        self.assertIs(cdc.extract_rust_invariant_refs, rust_invariants.extract_rust_invariant_refs)
        self.assertIs(
            cdc.check_invariant_rust_identifiers,
            rust_invariants.check_invariant_rust_identifiers,
        )
        self.assertIs(
            cdc.extract_unqualified_rust_calls,
            rust_invariants.extract_unqualified_rust_calls,
        )
        self.assertIs(
            cdc.check_invariant_unqualified_rust_calls,
            rust_invariants.check_invariant_unqualified_rust_calls,
        )


if __name__ == "__main__":
    unittest.main()
