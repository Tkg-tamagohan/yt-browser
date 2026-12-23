"""C-01 (gpui-i18n): GPUI i18n（JA_MESSAGES / EN_MESSAGES ↔ crates/ytb-gpui/src/）整合検査。"""

from __future__ import annotations

import re
from pathlib import Path

from .model import Findings, OK, ROOT, iter_files, read_text
from .rust_lex import (
    _blank_rust_comments_and_strings,
    _decode_rust_string_literal,
    _skip_rust_raw_string,
    _strip_rust_tests_masked,
    find_call_open_paren,
)

_GPUI_I18N_CALL_RE = re.compile(r"\b(t|t_fmt)\b")
_GPUI_PLACEHOLDER_NAME_RE = re.compile(r"^[A-Za-z0-9_]+$")
_GPUI_IDENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_GPUI_MASK_STR_RE = re.compile(r'"[^"]*"')
_GPUI_MASK_BLOCK_TAIL_LIT_RE = re.compile(r'(?:[\{;\}])\s*("[^"]*")\s*(?=\})')
_GPUI_MASK_MATCH_ARROW_LIT_RE = re.compile(r'=>\s*("[^"]*")(?=\s*(?:,|\}|$))')
_GPUI_MASK_RETURN_LIT_RE = re.compile(r'\breturn\s+("[^"]*")\s*;')
_GPUI_KEY_FN_RE = re.compile(
    r"\bfn\s+(?:label_key|[A-Za-z0-9_]+_key)\s*\([^)]*\)\s*->\s*&'static\s+str\s*\{"
)
_GPUI_LABEL_KEY_FIELD_RE = re.compile(
    r'(?<![A-Za-z0-9_])label_key\s*:\s*("[^"]*")'
)
_GPUI_ACTION_LABEL_KEY_RE = re.compile(
    r'(?<![A-Za-z0-9_])action_label_key\s*:\s*Some\(\s*("[^"]*")\s*\)'
)


def _extract_gpui_placeholders(template: str) -> tuple[set[str], list[str]]:
    """`i18n/mod.rs::format_placeholders`（旧 `i18n.rs`）と同じ走査規則で `{...}` を抽出・検証する。

    戻り値は `(有効なプレースホルダ名集合, 不正構文一覧)`。
    """
    valid: set[str] = set()
    invalid: list[str] = []
    rest = template
    while True:
        open_idx = rest.find("{")
        if open_idx < 0:
            break
        after_open = rest[open_idx + 1 :]
        close_idx = after_open.find("}")
        if close_idx < 0:
            invalid.append("未閉鎖の '{'")
            break
        name = after_open[:close_idx]
        if _GPUI_PLACEHOLDER_NAME_RE.fullmatch(name):
            valid.add(name)
        else:
            invalid.append(f"{{{name}}}")
        rest = after_open[close_idx + 1 :]
    return valid, invalid


def _split_masked_call_arg_spans(code: str, open_paren: int) -> list[tuple[int, int]]:
    """空白化済み Rust マスク `code` 上で呼び出し引数の `(start, end)` スパン一覧を返す。"""
    spans: list[tuple[int, int]] = []
    depth = 1
    start = open_paren + 1
    i = start
    n = len(code)
    while i < n:
        c = code[i]
        if c == '"':
            q = code.find('"', i + 1)
            i = n if q < 0 else q + 1
            continue
        if c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
            if depth == 0:
                spans.append((start, i))
                return spans
        elif c == "," and depth == 1:
            spans.append((start, i))
            start = i + 1
        i += 1
    return spans


def _find_rust_matching_delim(
    text: str, open_idx: int, open_ch: str, close_ch: str
) -> int | None:
    """Rust コード（生コードまたは空白化マスク）上で `open_idx` に対応する閉じ括弧位置を返す。"""
    depth = 0
    i = open_idx
    n = len(text)
    while i < n:
        c = text[i]
        if c in "rbc":
            raw_end = _skip_rust_raw_string(text, i)
            if raw_end is not None:
                i = raw_end
                continue
        if c == '"':
            i += 1
            while i < n:
                if text[i] == "\\" and i + 1 < n:
                    i += 2
                    continue
                if text[i] == '"':
                    i += 1
                    break
                i += 1
            continue
        if c == "'":
            if i + 2 < n and text[i + 2] == "'" and text[i + 1] != "\\":
                i += 3
                continue
            if i + 3 < n and text[i + 1] == "\\" and text[i + 3] == "'":
                i += 4
                continue
            i += 1
            continue
        if c == open_ch:
            depth += 1
        elif c == close_ch:
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return None


