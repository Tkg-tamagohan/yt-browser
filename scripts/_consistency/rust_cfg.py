"""Rust #[cfg(...)] 論理式の構文解析・簡約・非テスト両立判定。"""

from __future__ import annotations

import re

_RUST_CFG_TOKEN_RE = re.compile(
    r'\s*(?:([(),=])|(?:r(#*)"(?:.|\n)*?"\2|"(?:\\.|[^"\\])*")|([^\W\d]\w*))'
)


class _CfgParseError(Exception):
    pass


_CFG_TRUE: tuple = ("BOOL", True)
_CFG_FALSE: tuple = ("BOOL", False)
_CFG_UNKNOWN: tuple = ("UNKNOWN",)

# Rust で単一値のみを取り得る標準 cfg キー（同一キーの異なる値は両立しない）
_RUST_SINGLE_VALUE_CFG_KEYS: frozenset[str] = frozenset({
    "target_os",
    "target_arch",
    "target_env",
    "target_endian",
    "target_pointer_width",
    "target_vendor",
})

# Rust で `unix` ファミリを含意する主要 target_os
_RUST_UNIX_TARGET_OS: frozenset[str] = frozenset({
    "linux",
    "macos",
    "ios",
    "freebsd",
    "dragonfly",
    "openbsd",
    "netbsd",
    "android",
    "solaris",
    "illumos",
    "redox",
    "aix",
    "hurd",
    "haiku",
    "l4re",
    "tvos",
    "watchos",
    "visionos",
    "cygwin",
})


def _unblank_rust_slice(
    cleaned: str,
    raw_source: str | None,
    start: int,
    end: int,
    base_offset: int = 0,
) -> str:
    """`cleaned[start:end]` のコメント空白化を保ちつつ文字列リテラル中身を `raw_source` から復元する。"""
    if raw_source is None or base_offset + end > len(raw_source):
        return cleaned[start:end]
    out: list[str] = []
    i = start
    while i < end:
        if cleaned[i] == '"':
            q = cleaned.find('"', i + 1, end)
            if q >= 0:
                out.append(raw_source[base_offset + i : base_offset + q + 1])
                i = q + 1
                continue
        out.append(cleaned[i])
        i += 1
    return "".join(out)


def _decode_rust_cfg_string(tok: str) -> str:
    """`cfg(...)` 内の通常・raw 文字列トークンから中身を取り出す。"""
    if tok.startswith("r"):
        first_q = tok.find('"')
        last_q = tok.rfind('"')
        if first_q >= 0 and last_q > first_q:
            return tok[first_q + 1 : last_q]
    if len(tok) >= 2 and tok[0] == '"' and tok[-1] == '"':
        inner = tok[1:-1]
        if "\\" not in inner:
            return inner
        chars: list[str] = []
        i = 0
        while i < len(inner):
            if inner[i] == "\\" and i + 1 < len(inner):
                nxt = inner[i + 1]
                chars.append({"n": "\n", "r": "\r", "t": "\t"}.get(nxt, nxt))
                i += 2
                continue
            chars.append(inner[i])
            i += 1
        return "".join(chars)
    return tok


def _cfg_not(node: tuple) -> tuple:
    if node == _CFG_TRUE:
        return _CFG_FALSE
    if node == _CFG_FALSE:
        return _CFG_TRUE
    if node[0] == "NOT":
        return node[1]
    return ("NOT", node)


def _cfg_all(nodes: tuple[tuple, ...]) -> tuple:
    flat: list[tuple] = []
    seen: set[tuple] = set()
    for item in nodes:
        if item == _CFG_FALSE:
            return _CFG_FALSE
        if item == _CFG_TRUE:
            continue
        subs = item[1] if item[0] == "ALL" else (item,)
        for sub in subs:
            if sub == _CFG_FALSE:
                return _CFG_FALSE
            if sub == _CFG_TRUE:
                continue
            if sub == _CFG_UNKNOWN or sub not in seen:
                flat.append(sub)
                if sub != _CFG_UNKNOWN:
                    seen.add(sub)
    if not flat:
        return _CFG_TRUE
    if len(flat) == 1:
        return flat[0]
    return ("ALL", tuple(flat))


