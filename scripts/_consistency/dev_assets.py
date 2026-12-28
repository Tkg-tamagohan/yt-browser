"""C-08 (dev-assets): 開発資産（.devin/skills・scripts/README.md・.agents/invariants.json・AGENTS.md・.gitignore）整合検査。"""

from __future__ import annotations

import json
import math
import re
from pathlib import Path, PurePosixPath

from .docs_and_syntax import SKIP_DIR_NAMES
from .model import ERROR, Findings, ROOT, extract_section, names_in_cell, read_text
from .rust_invariants import (
    RustSymbolIndex,
    check_invariant_rust_identifiers,
    check_invariant_unqualified_rust_calls,
)

_SKILL_PATH_REF_RE = re.compile(
    r"(?<![A-Za-z0-9_.-])((?:scripts|docs|crates|extension|installer)[/\\][A-Za-z0-9_.*\\/-]+)"
)
_EXTERNAL_URL_RE = re.compile(r"https?://[^\s)\]>\"'`]+")


def _strip_yaml_inline_comment(value: str) -> str:
    """YAML スカラ末尾の引用符外コメントを除去する。"""
    quote: str | None = None
    escaped = False
    for i, ch in enumerate(value):
        if escaped:
            escaped = False
            continue
        if quote == '"' and ch == "\\":
            escaped = True
            continue
        if quote is not None:
            if ch == quote:
                quote = None
            continue
        if ch in ("'", '"'):
            quote = ch
            continue
        if ch == "#" and (i == 0 or value[i - 1].isspace()):
            return value[:i].rstrip()
    return value.rstrip()


def _parse_yaml_scalar(value: str) -> str:
    """C-08 (dev-assets) で扱う YAML の単純スカラを文字列へ正規化する。

    未引用の null / ~ は空扱いとし、引用符付きの "null" や '#' は文字列として残す。
    """
    raw = _strip_yaml_inline_comment(value.strip())
    if len(raw) >= 2 and raw[0] == raw[-1] and raw[0] in ('"', "'"):
        return raw[1:-1]
    if raw.lower() in {"null", "~"}:
        return ""
    return raw


def _mask_external_urls(text: str) -> str:
    """外部 URL 内の /docs/ 等をリポジトリパス抽出から外すため長さを保って空白化する。"""
    return _EXTERNAL_URL_RE.sub(lambda m: " " * len(m.group(0)), text)



def _script_listing_rows(section_text: str) -> tuple[list[list[str]], list[str]]:
    """`スクリプト` 列を持つ連続した Markdown 表の行配列と表構造エラーを返す。"""
    lines = section_text.splitlines()
    for i, line in enumerate(lines[:-1]):
        if not line.strip().startswith("|"):
            continue
        header = [c.strip() for c in line.strip().strip("|").split("|")]
        sep = [c.strip() for c in lines[i + 1].strip().strip("|").split("|")]
        if not header or header[0] != "スクリプト":
            continue
        if not sep or not all(re.fullmatch(r":?-{2,}:?", c) for c in sep):
            continue
        shape_errors: list[str] = []
        if len(sep) != len(header):
            shape_errors.append(
                f"scripts/README.md のスクリプト一覧の区切り行の列数が見出しと一致しない（見出し {len(header)} 列・区切り {len(sep)} 列）"
            )
        rows: list[list[str]] = []
        j = i + 2
        while j < len(lines) and lines[j].strip().startswith("|"):
            row = [c.strip() for c in lines[j].strip().strip("|").split("|")]
            if len(row) != len(header):
                shape_errors.append(
                    f"scripts/README.md のスクリプト一覧 {j + 1} 行目の列数が見出しと一致しない（見出し {len(header)} 列・行 {len(row)} 列）"
                )
            rows.append(row)
            j += 1
        return rows, shape_errors
    return [], []


