#!/usr/bin/env python3
"""コードと残存開発資産の静的整合を機械チェックする。

時間軸を持つ要件・設計・計画文書は別管理のプライベートドキュメントリポジトリへ
移管したため、このスクリプトはリポジトリ内のコード、テスト、CI 定義、
開発資産だけを対象にする。ずれを直すかどうかの判定は人が行う。

使い方:
    python3 scripts/check_consistency.py

終了コードは ERROR が 1 件でもあれば 1、それ以外は 0。
依存は Python 標準ライブラリのみで、ローカルと CI（.github/workflows/ci.yml の
consistency ジョブ）の双方から実行できる。

実装しているチェック:
    C-01 (gpui-i18n): GPUI i18n（JA_MESSAGES / EN_MESSAGES）↔ crates/ytb-gpui/src/ の参照・プレースホルダ
    C-02 (rust-test-ids): Rust テスト ID（DB-XX-NN）のコード側重複と #[test] 直下配置
    C-03 (ci-gate): ci.yml の集約ジョブ ci-status の needs・if: always()・changes 契約
    C-04 (extension-constants): 拡張・識別子定数（ホスト名・拡張 ID 導出一致・スキーム・バージョン）
    C-05 (doc-links): 残存 Markdown のリンク切れ検証
    C-06 (text-and-syntax): テキスト健全性（U+FFFD・競合マーカー）と JSON/XML 構文
    C-07 (rust-cycles): Rust モジュールの循環依存と下位共有層からの逆参照（rust_cycle_check.py へ分離）
    C-08 (dev-assets): 開発資産および不変条件の整合（.devin/skills・scripts/README.md・.agents/invariants.json・AGENTS.md・.gitignore）
    C-09 (protected-settings-docs): LOCAL_PROTECTED_SETTINGS / ENCRYPTED_LOCAL_SETTINGS の真部分集合性と docs/features.md の件数・キー集合一致

見出しへの anchor は節番号ではなく見出し語で行い、節の採番が変わっても
追従できるようにする。
"""

from __future__ import annotations

import sys
from pathlib import Path

_SCRIPTS_DIR = Path(__file__).resolve().parent
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))

from _consistency.ci_and_constants import (  # noqa: E402, F401
    CI_YML,
    GATE_JOB_ID,
    GATE_JOB_NAME,
    check_ci_gate,
    check_extension_constants,
    derive_extension_id,
)
from _consistency.dev_assets import (  # noqa: E402, F401
    AGENTS_MD_FORBIDDEN_PHRASES,
    AGENTS_MD_MAX_BULLET_CHARS,
    AGENTS_MD_MAX_BYTES,
    INVARIANT_ENTRY_WARN_CHARS,
    check_dev_assets_and_invariants,
)
from _consistency.docs_and_syntax import (  # noqa: E402, F401
    CONFLICT_MARKER_RE,
    DOC_LINK_RE,
    EXPORT_RS,
    FEATURES_MD,
    SKIP_DIR_NAMES,
    TEXT_CHECK_SUFFIXES,
    check_doc_links,
    check_protected_settings_docs,
    check_text_and_syntax,
    iter_repo_text_files,
)
from _consistency.gpui_i18n import (  # noqa: E402, F401
    _extract_t_fmt_arg_names,
    check_gpui_i18n,
)
from _consistency.model import (  # noqa: E402, F401
    DOCS_DIR,
    ERROR,
    EXTENSION_DIR,
    Findings,
    OK,
    PLAYER_SHARED_MODULES,
    PLAYER_UPPER_MODULES,
    ROOT,
    RUST_SHARED_MODULES,
    RUST_UPPER_MODULES,
    SCRIPTS_DIR,
    SRC_YTB_CORE,
    SRC_YTB_CORE_TESTS,
    SRC_YTB_GPUI,
    SRC_YTB_GPUI_TESTS,
    SRC_YTB_PLAYER,
    SRC_YTB_PLAYER_TESTS,
    USER_GUIDE_MD,
    WARN,
    WHEEL_LUA,
    WORKFLOWS_DIR,
    extract_section,
    iter_files,
    names_in_cell,
    read_text,
)
from _consistency.rust_cfg import (  # noqa: E402, F401
    _eval_cfg_non_test,
)
from _consistency.rust_invariants import (  # noqa: E402, F401
    EXTERNAL_CRATE_PREFIXES,
    RustInvariantRef,
    RustSymbolIndex,
    STD_DERIVE_OR_TRAIT_METHODS,
    STD_RUST_PREFIXES,
    check_invariant_rust_identifiers,
    check_invariant_unqualified_rust_calls,
    extract_rust_invariant_refs,
    extract_unqualified_rust_calls,
)
from _consistency.rust_lex import (  # noqa: E402, F401
    _blank_rust_comments_and_strings,
    _decode_rust_string_literal,
    _skip_rust_raw_string,
    _strip_cfg_test_items,
    _strip_rust_tests_keep_strings,
    _strip_rust_tests_masked,
    find_call_open_paren,
    strip_comments,
)
from _consistency.rust_test_ids import (  # noqa: E402, F401
    TEST_ATTR_RE,
    TEST_ID_DOC_COMMENT_RE,
    check_test_ids,
)
from rust_cycle_check import (  # noqa: E402
    check_rust_module_cycles as _check_rust_module_cycles_impl,
)


def check_rust_module_cycles(
    src_dir: Path | None = None,
    *,
    upper_modules: frozenset[str] | None = None,
    shared_modules: frozenset[str] | None = None,
) -> Findings:
    """rust_cycle_check.check_rust_module_cycles への委譲ラッパ。"""
    return _check_rust_module_cycles_impl(
        src_dir,
        findings=Findings([]),
        upper_modules=upper_modules,
        shared_modules=shared_modules,
    )


def main() -> int:
    checks: list[tuple[str, Findings]] = [
        ("C-01 (gpui-i18n): GPUI i18n キー", check_gpui_i18n()),
        ("C-02 (rust-test-ids): Rust テスト ID", check_test_ids()),
        ("C-03 (ci-gate): CI 集約ジョブ", check_ci_gate()),
        ("C-04 (extension-constants): 拡張・識別子定数", check_extension_constants()),
        ("C-05 (doc-links): 残存 Markdown リンク", check_doc_links()),
        ("C-06 (text-and-syntax): テキスト健全性と構文", check_text_and_syntax()),
        ("C-07 (rust-cycles): Rust モジュール循環依存・層方向", check_rust_module_cycles()),
        ("C-08 (dev-assets): 開発資産・不変条件整合", check_dev_assets_and_invariants()),
        ("C-09 (protected-settings-docs): 保護・暗号化設定キー整合", check_protected_settings_docs()),
    ]

    has_error = False
    for title, findings in checks:
        print(f"[{findings.worst()}] {title}")
        for level, message in findings.items:
            print(f"    {level}: {message}")
        has_error = has_error or findings.worst() == ERROR

    return 1 if has_error else 0


if __name__ == "__main__":
    sys.exit(main())