def _cfg_any(nodes: tuple[tuple, ...]) -> tuple:
    flat: list[tuple] = []
    seen: set[tuple] = set()
    for item in nodes:
        if item == _CFG_TRUE:
            return _CFG_TRUE
        if item == _CFG_FALSE:
            continue
        subs = item[1] if item[0] == "ANY" else (item,)
        for sub in subs:
            if sub == _CFG_TRUE:
                return _CFG_TRUE
            if sub == _CFG_FALSE:
                continue
            if sub == _CFG_UNKNOWN or sub not in seen:
                flat.append(sub)
                if sub != _CFG_UNKNOWN:
                    seen.add(sub)
    if not flat:
        return _CFG_FALSE
    if len(flat) == 1:
        return flat[0]
    return ("ANY", tuple(flat))


def _simplify_cfg_non_test(node: tuple) -> tuple:
    """`test = False` を代入し、同値な target_family 表記を正規化して cfg AST を簡約する。"""
    kind = node[0]
    if kind in ("BOOL", "UNKNOWN"):
        return node
    if kind == "ATOM":
        if node[1] == "test":
            return _CFG_FALSE
        return node
    if kind == "KV":
        if node[1] == "target_family" and node[2] in ("unix", "windows"):
            return ("ATOM", node[2])
        return node
    if kind == "NOT":
        return _cfg_not(_simplify_cfg_non_test(node[1]))
    if kind == "ALL":
        return _cfg_all(tuple(_simplify_cfg_non_test(c) for c in node[1]))
    if kind == "ANY":
        return _cfg_any(tuple(_simplify_cfg_non_test(c) for c in node[1]))
    return _CFG_UNKNOWN


def _parse_rust_cfg_expr(expr: str, *, from_raw: bool = True) -> tuple:
    """`cfg(...)` 式を AST タプルへ構文解析する。解析不能時は `_CFG_UNKNOWN` を返す。"""
    tokens: list[tuple[str, str]] = []
    pos = 0
    n = len(expr)
    while pos < n:
        if expr[pos].isspace():
            pos += 1
            continue
        m = _RUST_CFG_TOKEN_RE.match(expr, pos)
        if m is None:
            return _CFG_UNKNOWN
        if m.group(1) is not None:
            tokens.append(("PUNCT", m.group(1)))
        elif m.group(3) is not None:
            tokens.append(("IDENT", m.group(3)))
        else:
            tokens.append(("STR", m.group(0).strip()))
        pos = m.end()

    if not tokens:
        return _CFG_UNKNOWN

    idx = 0
    tlen = len(tokens)

    def peek() -> tuple[str, str] | None:
        return tokens[idx] if idx < tlen else None

    def consume() -> tuple[str, str]:
        nonlocal idx
        if idx >= tlen:
            raise _CfgParseError()
        tok = tokens[idx]
        idx += 1
        return tok

    def parse_pred() -> tuple:
        tok = consume()
        if tok[0] != "IDENT":
            raise _CfgParseError()
        name = tok[1]
        nxt = peek()
        if name in ("all", "any") and nxt == ("PUNCT", "("):
            consume()
            vals: list[tuple] = []
            while True:
                p = peek()
                if p is None:
                    raise _CfgParseError()
                if p == ("PUNCT", ")"):
                    consume()
                    break
                vals.append(parse_pred())
                sep = peek()
                if sep == ("PUNCT", ","):
                    consume()
                elif sep == ("PUNCT", ")"):
                    continue
                else:
                    raise _CfgParseError()
            return _cfg_all(tuple(vals)) if name == "all" else _cfg_any(tuple(vals))

        if name == "not" and nxt == ("PUNCT", "("):
            consume()
            val = parse_pred()
            if peek() == ("PUNCT", ","):
                consume()
            if peek() != ("PUNCT", ")"):
                raise _CfgParseError()
            consume()
            return _cfg_not(val)

        if nxt == ("PUNCT", "="):
            consume()
            val_tok = peek()
            if val_tok is not None and val_tok[0] in ("STR", "IDENT"):
                consume()
                if val_tok[0] == "STR":
                    decoded = _decode_rust_cfg_string(val_tok[1])
                    if not from_raw and decoded and decoded.isspace():
                        return _CFG_UNKNOWN
                    return ("KV", name, decoded)
                return ("KV", name, val_tok[1])
            return _CFG_UNKNOWN

        if nxt == ("PUNCT", "("):
            consume()
            depth = 1
            while depth > 0:
                t = consume()
                if t == ("PUNCT", "("):
                    depth += 1
                elif t == ("PUNCT", ")"):
                    depth -= 1
            return _CFG_UNKNOWN

        if name == "true":
            return _CFG_TRUE
        if name == "false":
            return _CFG_FALSE
        return ("ATOM", name)

    try:
        res = parse_pred()
        if peek() == ("PUNCT", ","):
            consume()
        if idx != tlen:
            return _CFG_UNKNOWN
        return res
    except _CfgParseError:
        return _CFG_UNKNOWN