def _parse_gpui_message_table(
    code: str, raw: str, const_name: str
) -> list[tuple[str, str]] | None:
    """i18n 辞書ファイルの空白化マスク `code` と原本 `raw` から `(key, value)` 一覧を抽出する。"""
    m = re.search(rf"\bconst\s+{re.escape(const_name)}\b[^=]*=\s*&\s*\[", code)
    if not m:
        return None
    open_bracket = m.end() - 1
    close_bracket = _find_rust_matching_delim(code, open_bracket, "[", "]")
    if close_bracket is None:
        return None

    entries: list[tuple[str, str]] = []
    i = open_bracket + 1
    while i < close_bracket:
        open_paren = code.find("(", i, close_bracket)
        if open_paren < 0:
            break
        close_paren = _find_rust_matching_delim(code, open_paren, "(", ")")
        if close_paren is None or close_paren >= close_bracket:
            break
        lits = list(_GPUI_MASK_STR_RE.finditer(code, open_paren + 1, close_paren))
        if len(lits) >= 2:
            key = _decode_rust_string_literal(raw[lits[0].start() : lits[0].end()])
            val = _decode_rust_string_literal(raw[lits[1].start() : lits[1].end()])
            if key is not None and val is not None:
                entries.append((key, val))
        i = close_paren + 1
    return entries


def _is_gpui_i18n_call(text: str, ident_start: int) -> bool:
    """`t` / `t_fmt` が自由関数または `i18n::` 修飾呼び出しか判定する。"""
    j = ident_start - 1
    while j >= 0 and text[j].isspace():
        j -= 1
    if j < 0:
        return True
    if text[j] == ".":
        return False
    if j >= 1 and text[j - 1 : j + 1] == "::":
        prefix = text[: j - 1]
        return bool(
            re.search(
                r"(?:^|[^A-Za-z0-9_:])(?:(?:crate|super|self)\s*::\s*)*i18n\s*$",
                prefix,
            )
        )
    if text[j].isalnum() or text[j] == "_":
        k = j
        while k >= 0 and (text[k].isalnum() or text[k] == "_"):
            k -= 1
        if text[k + 1 : j + 1] in ("fn", "struct", "enum", "trait", "type", "mod"):
            return False
    return True


def _decode_single_masked_literal(
    code: str, raw: str, start: int, end: int
) -> str | None:
    """`code[start:end]` が空白を除いて単一の文字列リテラルなら `raw` からデコードする。"""
    s, e = start, end
    while s < e and code[s].isspace():
        s += 1
    while e > s and code[e - 1].isspace():
        e -= 1
    if s >= e:
        return None
    if _GPUI_MASK_STR_RE.fullmatch(code, s, e) is None:
        return None
    return _decode_rust_string_literal(raw[s:e])


def _extract_gpui_branch_keys_masked(
    code: str, raw: str, start: int, end: int
) -> list[str]:
    """空白化マスク `code[start:end]` が `if` / `match` 分岐式なら返却リテラルを `raw` から抽出する。"""
    if not re.match(r"^\s*(?:if|match)\b", code[start:end]):
        return []
    found: list[tuple[int, str]] = []
    seen_spans: set[tuple[int, int]] = set()
    for pattern in (_GPUI_MASK_BLOCK_TAIL_LIT_RE, _GPUI_MASK_MATCH_ARROW_LIT_RE):
        for m in pattern.finditer(code, start, end):
            span = m.span(1)
            if span in seen_spans:
                continue
            seen_spans.add(span)
            decoded = _decode_rust_string_literal(raw[span[0] : span[1]])
            if decoded is not None:
                found.append((span[0], decoded))
    found.sort(key=lambda item: item[0])
    return [key for _, key in found]


def _is_rust_pos_visible_at(code: str, start: int, end: int) -> bool:
    """空白化マスク `code` 上で `start` の宣言が `end` の位置で字句スコープ上可視か判定する。"""
    depth = 0
    i = start
    while i < end:
        c = code[i]
        if c == '"':
            q = code.find('"', i + 1, end)
            if q < 0:
                break
            i = q + 1
            continue
        if c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth < 0:
                return False
        i += 1
    return True


