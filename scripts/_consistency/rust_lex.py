"""Rust 字句マスク・コメント除去・#[cfg(test)] ノード除去の共通基盤。"""

from __future__ import annotations

import re

from .rust_cfg import (
    _CFG_TRUE,
    _cfg_all,
    _cfg_any,
    _cfgs_compatible_non_test,
    _eval_cfg_non_test,
    _parse_rust_cfg_expr,
    _simplify_cfg_non_test,
    _unblank_rust_slice,
)

_RUST_CHAR_LIT_RE = re.compile(
    r"b?'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|[^'\n])|[^'\\\n])'"
)
_RUST_RAW_STR_RE = re.compile(r'(?:b|c)?r(#*)"')
_RUST_CFG_ATTR_START_RE = re.compile(r"#\s*\[\s*cfg\s*\(")
_RUST_CFG_HEAD_RE = re.compile(r"cfg\s*\(")
_RUST_CFG_ATTR_HEAD_RE = re.compile(r"cfg_attr\s*\(")
_RUST_MACRO_EXPORT_ATTR_RE = re.compile(r"macro_export(?:\s*\(.*\))?\Z", re.DOTALL)
_RUST_IDENT_RE = re.compile(r"[^\W\d]\w*")
_RUST_RAW_OR_IDENT_RE = re.compile(r"(?:r#)?[^\W\d]\w*")