def _cfgs_compatible_non_test(cfg_a: tuple, cfg_b: tuple) -> bool:
    """2 つの cfg AST が非テスト構成（`test = False`）のもとで同時に真になり得るか判定する。"""
    expr = _simplify_cfg_non_test(_cfg_all((cfg_a, cfg_b)))
    if expr == _CFG_FALSE:
        return False
    if expr == _CFG_TRUE:
        return True

    # 各 UNKNOWN 出現には独立した変数 ID を割り当て、安全側（両立可能寄り）に評価する
    unknown_counter = 0

    def assign_unknowns(node: tuple) -> tuple:
        nonlocal unknown_counter
        kind = node[0]
        if kind == "UNKNOWN":
            unknown_counter += 1
            return ("UNK", unknown_counter)
        if kind == "NOT":
            return ("NOT", assign_unknowns(node[1]))
        if kind in ("ALL", "ANY"):
            return (kind, tuple(assign_unknowns(c) for c in node[1]))
        return node

    expr = assign_unknowns(expr)
    atoms: list[tuple] = []
    atom_set: set[tuple] = set()

    def collect_atoms(node: tuple) -> None:
        kind = node[0]
        if kind in ("ATOM", "KV", "UNK"):
            if node not in atom_set:
                atom_set.add(node)
                atoms.append(node)
        elif kind == "NOT":
            collect_atoms(node[1])
        elif kind in ("ALL", "ANY"):
            for c in node[1]:
                collect_atoms(c)

    collect_atoms(expr)
    # 変数が多い複雑な式は安全側（両立可能）へフォールバックする
    if len(atoms) > 8:
        return True

    def eval_expr(node: tuple, env: dict[tuple, bool]) -> bool:
        kind = node[0]
        if kind == "BOOL":
            return bool(node[1])
        if kind in ("ATOM", "KV", "UNK"):
            return env[node]
        if kind == "NOT":
            return not eval_expr(node[1], env)
        if kind == "ALL":
            return all(eval_expr(c, env) for c in node[1])
        if kind == "ANY":
            return any(eval_expr(c, env) for c in node[1])
        return True

    def is_valid_env(env: dict[tuple, bool]) -> bool:
        unix_val = env.get(("ATOM", "unix"))
        win_val = env.get(("ATOM", "windows"))
        if unix_val is True and win_val is True:
            return False
        seen_single: dict[str, str] = {}
        for atom, val in env.items():
            if not val or atom[0] != "KV":
                continue
            key, kval = atom[1], atom[2]
            if key in _RUST_SINGLE_VALUE_CFG_KEYS:
                if key in seen_single and seen_single[key] != kval:
                    return False
                seen_single[key] = kval
            if key == "target_os":
                if kval == "windows":
                    if unix_val is True or win_val is False:
                        return False
                elif kval in _RUST_UNIX_TARGET_OS:
                    if win_val is True or unix_val is False:
                        return False
        return True

    n_atoms = len(atoms)
    for mask in range(1 << n_atoms):
        env = {atoms[bit]: bool((mask >> bit) & 1) for bit in range(n_atoms)}
        if not is_valid_env(env):
            continue
        if eval_expr(expr, env):
            return True
    return False


def _eval_cfg_non_test(expr: str) -> bool | None:
    """`cfg(...)` 式を `test = False`（他の条件は不定）の 3 値論理で評価する。

    戻り値:
        True  : `test = False` で必ず有効
        False : `test = False` では有効になり得ない（テスト専用）
        None  : 他の条件（OS・feature 等）次第で本番でも有効になり得る
    """
    node = _simplify_cfg_non_test(_parse_rust_cfg_expr(expr, from_raw=False))
    if node == _CFG_TRUE:
        return True
    if node == _CFG_FALSE:
        return False
    return None