def _extract_rust_stmt_rhs_span(
    code: str, rhs_start: int, limit: int
) -> tuple[int, int] | None:
    """空白化マスク `code` 上で `rhs_start` からトップレベル `;` までの右辺スパンを返す。"""
    depth = 0
    i = rhs_start
    while i < limit:
        c = code[i]
        if c == '"':
            q = code.find('"', i + 1, limit)
            if q < 0:
                return None
            i = q + 1
            continue
        if c in "([{":
            depth += 1
        elif c in ")]}":
            if depth == 0:
                return None
            depth -= 1
        elif c == ";" and depth == 0:
            return (rhs_start, i)
        i += 1
    return None


def _resolve_local_let_key_expr(
    code: str, raw: str, call_start: int, ident: str
) -> list[str]:
    """呼び出し位置より手前で可視な直近 `let <ident> = ...;` 束縛から静的キー候補を解決する。"""
    pat = re.compile(
        rf"\blet\s+(?:mut\s+)?{re.escape(ident)}(?:\s*:\s*[^=;]+)?\s*="
    )
    matches = list(pat.finditer(code, 0, call_start))
    for m in reversed(matches):
        if not _is_rust_pos_visible_at(code, m.start(), call_start):
            continue
        rhs_span = _extract_rust_stmt_rhs_span(code, m.end(), call_start)
        if rhs_span is None:
            return []
        single = _decode_single_masked_literal(code, raw, rhs_span[0], rhs_span[1])
        if single is not None:
            return [single]
        return _extract_gpui_branch_keys_masked(code, raw, rhs_span[0], rhs_span[1])
    return []


def _extract_t_fmt_arg_names(arg_expr: str) -> set[str] | None:
    """`t_fmt` の第 3 引数が明示配列リテラル `&[("name", ...)]` なら名集合を返す。"""
    masked = _blank_rust_comments_and_strings(arg_expr)
    if len(masked) != len(arg_expr):
        return None
    m = re.match(r"^\s*&\s*\[([\s\S]*)\]\s*$", masked)
    if not m:
        return None
    inner_start, inner_end = m.span(1)
    if not masked[inner_start:inner_end].strip():
        return set()
    wrapped_mask = "(" + masked[inner_start:inner_end] + ")"
    wrapped_raw = "(" + arg_expr[inner_start:inner_end] + ")"
    elem_spans = _split_masked_call_arg_spans(wrapped_mask, 0)
    names: set[str] = set()
    for es, ee in elem_spans:
        s, e = es, ee
        while s < e and wrapped_mask[s].isspace():
            s += 1
        while e > s and wrapped_mask[e - 1].isspace():
            e -= 1
        if s >= e:
            continue
        if not (wrapped_mask[s] == "(" and wrapped_mask[e - 1] == ")"):
            return None
        pair_spans = _split_masked_call_arg_spans(wrapped_mask, s)
        if pair_spans and not wrapped_mask[pair_spans[-1][0] : pair_spans[-1][1]].strip():
            pair_spans = pair_spans[:-1]
        if len(pair_spans) != 2:
            return None
        if not wrapped_mask[pair_spans[1][0] : pair_spans[1][1]].strip():
            return None
        key_name = _decode_single_masked_literal(
            wrapped_mask, wrapped_raw, pair_spans[0][0], pair_spans[0][1]
        )
        if key_name is None:
            return None
        names.add(key_name)
    return names