def _parse_skill_frontmatter(text: str) -> dict[str, str] | None:
    """SKILL.md 先頭の YAML frontmatter から主要キーを抽出する。"""
    m = re.match(r"\A---\r?\n(.*?)\r?\n---(?:\r?\n|\Z)", text, re.S)
    if m is None:
        return None
    fields: dict[str, str] = {}
    lines = m.group(1).splitlines()
    i = 0
    while i < len(lines):
        line = lines[i]
        kv = re.match(r"^([A-Za-z0-9_-]+)\s*:\s*(.*)$", line)
        if not kv:
            i += 1
            continue
        key = kv.group(1)
        val = kv.group(2).strip()
        uncommented = _strip_yaml_inline_comment(val).strip()
        if val in ("|", "|-", ">", ">-") or uncommented == "":
            block: list[str] = []
            j = i + 1
            is_explicit_block = val in ("|", "|-", ">", ">-")
            while j < len(lines) and (lines[j].startswith((" ", "\t")) or lines[j].strip() == ""):
                stripped = lines[j].strip()
                if stripped and (is_explicit_block or not stripped.startswith("#")):
                    block.append(stripped)
                j += 1
            if block:
                fields[key] = " ".join(block)
            elif val not in ("|", "|-", ">", ">-"):
                fields[key] = ""
            else:
                fields[key] = ""
            i = j
            continue
        fields[key] = _parse_yaml_scalar(val)
        i += 1
    return fields



AGENTS_MD_MAX_BYTES = 12_288
AGENTS_MD_MAX_BULLET_CHARS = 500
AGENTS_MD_FORBIDDEN_PHRASES: tuple[str, ...] = (
    "diff に含まれる変更対象",
    "未変更で diff に現れない",
    "ハンクに対してのみ評価",
)
INVARIANT_ENTRY_WARN_CHARS = 12_000
DEFAULT_INVARIANT_THRESHOLD = 0.70
DEFAULT_INVARIANT_WARN_THRESHOLD = 0.40
_INVARIANT_NOT_REMOVED_RE = re.compile(
    r"(?:NOT|ignoring)\s+(?:removed\s+)?'-'\s+lines",
    re.IGNORECASE,
)
_INVARIANT_EXCEPT_RE = re.compile(
    r"\bexcept\b(?:\s+for)?\s+'-'\s+(?:lines|deletions)",
    re.IGNORECASE,
)
_INVARIANT_FALSE_DESC_EXCEPT_RE = re.compile(
    r"\bexcept\b(?:\s+for)?\s+'-'\s+(?:lines|deletions)|per\s+the\s+EXCEPT\s+clause",
    re.IGNORECASE,
)
# 既存キーのうち `NOT removed '-' lines` を書きつつ両側 `EXCEPT` 未記載のベースライン集合（#469）。
# 既存キー改訂時に両側 `EXCEPT` が揃った場合は WARN で整理を促す。
LEGACY_NO_EXCEPT_INVARIANT_KEYS: frozenset[str] = frozenset(
    {
        "gpui_focus_propagation_and_overlay_guards",
        "gpui_text_input_bounds_ime_guard",
        "gpui_async_list_mutation_and_undo_guards",
        "gpui_subwindow_keystroke_and_main_hwnd_guards",
        "gpui_chat_panel_transition_and_reconcile_guards",
        "gpui_ordered_setting_writer_and_lag_resync_guards",
        "gpui_settings_init_quality_and_ytapi_guards",
        "gpui_settings_leave_modal_and_tab_switch_guards",
        "gpui_import_resync_and_feed_filter_normalization_guards",
        "gpui_multi_modal_priority_escape_and_update_apply_guards",
        "gpui_player_ended_toast_spec_aa",
        "mpv_wheel_stepping_guards",
        "windows_dist_nsis_and_signing_guards",
        "ci_windows_msvc_cargo_no_bash",
    }
)


def _is_valid_threshold_number(value: object) -> bool:
    """閾値として有効な有限数値（bool 除外）か判定する。"""
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value)


def _invariant_entry_char_count(entry: dict[str, object]) -> int:
    """invariants.json の 1 質問エントリにおける instructions + criteria の総文字数を返す。"""
    instructions = entry.get("instructions")
    total = len(instructions) if isinstance(instructions, str) else 0
    criteria = entry.get("criteria")
    if isinstance(criteria, dict):
        total += sum(len(v) for v in criteria.values() if isinstance(v, str))
    elif isinstance(criteria, list):
        total += sum(len(v) for v in criteria if isinstance(v, str))
    elif isinstance(criteria, str):
        total += len(criteria)
    return total