def _is_ident_char(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def _blank_rust_comments_and_strings(text: str) -> str:
    """Rust ソースのコメントを空白化し、文字列/文字リテラルは引用符のみ残して中身を行数維持で空白化する。"""
    out: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        # 行コメント // ...
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue
        # ブロックコメント /* ... */（ネスト対応）
        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            depth = 1
            out.extend((" ", " "))
            i += 2
            while i < n and depth > 0:
                if text[i : i + 2] == "/*":
                    depth += 1
                    out.extend((" ", " "))
                    i += 2
                elif text[i : i + 2] == "*/":
                    depth -= 1
                    out.extend((" ", " "))
                    i += 2
                else:
                    out.append("\n" if text[i] == "\n" else " ")
                    i += 1
            continue
        # raw 文字列 (b|c)?r#*"..."#*
        if (
            ch in ("r", "b", "c")
            and (i == 0 or not _is_ident_char(text[i - 1]))
        ):
            raw_m = _RUST_RAW_STR_RE.match(text, i)
            if raw_m is not None:
                closer = '"' + "#" * len(raw_m.group(1))
                end_pos = text.find(closer, raw_m.end())
                limit = n if end_pos < 0 else end_pos + len(closer)
                if limit - i >= 2 and end_pos >= 0:
                    out.append('"')
                    for k in range(i + 1, limit - 1):
                        out.append("\n" if text[k] == "\n" else " ")
                    out.append('"')
                else:
                    for k in range(i, limit):
                        out.append("\n" if text[k] == "\n" else " ")
                i = limit
                continue
        # byte / C / 通常文字列
        if ch == '"' or (
            ch in ("b", "c")
            and i + 1 < n
            and text[i + 1] == '"'
            and (i == 0 or not _is_ident_char(text[i - 1]))
        ):
            lit_start = i
            start = i if ch == '"' else i + 1
            i = start + 1
            closed = False
            while i < n:
                c2 = text[i]
                if c2 == "\\":
                    i += 2 if i + 1 < n else 1
                    continue
                i += 1
                if c2 == '"':
                    closed = True
                    break
            if closed and i - lit_start >= 2:
                out.append('"')
                for k in range(lit_start + 1, i - 1):
                    out.append("\n" if text[k] == "\n" else " ")
                out.append('"')
            else:
                for k in range(lit_start, i):
                    out.append("\n" if text[k] == "\n" else " ")
            continue
        # 文字リテラル ('x', '"', '\u{...}', b'x')。ライフタイム ('a) は維持する
        if ch == "'" or (
            ch == "b"
            and i + 1 < n
            and text[i + 1] == "'"
            and (i == 0 or not _is_ident_char(text[i - 1]))
        ):
            char_m = _RUST_CHAR_LIT_RE.match(text, i)
            if char_m is not None:
                span = char_m.end() - i
                if span >= 2:
                    out.append("'")
                    out.extend(" " for _ in range(span - 2))
                    out.append("'")
                else:
                    out.extend(" " for _ in range(span))
                i = char_m.end()
                continue
        out.append(ch)
        i += 1
    return "".join(out)


def _match_rust_angle_bracket(text: str, start: int) -> int | None:
    """`start` の `<` に対応するジェネリクスの閉じ `>` の直後位置を返す。"""
    n = len(text)
    angle_depth = 1
    paren_depth = 0
    bracket_depth = 0
    brace_depth = 0
    k = start + 1
    while k < n:
        c = text[k]
        if c == "(":
            paren_depth += 1
        elif c == ")":
            if paren_depth == 0:
                return None
            paren_depth -= 1
        elif c == "[":
            bracket_depth += 1
        elif c == "]":
            if bracket_depth == 0:
                return None
            bracket_depth -= 1
        elif c == "{":
            brace_depth += 1
        elif c == "}":
            if brace_depth == 0:
                return None
            brace_depth -= 1
        elif paren_depth == 0 and bracket_depth == 0 and brace_depth == 0:
            two = text[k : k + 2]
            if two in ("->", "=>", "<=", "<<"):
                k += 2
                continue
            if c == ";":
                return None
            if c == "<":
                angle_depth += 1
            elif c == ">":
                angle_depth -= 1
                if angle_depth == 0:
                    return k + 1
        k += 1
    return None


def _skip_rust_balanced(
    text: str, pos: int, open_ch: str, close_ch: str
) -> int:
    """`pos` の `open_ch` に対応する `close_ch` の直後位置を返す。"""
    n = len(text)
    if pos >= n or text[pos] != open_ch:
        return pos
    depth = 1
    p = pos + 1
    while p < n and depth > 0:
        c = text[p]
        if c == open_ch:
            depth += 1
        elif c == close_ch:
            depth -= 1
        p += 1
    return p


def _skip_rust_label(text: str, pos: int) -> int:
    """`'label:`（または `'r#label:`）があればその直後の非空白位置を返す。"""
    n = len(text)
    if pos >= n or text[pos] != "'":
        return pos
    lbl_m = _RUST_RAW_OR_IDENT_RE.match(text, pos + 1)
    if lbl_m is None:
        return pos
    after_lbl = lbl_m.end()
    while after_lbl < n and text[after_lbl].isspace():
        after_lbl += 1
    if (
        after_lbl < n
        and text[after_lbl] == ":"
        and text[after_lbl : after_lbl + 2] != "::"
    ):
        p = after_lbl + 1
        while p < n and text[p].isspace():
            p += 1
        return p
    return pos


def _skip_rust_abi_string(text: str, pos: int) -> int:
    """Rust の文字列リテラル（通常文字列・raw 文字列・空白化済み引用符）を読み飛ばす。"""
    n = len(text)
    if pos >= n:
        return pos
    if text[pos] == '"':
        p = pos + 1
        while p < n:
            if text[p] == "\\":
                p += 2 if p + 1 < n else 1
                continue
            if text[p] == '"':
                return p + 1
            p += 1
        return n
    if text[pos] == "r":
        raw_m = _RUST_RAW_STR_RE.match(text, pos)
        if raw_m is not None:
            closer = '"' + "#" * len(raw_m.group(1))
            end_pos = text.find(closer, raw_m.end())
            return n if end_pos < 0 else end_pos + len(closer)
    return pos


def _skip_rust_item_modifiers(
    text: str, pos: int, *, in_extern_block: bool = False
) -> tuple[int, bool, bool]:
    """Rust アイテム修飾子（`default`/`const`/`async`/`unsafe`/`safe`/`extern ["ABI"]`）を読み飛ばす。

    戻り値: `(修飾子直後の位置, saw_const, saw_extern)`
    """
    n = len(text)
    p = pos
    saw_const = False
    saw_extern = False
    while p < n:
        while p < n and text[p].isspace():
            p += 1
        m = _RUST_IDENT_RE.match(text, p)
        if m is None:
            break
        w = m.group(0)
        if w in ("default", "const", "async", "unsafe", "extern"):
            if w == "const":
                saw_const = True
            elif w == "extern":
                saw_extern = True
            p = m.end()
            while p < n and text[p].isspace():
                p += 1
            if w == "extern":
                after_abi = _skip_rust_abi_string(text, p)
                if after_abi != p:
                    p = after_abi
                    while p < n and text[p].isspace():
                        p += 1
            continue
        if w == "safe":
            after_safe = m.end()
            while after_safe < n and text[after_safe].isspace():
                after_safe += 1
            nxt_m = _RUST_IDENT_RE.match(text, after_safe)
            if in_extern_block or (
                nxt_m is not None and nxt_m.group(0) in ("fn", "static")
            ):
                p = after_safe
                continue
        break
    return p, saw_const, saw_extern


def _scan_rust_number_literal(text: str, pos: int) -> int:
    """`pos` から始まる Rust の整数・浮動小数点リテラル（末尾 `.` 含む）の直後位置を返す。"""
    n = len(text)
    p = pos
    if p >= n or not text[p].isdigit():
        return pos
    # 基数接頭辞 0x / 0b / 0o は小数点を持たない
    if text[p] == "0" and p + 1 < n and text[p + 1] in "xXbBoO":
        p += 2
        while p < n and (text[p].isalnum() or text[p] == "_"):
            p += 1
        return p
    # 10 進整数部
    while p < n and (text[p].isdigit() or text[p] == "_"):
        p += 1
    # 小数点部: `1.5`, `1.5e-3_f64`, または末尾ドットの `1.`（`..`・識別子直前を除く）
    if p < n and text[p] == ".":
        nxt = text[p + 1] if p + 1 < n else ""
        if nxt.isdigit():
            p += 1
            while p < n and (text[p].isdigit() or text[p] == "_"):
                p += 1
            if p < n and text[p] in "eE":
                exp = p + 1
                if exp < n and text[exp] in "+-":
                    exp += 1
                if exp < n and (text[exp].isdigit() or text[exp] == "_"):
                    p = exp
                    while p < n and (text[p].isdigit() or text[p] == "_"):
                        p += 1
            while p < n and (text[p].isalnum() or text[p] == "_"):
                p += 1
            return p
        if nxt != "." and nxt != "_" and not nxt.isalpha():
            return p + 1
        return p
    # 小数点なし指数表記: `1e5`, `1e-5_f64`
    if p < n and text[p] in "eE":
        exp = p + 1
        if exp < n and text[exp] in "+-":
            exp += 1
        if exp < n and (text[exp].isdigit() or text[exp] == "_"):
            p = exp
            while p < n and (text[p].isdigit() or text[p] == "_"):
                p += 1
    # 型サフィックス（u8 / usize / f64 等）
    while p < n and (text[p].isalnum() or text[p] == "_"):
        p += 1
    return p


def _split_rust_attr_arg_spans(
    text: str, start: int, end: int
) -> list[tuple[int, int]]:
    """`text[start:end]` 内のカンマ区切り引数の `(開始位置, 終了位置)` を括弧・文字列を跨がず分割する。"""
    spans: list[tuple[int, int]] = []
    p_depth = 0
    b_depth = 0
    k_depth = 0
    seg_start = start
    i = start
    while i < end:
        ch = text[i]
        if ch in ('"', "r"):
            next_i = _skip_rust_abi_string(text, i)
            if next_i != i:
                i = min(next_i, end)
                continue
        if ch == "(":
            p_depth += 1
        elif ch == ")":
            p_depth = max(0, p_depth - 1)
        elif ch == "[":
            b_depth += 1
        elif ch == "]":
            b_depth = max(0, b_depth - 1)
        elif ch == "{":
            k_depth += 1
        elif ch == "}":
            k_depth = max(0, k_depth - 1)
        elif ch == "," and p_depth == 0 and b_depth == 0 and k_depth == 0:
            spans.append((seg_start, i))
            seg_start = i + 1
        i += 1
    spans.append((seg_start, end))
    return spans


def _split_rust_attr_args(text: str) -> list[str]:
    """Rust 属性括弧内のカンマ区切り引数を括弧・文字列を跨がず分割する。"""
    return [text[s:e] for s, e in _split_rust_attr_arg_spans(text, 0, len(text))]


def _match_rust_attr_paren_body(
    text: str, head_re: re.Pattern[str], start: int, end: int
) -> tuple[int, int] | None:
    """`text[start:end]` 全体が `head_re ... )` に一致すれば括弧内 `(inner_start, inner_end)` を返す。"""
    s = start
    while s < end and text[s].isspace():
        s += 1
    e = end
    while e > s and text[e - 1].isspace():
        e -= 1
    m = head_re.match(text, s)
    if m is None or m.end() > e:
        return None
    open_paren = m.end() - 1
    p = open_paren + 1
    depth = 1
    while p < e and depth > 0:
        ch = text[p]
        if ch in ('"', "r"):
            next_p = _skip_rust_abi_string(text, p)
            if next_p != p:
                p = min(next_p, e)
                continue
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        p += 1
    if depth != 0 or text[p:e].strip():
        return None
    return open_paren + 1, p - 1


def _attr_cfg_expr(
    cleaned: str,
    raw_source: str | None,
    body_start: int,
    body_end: int,
    *,
    base_offset: int = 0,
) -> tuple | None:
    """属性本文 `cleaned[body_start:body_end]` が `cfg(...)` なら簡約済み cfg AST を返す。"""
    inner = _match_rust_attr_paren_body(cleaned, _RUST_CFG_HEAD_RE, body_start, body_end)
    if inner is None:
        return None
    expr_str = _unblank_rust_slice(
        cleaned, raw_source, inner[0], inner[1], base_offset=base_offset
    )
    return _simplify_cfg_non_test(
        _parse_rust_cfg_expr(expr_str, from_raw=(raw_source is not None))
    )


def _attr_macro_export_cfg(
    cleaned: str,
    raw_source: str | None,
    body_start: int,
    body_end: int,
    *,
    base_offset: int = 0,
) -> tuple | None:
    """外側属性本文が非テスト構成で `macro_export` を付与する条件（cfg AST）を返す。付与不可なら None。"""
    body = cleaned[body_start:body_end].strip()
    if not body:
        return None
    if _RUST_MACRO_EXPORT_ATTR_RE.match(body) is not None:
        return _CFG_TRUE
    inner = _match_rust_attr_paren_body(
        cleaned, _RUST_CFG_ATTR_HEAD_RE, body_start, body_end
    )
    if inner is None:
        return None
    arg_spans = _split_rust_attr_arg_spans(cleaned, inner[0], inner[1])
    if len(arg_spans) < 2:
        return None
    pred_s, pred_e = arg_spans[0]
    pred_str = _unblank_rust_slice(
        cleaned, raw_source, pred_s, pred_e, base_offset=base_offset
    )
    pred_cfg = _simplify_cfg_non_test(
        _parse_rust_cfg_expr(pred_str, from_raw=(raw_source is not None))
    )
    if not _cfgs_compatible_non_test(pred_cfg, _CFG_TRUE):
        return None
    sub_cfgs: list[tuple] = []
    for arg_s, arg_e in arg_spans[1:]:
        sub = _attr_macro_export_cfg(
            cleaned, raw_source, arg_s, arg_e, base_offset=base_offset
        )
        if sub is not None:
            sub_cfgs.append(sub)
    if not sub_cfgs:
        return None
    combined = _simplify_cfg_non_test(_cfg_all((pred_cfg, _cfg_any(tuple(sub_cfgs)))))
    if not _cfgs_compatible_non_test(combined, _CFG_TRUE):
        return None
    return combined


def _attr_grants_macro_export(attr_body: str) -> bool:
    """外側属性本文が非テスト構成で `macro_export` を付与し得るか判定する。"""
    return _attr_macro_export_cfg(attr_body, attr_body, 0, len(attr_body)) is not None


def _classify_rust_annotated_node(text: str, start: int) -> str:
    """属性直後の Rust 構文ノードの終端種別を判定する。

    戻り値:
        "semi_only"     : `;` のみで終端する構文（use / type / static / const 値 / let 等）
        "brace_or_semi" : `{ ... }` または `;` で終端するアイテム・ブロック
        "brace_macro"   : `path! { ... }` の波括弧マクロ呼び出し
        "control_flow"  : `if` / `while` / `for` / `loop` / `match`・ラベル付きブロック（`else` 連鎖対応）
        "expr_or_field" : フィールド・バリアント・引数・match アーム・式文等
    """
    n = len(text)
    p = start

    def skip_ws(pos: int) -> int:
        while pos < n and text[pos].isspace():
            pos += 1
        return pos

    p = skip_ws(p)
    if p >= n:
        return "expr_or_field"
    if text[p] == "{":
        return "brace_or_semi"

    # ラベル付きブロック・ループ `'label: { ... }` / `'label: loop/while/for ...`
    after_label = _skip_rust_label(text, p)
    if after_label != p:
        if after_label < n and text[after_label] == "{":
            return "control_flow"
        lm = _RUST_IDENT_RE.match(text, after_label)
        if lm is not None and lm.group(0) in ("loop", "while", "for"):
            return "control_flow"

    # 可視性修飾子 pub / pub(...) をスキップ
    m = _RUST_IDENT_RE.match(text, p)
    if m is not None and m.group(0) == "pub":
        p2 = skip_ws(m.end())
        if p2 < n and text[p2] == "(":
            p2 = skip_ws(_skip_rust_balanced(text, p2, "(", ")"))
        p = p2

    p, saw_const, saw_extern = _skip_rust_item_modifiers(text, p)

    if p < n and text[p] == "{":
        return "brace_or_semi"

    m = _RUST_IDENT_RE.match(text, p)
    kw = m.group(0) if m is not None else ""
    after_kw = skip_ws(m.end()) if m is not None else p

    if kw == "fn":
        # 関数ポインタ型 `fn(i32)` と関数アイテム `fn name(...)` を区別する
        if _RUST_IDENT_RE.match(text, after_kw) is not None:
            return "brace_or_semi"
        return "expr_or_field"
    if kw in ("struct", "enum", "trait", "impl", "mod"):
        return "brace_or_semi"
    if kw == "union" and _RUST_IDENT_RE.match(text, after_kw) is not None:
        return "brace_or_semi"
    if kw == "macro_rules" and after_kw < n and text[after_kw] == "!":
        return "brace_or_semi"
    if kw in ("use", "type", "static", "let", "return", "break", "continue"):
        return "semi_only"
    if saw_const:
        return "semi_only"
    if saw_extern and kw == "crate":
        return "semi_only"
    if kw in ("if", "while", "for", "loop", "match"):
        return "control_flow"

    # パス付きまたは単独の波括弧マクロ呼び出し `[::] path (! { ... })` を識別する
    mp = skip_ws(start)
    if mp + 1 < n and text[mp : mp + 2] == "::":
        mp = skip_ws(mp + 2)
    seg = _RUST_RAW_OR_IDENT_RE.match(text, mp)
    if seg is not None:
        mp = skip_ws(seg.end())
        while mp + 1 < n and text[mp : mp + 2] == "::":
            mp = skip_ws(mp + 2)
            seg = _RUST_RAW_OR_IDENT_RE.match(text, mp)
            if seg is None:
                mp = -1
                break
            mp = skip_ws(seg.end())
        if mp >= 0 and mp < n and text[mp] == "!":
            mp = skip_ws(mp + 1)
            if mp < n and text[mp] == "{":
                return "brace_macro"
    return "expr_or_field"


def _find_rust_block_expr_end(text: str, start: int) -> int | None:
    """`start` がブロック式（`{}` / `if` / `match` / `loop` / `while` / `for`）で始まる場合、
    条件部やパターン内の `{ ... }` と本体ブロックを区別して式全体の直後位置を返す。"""
    n = len(text)

    def skip_ws(idx: int) -> int:
        while idx < n and text[idx].isspace():
            idx += 1
        return idx

    def skip_outer_attrs(idx: int) -> int:
        idx = skip_ws(idx)
        while idx < n and text[idx : idx + 2] == "#[":
            idx = skip_ws(_skip_rust_balanced(text, idx + 1, "[", "]"))
        return idx

    p = skip_outer_attrs(start)
    # 任意ラベル `'label:` をスキップ
    p = _skip_rust_label(text, p)

    # ブロック修飾子（const / async / move / unsafe / try / gen）をスキップ
    while p < n:
        m = _RUST_IDENT_RE.match(text, p)
        if m is None:
            break
        if m.group(0) in ("const", "async", "move", "unsafe", "try", "gen"):
            p = skip_ws(m.end())
            continue
        break

    if p >= n:
        return None
    if text[p] == "{":
        end = _skip_rust_balanced(text, p, "{", "}")
        return end if end > p and text[end - 1] == "}" else None

    kw_m = _RUST_IDENT_RE.match(text, p)
    if kw_m is None:
        return None
    kw = kw_m.group(0)
    if kw not in ("if", "match", "loop", "while", "for"):
        return None

    p = skip_ws(kw_m.end())
    if kw == "loop":
        p = skip_outer_attrs(p)
        if p >= n or text[p] != "{":
            return None
        end = _skip_rust_balanced(text, p, "{", "}")
        return end if end > p and text[end - 1] == "}" else None

    # `if` / `while` / `for` / `match` のヘッダ部（条件式・パターン・イテレータ）を走査して本体 `{` を特定する
    # head_state:
    #   "for_pat"   : `for <pat> in` の `in` 待ち
    #   "let_pat"   : `if/while let <pat> =` の `=` 待ち
    #   "need_expr" : 演算子・キーワード直後（次の `{` は条件内のブロック式またはマクロ引数）
    #   "have_expr" : 完結した条件式の直後（次の `{` が制御構文の本体ブロック）
    head_state = "for_pat" if kw == "for" else "need_expr"
    in_as_type = False
    as_allow_angle = False
    body_brace_pos = -1

    while p < n:
        p = skip_ws(p)
        if p >= n:
            break
        c = text[p]
        if c == '"':
            p = _skip_rust_abi_string(text, p)
            if head_state == "need_expr":
                head_state = "have_expr"
            as_allow_angle = False
            continue
        if c == "'":
            if not in_as_type:
                after_lbl = _skip_rust_label(text, p)
                if after_lbl != p:
                    sub_end = _find_rust_block_expr_end(text, p)
                    if sub_end is not None:
                        p = sub_end
                        if head_state == "need_expr":
                            head_state = "have_expr"
                        continue
                    p = after_lbl
                    continue
            # 空白化済み文字リテラル `'   '` またはライフタイム `'a`
            if p + 1 < n and text[p + 1] in (" ", "'"):
                q = text.find("'", p + 1)
                p = (q + 1) if q >= 0 else n
                if head_state == "need_expr":
                    head_state = "have_expr"
                in_as_type = False
                as_allow_angle = False
                continue
            lt_m = _RUST_RAW_OR_IDENT_RE.match(text, p + 1)
            p = lt_m.end() if lt_m is not None else p + 1
            as_allow_angle = False
            continue
        if c == "(":
            p = _skip_rust_balanced(text, p, "(", ")")
            if head_state == "need_expr":
                head_state = "have_expr"
            as_allow_angle = False
            continue
        if c == "[":
            p = _skip_rust_balanced(text, p, "[", "]")
            if head_state == "need_expr":
                head_state = "have_expr"
            as_allow_angle = False
            continue
        if c == "{":
            if head_state == "have_expr":
                body_brace_pos = p
                break
            p = _skip_rust_balanced(text, p, "{", "}")
            if head_state == "need_expr":
                head_state = "have_expr"
            in_as_type = False
            as_allow_angle = False
            continue
        if c in (";", ")", "]", "}"):
            return None
        if c == "#" and text[p : p + 2] == "#[":
            p = _skip_rust_balanced(text, p + 1, "[", "]")
            continue

        ident_m = _RUST_RAW_OR_IDENT_RE.match(text, p)
        if ident_m is not None:
            word = ident_m.group(0)
            if head_state == "for_pat":
                if word == "in":
                    head_state = "need_expr"
                p = ident_m.end()
                continue
            if head_state == "let_pat":
                p = ident_m.end()
                continue
            if word == "let" and kw in ("if", "while") and head_state == "need_expr":
                head_state = "let_pat"
                in_as_type = False
                as_allow_angle = False
                p = ident_m.end()
                continue
            if in_as_type:
                if word == "for":
                    p = skip_ws(ident_m.end())
                    if p < n and text[p] == "<":
                        angle_end = _match_rust_angle_bracket(text, p)
                        if angle_end is not None:
                            p = angle_end
                    head_state = "need_expr"
                    as_allow_angle = False
                    continue
                if word == "extern":
                    p = skip_ws(ident_m.end())
                    after_abi = _skip_rust_abi_string(text, p)
                    if after_abi != p:
                        p = after_abi
                    head_state = "need_expr"
                    as_allow_angle = False
                    continue
                if word in ("const", "mut", "unsafe", "dyn", "fn", "impl", "as"):
                    head_state = "need_expr"
                    as_allow_angle = False
                    p = ident_m.end()
                    continue
                head_state = "have_expr"
                as_allow_angle = True
                p = ident_m.end()
                continue
            if word in ("if", "while", "for", "loop", "match"):
                sub_end = _find_rust_block_expr_end(text, p)
                if sub_end is not None:
                    p = sub_end
                    head_state = "have_expr"
                    continue
            if word == "as":
                head_state = "need_expr"
                in_as_type = True
                as_allow_angle = False
                p = ident_m.end()
                continue
            if word in (
                "in",
                "return",
                "break",
                "continue",
                "yield",
                "ref",
                "mut",
                "move",
                "async",
                "const",
                "unsafe",
                "try",
                "gen",
                "dyn",
                "box",
            ):
                head_state = "need_expr"
            else:
                head_state = "have_expr"
            p = ident_m.end()
            continue

        if c.isdigit():
            p = _scan_rust_number_literal(text, p)
            if head_state == "need_expr":
                head_state = "have_expr"
            in_as_type = False
            as_allow_angle = False
            continue

        if head_state == "let_pat":
            if text[p : p + 3] == "..=":
                p += 3
                continue
            if (
                c == "="
                and text[p : p + 2] not in ("==", "=>")
                and (p == 0 or text[p - 1] not in ("!", "<", ">", "="))
            ):
                head_state = "need_expr"
                in_as_type = False
                as_allow_angle = False
            p += 1
            continue
        if head_state == "for_pat":
            p += 1
            continue

        if text[p : p + 2] == "::":
            p += 2
            head_state = "need_expr"
            as_allow_angle = False
            continue
        if (
            c == "<"
            and p + 1 < n
            and text[p + 1] not in ("<", "=")
            and (as_allow_angle or head_state == "need_expr")
        ):
            angle_end = _match_rust_angle_bracket(text, p)
            if angle_end is not None:
                p = angle_end
                head_state = "have_expr"
                as_allow_angle = False
                continue
        if text[p : p + 2] == "->":
            p += 2
            head_state = "need_expr"
            as_allow_angle = False
            continue
        if in_as_type and head_state == "need_expr":
            if text[p : p + 2] == "&&":
                p += 2
                continue
            if c in ("*", "&"):
                p += 1
                continue
            if c == "!":
                p += 1
                head_state = "have_expr"
                as_allow_angle = False
                continue
        if text[p : p + 3] == "..=":
            p += 3
            head_state = "need_expr"
            in_as_type = False
            as_allow_angle = False
            continue
        if text[p : p + 2] == "..":
            # `for x in 0.. { ... }` や `..` の直後は本体 `{` が来得る
            p += 2
            head_state = "have_expr"
            in_as_type = False
            as_allow_angle = False
            continue
        if c == "?":
            p += 1
            head_state = "have_expr"
            in_as_type = False
            as_allow_angle = False
            continue
        if text[p : p + 2] in (
            "&&",
            "||",
            "==",
            "!=",
            "<=",
            ">=",
            "<<",
            ">>",
            "+=",
            "-=",
            "*=",
            "/=",
            "%=",
            "&=",
            "|=",
            "^=",
        ):
            p += 2
            head_state = "need_expr"
            in_as_type = False
            as_allow_angle = False
            continue
        p += 1
        head_state = "need_expr"
        in_as_type = False
        as_allow_angle = False

    if body_brace_pos < 0:
        return None
    end = _skip_rust_balanced(text, body_brace_pos, "{", "}")
    if end <= body_brace_pos or text[end - 1] != "}":
        return None

    # `if ... { ... } else ...` 連鎖を末尾まで消費する
    if kw == "if":
        after = skip_ws(end)
        else_m = _RUST_IDENT_RE.match(text, after)
        if else_m is not None and else_m.group(0) == "else":
            else_end = _find_rust_block_expr_end(text, else_m.end())
            if else_end is not None:
                return else_end
    return end


def _classify_post_brace_continuation(
    text: str, close_brace_pos: int
) -> tuple[str, int]:
    """`}` 直後の後続トークンから、式・構文が継続するか終端するかを判定する。"""
    n = len(text)
    p = close_brace_pos + 1
    crossed_newline = False
    while p < n and text[p].isspace():
        if text[p] == "\n":
            crossed_newline = True
        p += 1
    if p >= n:
        return ("stop", close_brace_pos + 1)

    ident_m = _RUST_IDENT_RE.match(text, p)
    if ident_m is not None:
        word = ident_m.group(0)
        if word == "else":
            return ("else", ident_m.end())
        if word == "if":
            return ("if", ident_m.end())
        if word == "as":
            return ("continue", ident_m.end())
        return ("stop", close_brace_pos + 1)

    two = text[p : p + 2]
    if two == "=>":
        return ("fat_arrow", p + 2)
    if two == "..":
        return ("range", p + 2)
    if two in (
        "==",
        "!=",
        "<=",
        ">=",
        "&&",
        "||",
        "+=",
        "-=",
        "*=",
        "/=",
        "%=",
        "&=",
        "|=",
        "^=",
        "<<",
        ">>",
    ):
        return ("continue", p + 2)

    ch = text[p]
    if ch == ".":
        return ("dot", p + 1)
    if ch == "?":
        return ("question", p + 1)
    if ch == "=":
        return ("assign", p + 1)
    if ch == "|":
        return ("pipe_nl" if crossed_newline else "pipe", p + 1)
    if ch in ("+", "/", "%", "^", "<", ">"):
        return ("continue", p + 1)
    if not crossed_newline and ch in ("-", "*", "&"):
        return ("continue", p + 1)
    if not crossed_newline and ch in ("[", "("):
        return ("continue", p)
    if ch == ";":
        return ("semi", p + 1)
    if ch == ",":
        return ("comma", p + 1)
    return ("stop", close_brace_pos + 1)


def _has_match_guard_or_pattern_fat_arrow(
    text: str, start: int, in_guard: bool = False
) -> bool:
    """波括弧マクロ直後の `if` / `|` が match アームのガード・OR パターン（トップレベル `=>` に到達）かを判定する。"""
    n = len(text)
    p = start
    b_depth = 0
    p_depth = 0
    k_depth = 0
    while p < n:
        c = text[p]
        if b_depth == 0 and p_depth == 0 and k_depth == 0:
            if text[p : p + 2] == "=>":
                return True
            if c in (";", ","):
                return False
            if (
                not in_guard
                and c == "i"
                and text[p : p + 2] == "if"
                and (
                    p == 0
                    or (
                        not _is_ident_char(text[p - 1])
                        and text[p - 1] not in (".", ":")
                    )
                )
                and not (p >= 2 and text[p - 2 : p] == "r#")
                and (p + 2 >= n or not _is_ident_char(text[p + 2]))
            ):
                in_guard = True
                p += 2
                continue
        if c == "(":
            p_depth += 1
        elif c == ")":
            if p_depth == 0:
                return False
            p_depth -= 1
        elif c == "[":
            k_depth += 1
        elif c == "]":
            if k_depth == 0:
                return False
            k_depth -= 1
        elif c == "{":
            b_depth += 1
        elif c == "}":
            if b_depth == 0:
                return False
            b_depth -= 1
            if b_depth == 0 and p_depth == 0 and k_depth == 0:
                cont_kind, next_pos = _classify_post_brace_continuation(text, p)
                if cont_kind == "fat_arrow":
                    return True
                if not in_guard:
                    if cont_kind == "if":
                        in_guard = True
                        p = next_pos
                        continue
                    if cont_kind in ("pipe", "pipe_nl"):
                        p = next_pos
                        continue
                    return False
                if cont_kind in (
                    "else",
                    "continue",
                    "dot",
                    "question",
                    "assign",
                    "pipe",
                ):
                    p = next_pos
                    continue
                return False
        p += 1
    return False


def _find_rust_annotated_node_end(text: str, start: int) -> int:
    """`#[cfg(...)]` 直後に続く単一 Rust 構文ノードの終端位置を返す。"""
    n = len(text)
    j = start
    # 後続の外側属性 #[...] をスキップ
    while j < n:
        while j < n and text[j].isspace():
            j += 1
        if text[j : j + 2] == "#[":
            j = _skip_rust_balanced(text, j + 1, "[", "]")
            continue
        break

    mode = _classify_rust_annotated_node(text, j)
    brace_depth = 0
    paren_depth = 0
    bracket_depth = 0
    saw_brace = False
    k = j

    if mode == "control_flow":
        block_end = _find_rust_block_expr_end(text, j)
        if block_end is None:
            # 制御構文の本体終端を安全に特定できない場合、後続の本番コードまで誤って除外しない
            return j
        cont_kind, next_pos = _classify_post_brace_continuation(
            text, block_end - 1
        )
        if cont_kind in ("dot", "question", "continue", "assign", "pipe"):
            mode = "expr_or_field"
            k = next_pos
        elif cont_kind in ("semi", "comma"):
            return next_pos
        else:
            return block_end

    def handle_match_arm_body(after_arrow: int) -> tuple[bool, int]:
        """`=>` 直後の match アーム本体を処理する。`(終端確定したか, 次位置)` を返す。"""
        block_end = _find_rust_block_expr_end(text, after_arrow)
        if block_end is None:
            return (False, after_arrow)
        cont_kind, next_pos = _classify_post_brace_continuation(
            text, block_end - 1
        )
        if cont_kind in ("dot", "question"):
            # ブロック式の後置 `.` / `?` 以降は非ブロック式となり `,` または外側 `}` まで継続する
            return (False, next_pos)
        if cont_kind == "comma":
            return (True, next_pos)
        return (True, block_end)

    while k < n:
        c = text[k]
        if (
            mode == "expr_or_field"
            and c == "<"
            and brace_depth == 0
            and paren_depth == 0
            and bracket_depth == 0
            and k + 1 < n
            and text[k + 1] not in ("<", "=")
            and k > j
            and (text[k - 1].isalnum() or text[k - 1] in "_:")
        ):
            angle_end = _match_rust_angle_bracket(text, k)
            if angle_end is not None:
                k = angle_end
                continue

        if (
            mode == "expr_or_field"
            and c == "="
            and k + 1 < n
            and text[k + 1] == ">"
            and brace_depth == 0
            and paren_depth == 0
            and bracket_depth == 0
        ):
            done, next_k = handle_match_arm_body(k + 2)
            if done:
                return next_k
            k = next_k
            continue

        if c == "(":
            paren_depth += 1
        elif c == ")":
            if paren_depth == 0:
                return k
            paren_depth -= 1
        elif c == "[":
            bracket_depth += 1
        elif c == "]":
            if bracket_depth == 0:
                return k
            bracket_depth -= 1
        elif c == "{":
            brace_depth += 1
            saw_brace = True
        elif c == "}":
            if brace_depth == 0:
                # 構造体宣言・構造体リテラル等の外側閉じ括弧は残す
                return k
            brace_depth -= 1
            if (
                brace_depth == 0
                and paren_depth == 0
                and bracket_depth == 0
            ):
                if mode == "brace_or_semi" and saw_brace:
                    return k + 1
                if mode == "brace_macro" and saw_brace:
                    cont_kind, next_pos = _classify_post_brace_continuation(text, k)
                    if cont_kind == "fat_arrow":
                        mode = "expr_or_field"
                        done, next_k = handle_match_arm_body(next_pos)
                        if done:
                            return next_k
                        k = next_k
                        continue
                    if cont_kind in ("if", "pipe", "pipe_nl"):
                        if _has_match_guard_or_pattern_fat_arrow(
                            text, next_pos, in_guard=(cont_kind == "if")
                        ):
                            mode = "expr_or_field"
                            k = next_pos
                            continue
                        return k + 1
                    if cont_kind in ("dot", "question", "continue", "assign"):
                        mode = "expr_or_field"
                        k = next_pos
                        continue
                    if cont_kind in ("semi", "comma"):
                        return next_pos
                    return k + 1
        elif (
            c == ";"
            and brace_depth == 0
            and paren_depth == 0
            and bracket_depth == 0
        ):
            return k + 1
        elif (
            mode == "expr_or_field"
            and c == ","
            and brace_depth == 0
            and paren_depth == 0
            and bracket_depth == 0
        ):
            return k + 1
        k += 1
    return k


def _rewind_preceding_outer_attrs(text: str, floor: int, attr_start: int) -> int:
    """`#[cfg(...)]` 直前に付随する同一アイテムの外側属性 `#[...]`（`#![...]` 除く）の開始位置まで巻き戻す。"""
    strip_start = attr_start
    cur = attr_start
    while cur > floor:
        while cur > floor and text[cur - 1].isspace():
            cur -= 1
        if cur <= floor or text[cur - 1] != "]":
            break
        depth = 1
        p = cur - 2
        while p >= floor and depth > 0:
            if text[p] == "]":
                depth += 1
            elif text[p] == "[":
                depth -= 1
            p -= 1
        if depth != 0:
            break
        # `p + 1` が対応する `[`
        open_bracket = p + 1
        q = open_bracket - 1
        while q >= floor and text[q].isspace():
            q -= 1
        if q >= floor and text[q] == "#":
            # 内側属性 `#![...]` は巻き戻さない
            strip_start = q
            cur = q
            continue
        break
    return strip_start


def _strip_cfg_test_items(text: str) -> str:
    """`test = false` で有効になり得ない `#[cfg(...)]` 付き構文ノードを行数維持で空白化する。"""
    out: list[str] = []
    pos = 0
    n = len(text)
    while pos < n:
        m = _RUST_CFG_ATTR_START_RE.search(text, pos)
        if m is None:
            out.append(text[pos:])
            break
        # `cfg(...)` の対応する閉じ丸括弧と `]` を探索
        expr_start = m.end()
        k = expr_start
        pdepth = 1
        while k < n and pdepth > 0:
            if text[k] == "(":
                pdepth += 1
            elif text[k] == ")":
                pdepth -= 1
            k += 1
        if pdepth != 0:
            out.append(text[pos : m.end()])
            pos = m.end()
            continue
        expr_end = k - 1
        while k < n and text[k].isspace():
            k += 1
        if k >= n or text[k] != "]":
            out.append(text[pos:k])
            pos = k
            continue
        attr_end = k + 1

        # `test = false` で有効になり得る場合は除外せずそのまま残す
        if _eval_cfg_non_test(text[expr_start:expr_end]) is not False:
            out.append(text[pos:attr_end])
            pos = attr_end
            continue

        strip_start = _rewind_preceding_outer_attrs(text, pos, m.start())
        out.append(text[pos:strip_start])
        node_end = _find_rust_annotated_node_end(text, attr_end)
        for idx in range(strip_start, node_end):
            out.append("\n" if text[idx] == "\n" else " ")
        pos = node_end
    return "".join(out)


def strip_comments(text: str, suffix: str) -> str:
    """言語ごとのコメントを取り除く。

    `//` と `/* */`（Svelte は `<!-- -->` も）を対象とし、文字列
    リテラル内の `//` は誤って削らないよう引用符を追跡する。
    Rust（.rs）では `"..."` に加えて `r#*"..."#*` / `br#*"..."#*`
    の生文字列を扱い、`'` は char リテラル（`'x'` / `'\\x'`）のときだけ
    引用符として追跡し、ライフタイム（`'a`、`'_`、`'static`）は
    引用符開始と見なさない。
    """

    def is_raw_string_start(i: int) -> int | None:
        # `r"`、`r#"..."#`、`r##"..."##`、`br#*"..."#*` の開始なら
        # 開き引用符の直後の位置を返す。違えば None。
        m = re.match(r"b?r(#*)\"", text[i:])
        if m is None:
            return None
        return i + m.end() - 1  # `"` の位置

    out: list[str] = []
    i, n = 0, len(text)
    while i < n:
        c = text[i]
        if c == "/" and i + 1 < n and text[i + 1] == "/":
            while i < n and text[i] != "\n":
                i += 1
            continue
        if c == "/" and i + 1 < n and text[i + 1] == "*":
            end = text.find("*/", i + 2)
            i = n if end < 0 else end + 2
            continue
        if suffix == ".rs":
            if c in "br":
                start = is_raw_string_start(i)
                if start is not None:
                    hashes = text[i:start].count("#")
                    closer = '"' + "#" * hashes
                    end = text.find(closer, start + 1)
                    if end < 0:
                        out.append(text[i:])
                        i = n
                        continue
                    out.append(text[i : end + len(closer)])
                    i = end + len(closer)
                    continue
            if c == "'":
                # `'x'` / `'\x'` の形だけ char リテラル（それ以外はライフタイム）
                if i + 2 < n and text[i + 2] == "'" and text[i + 1] != "\\":
                    out.append(text[i : i + 3])
                    i += 3
                    continue
                if i + 3 < n and text[i + 1] == "\\" and text[i + 3] == "'":
                    out.append(text[i : i + 4])
                    i += 4
                    continue
                out.append(c)
                i += 1
                continue
        if c in '"\'`':
            out.append(c)
            i += 1
            while i < n:
                if text[i] == "\\" and i + 1 < n:
                    out.append(text[i : i + 2])
                    i += 2
                    continue
                out.append(text[i])
                if text[i] == c:
                    i += 1
                    break
                i += 1
            continue
        out.append(c)
        i += 1
    text = "".join(out)
    if suffix == ".svelte":
        text = re.sub(r"<!--.*?-->", "", text, flags=re.S)
    return text


def _skip_rust_raw_string(text: str, pos: int) -> int | None:
    """`pos` が Rust の raw 文字列（`r"..."` / `r#"..."#` / `br#...` / `cr#...`）開始なら終端の次位置を返す。"""
    if pos > 0 and (text[pos - 1].isalnum() or text[pos - 1] == "_"):
        return None
    m = re.match(r'(?:b|c)?r(#*)"', text[pos:])
    if m is None:
        return None
    closer = '"' + m.group(1)
    end = text.find(closer, pos + m.end())
    return len(text) if end < 0 else end + len(closer)


def find_call_open_paren(text: str, ident_end: int, rust: bool = False) -> int | None:
    """関数名直後（任意の空白とジェネリクス `<...>` または `:: <...>` 後）の `(` 位置を返す。

    TypeScript のアロー関数型 `=>` の `>` はジェネリクス閉じ括弧と誤認しない。
    ジェネリクス内の `{ a: string; b: number }` 等に含まれる `;` は波括弧深さで
    許容しつつ、比較演算子 `x < y;` は打ち切る。文字列リテラル内の文字も読み飛ばす。
    """
    i, n = ident_end, len(text)
    while i < n and text[i].isspace():
        i += 1
    if i + 1 < n and text[i : i + 2] == "::":
        i += 2
        while i < n and text[i].isspace():
            i += 1
    if i < n and text[i] == "<":
        depth = 1
        brace = paren = bracket = 0
        i += 1
        while i < n and depth > 0:
            c = text[i]
            if rust and c in "rbc":
                raw_end = _skip_rust_raw_string(text, i)
                if raw_end is not None:
                    i = raw_end
                    continue
            if c == "'" and rust:
                if i + 2 < n and text[i + 2] == "'" and text[i + 1] != "\\":
                    i += 3
                    continue
                if i + 3 < n and text[i + 1] == "\\" and text[i + 3] == "'":
                    i += 4
                    continue
                i += 1
                continue
            if c in "\"'`":
                i += 1
                while i < n:
                    if text[i] == "\\" and i + 1 < n:
                        i += 2
                        continue
                    if text[i] == c:
                        break
                    i += 1
            elif c == "{":
                brace += 1
            elif c == "}":
                if brace == 0:
                    return None
                brace -= 1
            elif c == "(":
                paren += 1
            elif c == ")":
                if paren == 0:
                    return None
                paren -= 1
            elif c == "[":
                bracket += 1
            elif c == "]":
                if bracket == 0:
                    return None
                bracket -= 1
            elif c == "<":
                depth += 1
            elif c == ">" and (i == 0 or text[i - 1] != "="):
                depth -= 1
            elif c == ";" and brace == 0 and paren == 0 and bracket == 0 and depth == 1:
                # 比較演算子 `x < y;` をジェネリクスと誤認した場合に打ち切る
                return None
            i += 1
        if depth != 0:
            return None
        while i < n and text[i].isspace():
            i += 1
    if i < n and text[i] == "(":
        return i
    return None


def _strip_rust_tests_masked(raw: str) -> str:
    """コメント・文字列中身・`#[cfg(test)]` 等の非本番ノードを行数維持で空白化したマスクを返す。"""
    return _strip_cfg_test_items(_blank_rust_comments_and_strings(raw))


def _strip_rust_tests_keep_strings(raw: str) -> str:
    """文字列・文字リテラルを保ったまま `#[cfg(test)]` 等の非本番ノードとコメントを行数維持で除去する。"""
    stripped_mask = _strip_rust_tests_masked(raw)
    if len(stripped_mask) != len(raw):
        return strip_comments(raw, ".rs")

    out: list[str] = []
    i = 0
    n = len(stripped_mask)
    while i < n:
        ch = stripped_mask[i]
        if ch == '"':
            end = stripped_mask.find('"', i + 1)
            if end < 0:
                out.append(raw[i:])
                break
            out.append(raw[i : end + 1])
            i = end + 1
            continue
        if ch == "'":
            k = i + 1
            while k < n and stripped_mask[k] in (" ", "\n"):
                k += 1
            if k > i + 1 and k < n and stripped_mask[k] == "'":
                out.append(raw[i : k + 1])
                i = k + 1
                continue
        out.append(ch)
        i += 1
    return "".join(out)


def _decode_rust_string_literal(token: str) -> str | None:
    """単一の Rust 文字列リテラル（通常文字列・raw 文字列）をデコードする。"""
    s = token.strip()
    if s.startswith("r"):
        m = re.fullmatch(r'r(#*)"([\s\S]*)"\1', s)
        return m.group(2) if m else None
    if len(s) < 2 or not (s.startswith('"') and s.endswith('"')):
        return None
    inner = s[1:-1]
    out: list[str] = []
    i = 0
    n = len(inner)
    escapes = {
        '"': '"',
        "'": "'",
        "\\": "\\",
        "n": "\n",
        "r": "\r",
        "t": "\t",
        "0": "\0",
    }
    while i < n:
        ch = inner[i]
        if ch != "\\":
            out.append(ch)
            i += 1
            continue
        if i + 1 >= n:
            return None
        nxt = inner[i + 1]
        if nxt in escapes:
            out.append(escapes[nxt])
            i += 2
        elif nxt == "x" and i + 3 < n and re.fullmatch(r"[0-9a-fA-F]{2}", inner[i + 2 : i + 4]):
            out.append(chr(int(inner[i + 2 : i + 4], 16)))
            i += 4
        elif nxt == "u" and i + 2 < n and inner[i + 2] == "{":
            close = inner.find("}", i + 3)
            if close > i + 3:
                hex_digits = inner[i + 3 : close].replace("_", "")
                if 1 <= len(hex_digits) <= 6 and re.fullmatch(r"[0-9a-fA-F]+", hex_digits):
                    cp = int(hex_digits, 16)
                    if 0 <= cp <= 0x10FFFF and not (0xD800 <= cp <= 0xDFFF):
                        out.append(chr(cp))
                        i = close + 1
                        continue
            out.append("\\u")
            i += 2
        elif nxt == "\n" or (nxt == "\r" and i + 2 < n and inner[i + 2] == "\n"):
            # Rust の行継続エスケープ（`\` 直後の改行と後続空白を無視）
            i += 2 if nxt == "\n" else 3
            while i < n and inner[i] in (" ", "\t", "\r", "\n"):
                i += 1
        else:
            out.append("\\" + nxt)
            i += 2
    return "".join(out)