def check_gpui_i18n(root: Path = ROOT) -> Findings:
    """GPUI 側 i18n 辞書整合と未定義キー・`t_fmt` プレースホルダ不整合を検査する。"""
    f = Findings([])
    gpui_src = root / "crates" / "ytb-gpui" / "src"
    i18n_dir = gpui_src / "i18n"
    i18n_mod = i18n_dir / "mod.rs"
    i18n_ja = i18n_dir / "ja.rs"
    i18n_en = i18n_dir / "en.rs"
    i18n_rs = gpui_src / "i18n.rs"

    has_split_files = i18n_mod.is_file() or i18n_ja.is_file() or i18n_en.is_file()
    if has_split_files and i18n_rs.is_file():
        f.error(
            f"GPUI i18n 定義が分割ディレクトリ ({i18n_dir}) と単一ファイル ({i18n_rs}) の両方に存在する"
        )
        return f

    if has_split_files:
        missing = [p for p in (i18n_mod, i18n_ja, i18n_en) if not p.is_file()]
        if missing:
            missing_list = ", ".join(str(p) for p in missing)
            f.error(f"GPUI i18n 定義ファイルが見つからない: {missing_list}")
            return f
        ja_raw = read_text(i18n_ja)
        ja_code = _strip_rust_tests_masked(ja_raw)
        en_raw = read_text(i18n_en)
        en_code = _strip_rust_tests_masked(en_raw)
        ja_label = "crates/ytb-gpui/src/i18n/ja.rs"
        en_label = "crates/ytb-gpui/src/i18n/en.rs"
        i18n_skip_paths = {i18n_mod, i18n_ja, i18n_en}
    elif i18n_rs.is_file():
        i18n_raw = read_text(i18n_rs)
        i18n_code = _strip_rust_tests_masked(i18n_raw)
        ja_raw, ja_code = i18n_raw, i18n_code
        en_raw, en_code = i18n_raw, i18n_code
        ja_label = "crates/ytb-gpui/src/i18n.rs"
        en_label = "crates/ytb-gpui/src/i18n.rs"
        i18n_skip_paths = {i18n_rs}
    else:
        f.error(
            f"GPUI i18n 定義ファイルが見つからない: {i18n_dir}/{{mod.rs, ja.rs, en.rs}} または {i18n_rs}"
        )
        return f

    ja_entries = _parse_gpui_message_table(ja_code, ja_raw, "JA_MESSAGES")
    en_entries = _parse_gpui_message_table(en_code, en_raw, "EN_MESSAGES")
    if not ja_entries:
        f.error(f"{ja_label} の JA_MESSAGES からキーを抽出できない")
        return f
    if not en_entries:
        f.error(f"{en_label} の EN_MESSAGES からキーを抽出できない")
        return f

    ja_map: dict[str, str] = {}
    ja_dups: set[str] = set()
    for k, v in ja_entries:
        if k in ja_map:
            ja_dups.add(k)
        else:
            ja_map[k] = v
    for k in sorted(ja_dups):
        f.error(f"JA_MESSAGES に重複キー `{k}` がある")

    en_map: dict[str, str] = {}
    en_dups: set[str] = set()
    for k, v in en_entries:
        if k in en_map:
            en_dups.add(k)
        else:
            en_map[k] = v
    for k in sorted(en_dups):
        f.error(f"EN_MESSAGES に重複キー `{k}` がある")

    ja_keys = set(ja_map.keys())
    en_keys = set(en_map.keys())
    for k in sorted(ja_keys - en_keys):
        f.error(f"キー `{k}` が JA_MESSAGES にあるが EN_MESSAGES に無い")
    for k in sorted(en_keys - ja_keys):
        f.error(f"キー `{k}` が EN_MESSAGES にあるが JA_MESSAGES に無い")

    ja_placeholders: dict[str, set[str]] = {}
    for k in sorted(ja_keys & en_keys):
        ja_ph, ja_bad = _extract_gpui_placeholders(ja_map[k])
        en_ph, en_bad = _extract_gpui_placeholders(en_map[k])
        if ja_bad:
            f.error(
                f"JA_MESSAGES のキー `{k}` に不正なプレースホルダ構文がある: {ja_bad}"
            )
        if en_bad:
            f.error(
                f"EN_MESSAGES のキー `{k}` に不正なプレースホルダ構文がある: {en_bad}"
            )
        ja_placeholders[k] = ja_ph
        if ja_ph != en_ph:
            f.error(
                f"キー `{k}` のプレースホルダが JA/EN で不一致: "
                f"JA={sorted(ja_ph)}, EN={sorted(en_ph)}"
            )

    valid_keys = ja_keys & en_keys
    checked_refs = 0

    for path in iter_files(gpui_src, (".rs",)):
        if path in i18n_skip_paths:
            continue
        rel = (
            path.relative_to(root).as_posix()
            if path.is_relative_to(root)
            else str(path)
        )
        raw = read_text(path)
        code = _strip_rust_tests_masked(raw)
        if len(code) != len(raw):
            continue
        file_refs: list[tuple[int, str]] = []
        seen_ref_keys: set[tuple[int, str]] = set()

        def record_ref(offset: int, key: str) -> None:
            line_no = code.count("\n", 0, offset) + 1
            entry = (line_no, key)
            if entry not in seen_ref_keys:
                seen_ref_keys.add(entry)
                file_refs.append(entry)

        # 1. 直接呼び出し t(...) / t_fmt(...) とプレースホルダ整合
        for m in _GPUI_I18N_CALL_RE.finditer(code):
            if not _is_gpui_i18n_call(code, m.start()):
                continue
            open_paren = find_call_open_paren(code, m.end(), rust=True)
            if open_paren is None:
                continue
            arg_spans = _split_masked_call_arg_spans(code, open_paren)
            if len(arg_spans) < 2:
                continue
            fn_name = m.group(1)
            a1_s, a1_e = arg_spans[1]
            single_key = _decode_single_masked_literal(code, raw, a1_s, a1_e)
            resolved_keys: list[str]
            if single_key is not None:
                resolved_keys = [single_key]
            else:
                branch_keys = _extract_gpui_branch_keys_masked(code, raw, a1_s, a1_e)
                if branch_keys:
                    resolved_keys = branch_keys
                else:
                    ident_candidate = code[a1_s:a1_e].strip()
                    if _GPUI_IDENT_RE.fullmatch(ident_candidate):
                        resolved_keys = _resolve_local_let_key_expr(
                            code, raw, m.start(), ident_candidate
                        )
                    else:
                        resolved_keys = []

            for k in resolved_keys:
                record_ref(m.start(), k)

            line_no = code.count("\n", 0, m.start()) + 1
            defined_resolved = [k for k in resolved_keys if k in ja_placeholders]
            if fn_name == "t":
                for k in defined_resolved:
                    expected = ja_placeholders[k]
                    if expected:
                        f.error(
                            f"{rel}:{line_no}: プレースホルダ {sorted(expected)} を持つキー "
                            f"`{k}` を t_fmt ではなく t で参照している"
                        )
            elif (
                fn_name == "t_fmt"
                and len(arg_spans) >= 3
                and resolved_keys
                and len(defined_resolved) == len(resolved_keys)
            ):
                a2_s, a2_e = arg_spans[2]
                provided = _extract_t_fmt_arg_names(raw[a2_s:a2_e])
                if provided is not None:
                    union_expected: set[str] = set()
                    for k in defined_resolved:
                        union_expected |= ja_placeholders[k]
                    missing = sorted(union_expected - provided)
                    extra = sorted(provided - union_expected)
                    if missing or extra:
                        key_label = (
                            f"`{defined_resolved[0]}`"
                            if len(defined_resolved) == 1
                            else "/".join(f"`{k}`" for k in defined_resolved)
                        )
                        details: list[str] = []
                        if missing:
                            details.append(f"不足={missing}")
                        if extra:
                            details.append(f"余剰={extra}")
                        f.error(
                            f"{rel}:{line_no}: t_fmt({key_label}) の "
                            f"プレースホルダが不整合（{', '.join(details)}）"
                        )

        # 2. 間接参照: fn *_key(...) -> &'static str { ... }（label_key 含む）
        for m in _GPUI_KEY_FN_RE.finditer(code):
            open_brace = m.end() - 1
            close_brace = _find_rust_matching_delim(code, open_brace, "{", "}")
            if close_brace is None:
                continue
            for pat, s_pos, e_pos in (
                (_GPUI_MASK_MATCH_ARROW_LIT_RE, open_brace + 1, close_brace),
                (_GPUI_MASK_BLOCK_TAIL_LIT_RE, open_brace, close_brace + 1),
                (_GPUI_MASK_RETURN_LIT_RE, open_brace + 1, close_brace),
            ):
                for lm in pat.finditer(code, s_pos, e_pos):
                    lit_s, lit_e = lm.span(1)
                    decoded = _decode_rust_string_literal(raw[lit_s:lit_e])
                    if decoded is not None:
                        record_ref(lit_s, decoded)

        # 3. 間接参照: label_key: "..." / action_label_key: Some("...")
        for pat in (_GPUI_LABEL_KEY_FIELD_RE, _GPUI_ACTION_LABEL_KEY_RE):
            for m in pat.finditer(code):
                lit_s, lit_e = m.span(1)
                decoded = _decode_rust_string_literal(raw[lit_s:lit_e])
                if decoded is not None:
                    record_ref(lit_s, decoded)

        checked_refs += len(file_refs)
        for line_no, key in file_refs:
            if key not in valid_keys:
                f.error(
                    f"{rel}:{line_no}: 未定義の GPUI i18n キー `{key}` を参照している"
                )

    if f.worst() == OK:
        f.ok(
            f"GPUI i18n: {len(ja_map)} 件の定義キーと {checked_refs} 件の参照が整合"
        )
    return f