_FENCE_BACKTICK_OPEN_RE = re.compile(r"^ {0,3}(`{3,})([^`]*)$")
_FENCE_TILDE_OPEN_RE = re.compile(r"^ {0,3}(~{3,})(.*)$")
_THEMATIC_BREAK_RE = re.compile(
    r"^ {0,3}(?:(?:-[ \t]*){3,}|(?:_[ \t]*){3,}|(?:\*[ \t]*){3,})$"
)
_LIST_ITEM_START_RE = re.compile(r"^[ \t]*(?:[-*+]|\d+[.)])[ \t]+")


def _iter_markdown_bullets(text: str) -> list[tuple[int, str]]:
    """フェンスコードブロック外の箇条書き（`-`/`*`/`+`/番号付きと継続行）を開始行番号付きで返す。"""
    bullets: list[tuple[int, str]] = []
    in_fence = False
    fence_char = ""
    fence_len = 0
    current_start: int | None = None
    current_parts: list[str] = []

    def flush() -> None:
        nonlocal current_start, current_parts
        if current_start is not None:
            bullets.append((current_start, " ".join(current_parts)))
            current_start = None
            current_parts = []

    for lineno, line in enumerate(text.splitlines(), start=1):
        if in_fence:
            m_close = re.match(
                rf"^ {{0,3}}{re.escape(fence_char)}{{{fence_len},}}[ \t]*$", line
            )
            if m_close:
                in_fence = False
                fence_char = ""
                fence_len = 0
            continue
        m_fence = _FENCE_BACKTICK_OPEN_RE.match(line) or _FENCE_TILDE_OPEN_RE.match(line)
        if m_fence:
            flush()
            fence_char = m_fence.group(1)[0]
            fence_len = len(m_fence.group(1))
            in_fence = True
            continue
        if _THEMATIC_BREAK_RE.match(line):
            flush()
            continue
        if _LIST_ITEM_START_RE.match(line):
            flush()
            current_start = lineno
            current_parts = [line.strip()]
            continue
        stripped = line.lstrip(" \t")
        if current_start is not None:
            if (
                not stripped
                or stripped.startswith("#")
                or stripped.startswith(">")
                or stripped.startswith("|")
            ):
                flush()
            else:
                current_parts.append(stripped.rstrip())
    flush()
    return bullets


_GITIGNORE_WILDCARD_CHARS = frozenset("*?[]")
_GITIGNORE_KNOWN_FILES = frozenset({".DS_Store", ".env"})


def _extract_gitignore_dir_entries(text: str) -> list[tuple[int, str, tuple[str, ...]]]:
    """`.gitignore` から `SKIP_DIR_NAMES` と同期すべきディレクトリ除外エントリを抽出する。

    コメント、否定パターン、ワイルドカードを含む行を除き、次の行を
    `(1始まりの行番号, 正規化パターン, パス構成要素タプル)` として返す:
    - 末尾 `/` のディレクトリ指定（複数セグメントや中間ドットも許容）
    - 末尾 `/` なしの単一セグメント行のうち、既知ファイル名を除き拡張子を持たないエントリ
    """
    entries: list[tuple[int, str, tuple[str, ...]]] = []
    for line_no, raw_line in enumerate(text.splitlines(), start=1):
        line = raw_line.strip()
        if not line or line.startswith("#") or line.startswith("!"):
            continue
        if any(ch in _GITIGNORE_WILDCARD_CHARS for ch in line):
            continue
        is_dir_pattern = line.endswith("/")
        name = line.strip("/")
        if not name:
            continue
        if is_dir_pattern:
            parts = tuple(p for p in PurePosixPath(name).parts if p not in ("", "/"))
            if parts:
                entries.append((line_no, line, parts))
            continue
        if "/" in name:
            continue
        if name in _GITIGNORE_KNOWN_FILES:
            continue
        if PurePosixPath(name).suffix == "":
            entries.append((line_no, name, (name,)))
    return entries


def check_dev_assets_and_invariants(root: Path = ROOT) -> Findings:
    """開発資産と恒久不変条件の整合を検証する（C-08: dev-assets）。

    1. `.devin/skills/*/SKILL.md` の frontmatter（name == 親ディレクトリ名、
       description 非空）、本文中のリポジトリ相対パス引用の存在、および
       廃止済み `.e2e-backup` 不在。
    2. `scripts/README.md` のスクリプト一覧表と `scripts/*.{py,ps1}` 実ファイル集合の一致。
    3. `.agents/invariants.json` の各質問エントリの基本構造（`instructions`・`criteria` 非空、
       `threshold` / `warn_threshold` の妥当範囲）、`NOT removed '-' lines` と `EXCEPT` 削除例外の
       整合（ベースライン付き）、`path_globs` が少なくとも 1 件の実ファイルへ一致すること、
       および 1 エントリが `INVARIANT_ENTRY_WARN_CHARS` を超える場合の `WARN` 出力。
    4. `AGENTS.md` の存在、サイズ上限（`AGENTS_MD_MAX_BYTES`）、単一箇条書き文字数上限
       （`AGENTS_MD_MAX_BULLET_CHARS`）、およびレビュープロンプト禁止定型文の不在。
    5. ルート `.gitignore` のディレクトリ除外エントリ（末尾 `/` のディレクトリ指定、および
       既知ファイル名を除き拡張子・ワイルドカードを持たない単一セグメント名）がいずれかの
       パス構成要素で `SKIP_DIR_NAMES` に一致すること。
    """
    f = Findings([])

    # 1. .devin/skills/*/SKILL.md
    skills_dir = root / ".devin" / "skills"
    skill_files = sorted(skills_dir.glob("*/SKILL.md")) if skills_dir.is_dir() else []
    if not skill_files:
        f.error(".devin/skills/*/SKILL.md が見つからない")
    checked_skill_refs = 0
    for skill_path in skill_files:
        rel_skill = skill_path.relative_to(root).as_posix()
        try:
            text = read_text(skill_path)
        except UnicodeDecodeError as e:
            f.error(f"{rel_skill}: UTF-8 デコードに失敗（{e}）")
            continue
        fm = _parse_skill_frontmatter(text)
        if fm is None:
            f.error(f"{rel_skill}: YAML frontmatter が見つからない")
        else:
            expected_name = skill_path.parent.name
            actual_name = fm.get("name", "")
            if actual_name != expected_name:
                f.error(
                    f"{rel_skill}: frontmatter の name `{actual_name}` が"
                    f"親ディレクトリ名 `{expected_name}` と一致しない"
                )
            if not fm.get("description", "").strip():
                f.error(f"{rel_skill}: frontmatter の description が空または未定義")

        if ".e2e-backup" in text:
            f.error(f"{rel_skill}: 廃止済みの .e2e-backup への言及が残存")

        path_scan_text = _mask_external_urls(text)
        for m in _SKILL_PATH_REF_RE.finditer(path_scan_text):
            raw_ref = m.group(1).replace("\\", "/").rstrip(".")
            if not raw_ref:
                continue
            checked_skill_refs += 1
            if "*" in raw_ref:
                if not any(root.glob(raw_ref)):
                    f.error(f"{rel_skill}: パス引用 `{raw_ref}` に一致するファイルが無い")
            else:
                target = root / raw_ref.rstrip("/")
                if not target.exists():
                    f.error(f"{rel_skill}: パス引用 `{raw_ref}` が実在しない")

    # 2. scripts/README.md のスクリプト一覧表 ↔ scripts/*.{py,ps1}
    scripts_dir = root / "scripts"
    scripts_readme = scripts_dir / "README.md"
    listed_scripts: list[str] = []
    actual_scripts: set[str] = set()
    if not scripts_readme.is_file():
        f.error("scripts/README.md が見つからない")
    elif not scripts_dir.is_dir():
        f.error("scripts/ ディレクトリが見つからない")
    else:
        actual_scripts = {
            p.name
            for p in scripts_dir.iterdir()
            if p.is_file() and p.suffix in {".py", ".ps1"}
        }
        try:
            readme_text = read_text(scripts_readme)
        except UnicodeDecodeError as e:
            f.error(f"scripts/README.md: UTF-8 デコードに失敗（{e}）")
            readme_text = ""
        section = extract_section(readme_text, r"スクリプト一覧") if readme_text else ""
        if not section:
            f.error("scripts/README.md に「スクリプト一覧」節が見つからない")
        else:
            rows, table_shape_errors = _script_listing_rows(section)
            if not rows:
                f.error("scripts/README.md に `スクリプト` 列を持つ連続した一覧表が見つからない")
            for shape_error in table_shape_errors:
                f.error(shape_error)
            for row in rows:
                if not row:
                    continue
                listed_scripts.extend(names_in_cell(row[0]))
            seen_listed: set[str] = set()
            for name in listed_scripts:
                if name in seen_listed:
                    f.error(f"scripts/README.md のスクリプト一覧に `{name}` が重複記載")
                seen_listed.add(name)
            for name in sorted(actual_scripts - seen_listed):
                f.error(f"scripts/{name} が scripts/README.md のスクリプト一覧表に未掲載")
            for name in sorted(seen_listed - actual_scripts):
                f.error(f"scripts/README.md に記載された `{name}` が scripts/ に存在しない")

    # 3. .agents/invariants.json の構造・閾値・EXCEPT 整合・path_globs 実在・Rust 識別子確認
    inv_path = root / ".agents" / "invariants.json"
    checked_invariants = 0
    checked_rust_invariants = 0
    checked_rust_refs = 0
    rust_index: RustSymbolIndex | None = None
    if not inv_path.is_file():
        f.error(".agents/invariants.json が見つからない")
    else:
        try:
            inv_data = json.loads(read_text(inv_path))
        except (UnicodeDecodeError, json.JSONDecodeError) as e:
            f.error(f".agents/invariants.json の読み込みに失敗（{e}）")
            inv_data = None
        if isinstance(inv_data, dict):
            questions = inv_data.get("questions")
            if not isinstance(questions, dict) or not questions:
                f.error(".agents/invariants.json の questions が空または不正")
            else:
                for q_name, q_entry in sorted(questions.items()):
                    checked_invariants += 1
                    if not isinstance(q_entry, dict):
                        f.error(f".agents/invariants.json: `{q_name}` が JSON オブジェクトではない")
                        continue
                    entry_chars = _invariant_entry_char_count(q_entry)
                    if entry_chars > INVARIANT_ENTRY_WARN_CHARS:
                        f.warn(
                            f".agents/invariants.json: `{q_name}` が {entry_chars} 文字で"
                            f"目安上限 {INVARIANT_ENTRY_WARN_CHARS} 文字を超過"
                        )

                    instructions = q_entry.get("instructions")
                    if not isinstance(instructions, str) or not instructions.strip():
                        f.error(f".agents/invariants.json: `{q_name}` の instructions が空または不正")
                        instructions_str = ""
                    else:
                        instructions_str = instructions

                    criteria = q_entry.get("criteria")
                    true_desc_str = ""
                    false_desc_str = ""
                    if not isinstance(criteria, dict):
                        f.error(f".agents/invariants.json: `{q_name}` の criteria が欠落または不正")
                    else:
                        true_desc = criteria.get("true_description")
                        false_desc = criteria.get("false_description")
                        if not isinstance(true_desc, str) or not true_desc.strip():
                            f.error(
                                f".agents/invariants.json: `{q_name}` の criteria.true_description が空または不正"
                            )
                        else:
                            true_desc_str = true_desc
                        if not isinstance(false_desc, str) or not false_desc.strip():
                            f.error(
                                f".agents/invariants.json: `{q_name}` の criteria.false_description が空または不正"
                            )
                        else:
                            false_desc_str = false_desc

                    has_threshold = "threshold" in q_entry
                    has_warn_threshold = "warn_threshold" in q_entry
                    threshold_val: float | None = None
                    warn_threshold_val: float | None = None
                    threshold_invalid = False
                    warn_invalid = False
                    if has_threshold:
                        raw_threshold = q_entry["threshold"]
                        if not _is_valid_threshold_number(raw_threshold):
                            f.error(
                                f".agents/invariants.json: `{q_name}` の threshold が有効な数値ではない"
                            )
                            threshold_invalid = True
                        else:
                            threshold_val = float(raw_threshold)
                            if not (0.0 < threshold_val <= 1.0):
                                f.error(
                                    f".agents/invariants.json: `{q_name}` の threshold={threshold_val} が"
                                    "有効範囲 (0.0, 1.0] 外"
                                )
                                threshold_invalid = True
                    if has_warn_threshold:
                        raw_warn = q_entry["warn_threshold"]
                        if not _is_valid_threshold_number(raw_warn):
                            f.error(
                                f".agents/invariants.json: `{q_name}` の warn_threshold が有効な数値ではない"
                            )
                            warn_invalid = True
                        else:
                            warn_threshold_val = float(raw_warn)
                            if not (0.0 < warn_threshold_val < 1.0):
                                f.error(
                                    f".agents/invariants.json: `{q_name}` の warn_threshold={warn_threshold_val} が"
                                    "有効範囲 (0.0, 1.0) 外"
                                )
                                warn_invalid = True
                    if (
                        not threshold_invalid
                        and not warn_invalid
                        and (has_threshold or has_warn_threshold)
                    ):
                        eff_threshold = (
                            threshold_val
                            if threshold_val is not None
                            else DEFAULT_INVARIANT_THRESHOLD
                        )
                        eff_warn = (
                            warn_threshold_val
                            if warn_threshold_val is not None
                            else DEFAULT_INVARIANT_WARN_THRESHOLD
                        )
                        if not (eff_warn < eff_threshold):
                            f.error(
                                f".agents/invariants.json: `{q_name}` は 0.0 < warn_threshold < threshold <= 1.0 "
                                f"を満たす必要がある（実効 warn_threshold={eff_warn}, threshold={eff_threshold}）"
                            )

                    if instructions_str and true_desc_str and (
                        _INVARIANT_NOT_REMOVED_RE.search(instructions_str)
                        or _INVARIANT_NOT_REMOVED_RE.search(true_desc_str)
                    ):
                        has_except_i = bool(_INVARIANT_EXCEPT_RE.search(instructions_str))
                        has_except_t = bool(_INVARIANT_EXCEPT_RE.search(true_desc_str))
                        if q_name not in LEGACY_NO_EXCEPT_INVARIANT_KEYS:
                            if not has_except_i or not has_except_t:
                                f.error(
                                    f".agents/invariants.json: `{q_name}` は削除行除外を記述しているが "
                                    "instructions / criteria.true_description の双方に EXCEPT 削除例外が揃っていない"
                                )
                        elif has_except_i and has_except_t:
                            f.warn(
                                f".agents/invariants.json: `{q_name}` は両側 EXCEPT を備えたため "
                                "LEGACY_NO_EXCEPT_INVARIANT_KEYS から除外可能"
                            )
                    if (
                        false_desc_str
                        and _INVARIANT_NOT_REMOVED_RE.search(false_desc_str)
                        and not _INVARIANT_FALSE_DESC_EXCEPT_RE.search(false_desc_str)
                    ):
                        f.error(
                            f".agents/invariants.json: `{q_name}` の criteria.false_description に "
                            "EXCEPT 削除例外を伴わない削除行除外がある"
                        )

                    globs = q_entry.get("path_globs")
                    if not isinstance(globs, list) or not globs:
                        f.error(f".agents/invariants.json: `{q_name}` に path_globs が無い")
                        continue
                    matched_rs = False
                    matched_rs_paths: set[str] = set()
                    for pattern in globs:
                        if not isinstance(pattern, str) or not pattern:
                            f.error(f".agents/invariants.json: `{q_name}` に不正な path_globs 要素がある")
                            continue
                        matched_files = [p for p in root.glob(pattern) if p.is_file()]
                        if not matched_files:
                            f.error(
                                f".agents/invariants.json: `{q_name}` の path_globs `{pattern}` に一致する実ファイルが無い"
                            )
                        else:
                            for p in matched_files:
                                if p.suffix == ".rs":
                                    matched_rs = True
                                    matched_rs_paths.add(p.relative_to(root).as_posix())

                    if matched_rs:
                        if rust_index is None:
                            rust_index = RustSymbolIndex.from_root(root)
                        checked_rust_invariants += 1
                        invariant_texts = [instructions_str, true_desc_str, false_desc_str]
                        ref_count, ident_errors = check_invariant_rust_identifiers(
                            q_name,
                            invariant_texts,
                            rust_index,
                        )
                        checked_rust_refs += ref_count
                        for ident_err in ident_errors:
                            f.error(ident_err)
                        # 非修飾 snake_case() は誤検知率確認のため WARN 先行で補助検出する
                        # （Rust メソッド名は原則 Type::member または file.rs::Symbol で修飾する）
                        for uq_warn in check_invariant_unqualified_rust_calls(
                            q_name,
                            invariant_texts,
                            rust_index,
                            frozenset(matched_rs_paths),
                        ):
                            f.warn(uq_warn)

    # 4. AGENTS.md の肥大化・単一箇条書き長・禁止定型文チェック
    agents_md = root / "AGENTS.md"
    agents_bytes: int | None = None
    if not agents_md.is_file():
        f.error("AGENTS.md が見つからない")
    else:
        raw_agents = agents_md.read_bytes()
        agents_bytes = len(raw_agents)
        if agents_bytes > AGENTS_MD_MAX_BYTES:
            f.error(
                f"AGENTS.md が {agents_bytes} B で上限 {AGENTS_MD_MAX_BYTES} B を超過"
            )
        try:
            agents_text = raw_agents.decode("utf-8")
        except UnicodeDecodeError as e:
            f.error(f"AGENTS.md: UTF-8 デコードに失敗（{e}）")
        else:
            for start_line, bullet_text in _iter_markdown_bullets(agents_text):
                if len(bullet_text) > AGENTS_MD_MAX_BULLET_CHARS:
                    f.error(
                        f"AGENTS.md:{start_line}: 箇条書きが {len(bullet_text)} 文字で"
                        f"上限 {AGENTS_MD_MAX_BULLET_CHARS} 文字を超過"
                    )
            for phrase in AGENTS_MD_FORBIDDEN_PHRASES:
                if phrase in agents_text:
                    f.error(
                        f"AGENTS.md: 禁止定型文 `{phrase}` を検出"
                        "（詳細不変条件は .agents/invariants.json 側へ分離してください）"
                    )

    # 5. .gitignore のディレクトリ除外エントリ ↔ SKIP_DIR_NAMES の整合
    gitignore_path = root / ".gitignore"
    checked_gitignore_dirs = 0
    if not gitignore_path.is_file():
        f.error(".gitignore が見つからない")
    else:
        try:
            gitignore_text = read_text(gitignore_path)
        except UnicodeDecodeError as e:
            f.error(f".gitignore: UTF-8 デコードに失敗（{e}）")
        else:
            for line_no, display_name, parts in _extract_gitignore_dir_entries(gitignore_text):
                checked_gitignore_dirs += 1
                if not any(part in SKIP_DIR_NAMES for part in parts):
                    f.error(
                        f".gitignore:{line_no}: ディレクトリ除外 `{display_name}` が "
                        "scripts/_consistency/docs_and_syntax.py の SKIP_DIR_NAMES に未登録"
                    )

    if f.worst() != ERROR:
        rust_summary = (
            f"（Rust {checked_rust_invariants} 件 / 参照 {checked_rust_refs} 件）"
            if checked_rust_invariants
            else ""
        )
        f.ok(
            f"スキル {len(skill_files)} 件（参照 {checked_skill_refs} 件）・"
            f"scripts 一覧 {len(actual_scripts)} 件・"
            f"invariants {checked_invariants} 件{rust_summary}・"
            f"AGENTS.md ({agents_bytes} B)・"
            f".gitignore 除外 {checked_gitignore_dirs} 件が整合"
        )
    return f
