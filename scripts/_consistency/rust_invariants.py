"""C-08 (dev-assets) 補助: .agents/invariants.json 内の Rust 識別子実在・型メンバー結合検査。

運用規約:
    .agents/invariants.json の対象・許容リスト・EXCEPT 句に記載する Rust 関数・メソッド名は
    原則として `Type::member` または `file.rs::Symbol` で修飾し、C-08 の ERROR 検査網へ載せる。
    非修飾の `snake_case()`（および `self.snake_case()`）呼び出し形は WARN 先行で補助検出し、
    他レシーバの `.method()` や自然文中の bare 識別子、ローカル変数名は誤検知回避のため対象外とする（既知の設計限界）。
"""

from __future__ import annotations

import os
import re
from dataclasses import dataclass
from pathlib import Path

from .docs_and_syntax import SKIP_DIR_NAMES
from .model import read_text
from .rust_cfg import _eval_cfg_non_test
from .rust_lex import (
    _blank_rust_comments_and_strings,
    _match_rust_angle_bracket,
    _skip_rust_balanced,
    _strip_cfg_test_items,
)

# 標準クレート・プリミティブ型・標準モジュール・標準型/トレイトの許可リスト。
# 内部に同名型定義（defined_types）が存在する場合はスキップしない。
STD_RUST_PREFIXES: frozenset[str] = frozenset(
    {
        # 標準クレート
        "std",
        "core",
        "alloc",
        "proc_macro",
        "test",
        # プリミティブ型
        "bool",
        "char",
        "str",
        "f32",
        "f64",
        "i8",
        "i16",
        "i32",
        "i64",
        "i128",
        "isize",
        "u8",
        "u16",
        "u32",
        "u64",
        "u128",
        "usize",
        # 標準モジュール（内部モジュール名と衝突しやすい `error`/`path`/`env` 等は先頭利用が稀なため含めるが、
        # 内部定義と重複時は defined_types 優先で検査される）
        "any",
        "array",
        "ascii",
        "atomic",
        "backtrace",
        "borrow",
        "boxed",
        "cell",
        "cmp",
        "collections",
        "convert",
        "default",
        "env",
        "ffi",
        "fmt",
        "fs",
        "future",
        "hash",
        "hint",
        "io",
        "iter",
        "marker",
        "mem",
        "mpsc",
        "net",
        "num",
        "ops",
        "option",
        "os",
        "panic",
        "path",
        "pin",
        "prelude",
        "process",
        "ptr",
        "rc",
        "result",
        "slice",
        "string",
        "sync",
        "task",
        "thread",
        "time",
        "vec",
        # 標準型・トレイト・バリアント
        "Arc",
        "AsMut",
        "AsRef",
        "AtomicBool",
        "AtomicI16",
        "AtomicI32",
        "AtomicI64",
        "AtomicI8",
        "AtomicIsize",
        "AtomicPtr",
        "AtomicU16",
        "AtomicU32",
        "AtomicU64",
        "AtomicU8",
        "AtomicUsize",
        "BTreeMap",
        "BTreeSet",
        "Barrier",
        "BinaryHeap",
        "Bound",
        "Box",
        "BufRead",
        "BufReader",
        "BufWriter",
        "CStr",
        "CString",
        "Cell",
        "Clone",
        "Command",
        "Condvar",
        "Context",
        "Copy",
        "Cow",
        "Debug",
        "Default",
        "Deref",
        "DerefMut",
        "Display",
        "Drop",
        "Duration",
        "Eq",
        "Err",
        "Error",
        "ErrorKind",
        "ExitStatus",
        "Extend",
        "File",
        "Fn",
        "FnMut",
        "FnOnce",
        "From",
        "FromIterator",
        "FromStr",
        "Future",
        "Hash",
        "HashMap",
        "HashSet",
        "Instant",
        "Into",
        "IntoIterator",
        "IpAddr",
        "Ipv4Addr",
        "Ipv6Addr",
        "Iterator",
        "LazyLock",
        "ManuallyDrop",
        "MaybeUninit",
        "Mutex",
        "NonNull",
        "NonZeroU16",
        "NonZeroU32",
        "NonZeroU64",
        "NonZeroU8",
        "NonZeroUsize",
        "None",
        "Ok",
        "Once",
        "OnceCell",
        "OnceLock",
        "OpenOptions",
        "Option",
        "Ord",
        "Ordering",
        "OsStr",
        "OsString",
        "PartialEq",
        "PartialOrd",
        "Path",
        "PathBuf",
        "PhantomData",
        "Pin",
        "Poll",
        "Range",
        "RangeInclusive",
        "Rc",
        "Read",
        "Receiver",
        "RecvTimeoutError",
        "RefCell",
        "Result",
        "RwLock",
        "Seek",
        "SeekFrom",
        "Send",
        "SendError",
        "Sender",
        "Sized",
        "SocketAddr",
        "Some",
        "Stdio",
        "String",
        "Sync",
        "SyncSender",
        "SystemTime",
        "TcpListener",
        "TcpStream",
        "TryFrom",
        "TryInto",
        "TryRecvError",
        "TrySendError",
        "UdpSocket",
        "Unpin",
        "Vec",
        "VecDeque",
        "Waker",
        "Weak",
        "Write",
    }
)

# 外部クレートおよび非修飾外部型の許可リスト。
# `ffmpeg` は内部モジュール `crates/ytb-player/src/ffmpeg/` と衝突するため意図的に含めない。
EXTERNAL_CRATE_PREFIXES: frozenset[str] = frozenset(
    {
        # 外部クレート
        "cpal",
        "ffmpeg_next",
        "gpui",
        "image",
        "regex",
        "reqwest",
        "rusqlite",
        "serde",
        "serde_json",
        "tokio",
        "tracing",
        "url",
        "wgpu",
        "windows",
        "winit",
        # 非修飾外部型
        "ControlFlow",
        "DynamicImage",
        "EntityInputHandler",
        "ImageReader",
        "MouseButton",
        "RecvError",
        "Render",
        "ScrollHandle",
        "WindowEvent",
    }
)

# `#[derive(...)]` や標準トレイトから自動導出・提供される代表的な関連メソッド名。
STD_DERIVE_OR_TRAIT_METHODS: frozenset[str] = frozenset(
    {
        "as_mut",
        "as_ref",
        "borrow",
        "borrow_mut",
        "clamp",
        "clone",
        "clone_from",
        "cmp",
        "default",
        "deref",
        "deref_mut",
        "deserialize",
        "drop",
        "eq",
        "fmt",
        "from",
        "from_str",
        "hash",
        "into",
        "max",
        "min",
        "ne",
        "partial_cmp",
        "serialize",
        "source",
        "to_owned",
        "to_string",
        "try_from",
        "try_into",
    }
)

_CONCRETE_TYPE_KINDS: frozenset[str] = frozenset({"struct", "enum", "trait", "union"})
_IGNORED_PATH_SEGMENTS: frozenset[str] = frozenset({"crate", "super", "self", "*"})

_IDENT_RE = re.compile(r"(?:r#)?([A-Za-z_][A-Za-z0-9_]*)")
_IDENT_AT_RE = re.compile(r"(?:r#)?([A-Za-z_][A-Za-z0-9_]*)")
_DEF_ITEM_RE = re.compile(
    r"(?<!r#)(?<!::)(?<!\.)\b(struct|enum|trait|union|mod|type)\s+(?:r#)?([A-Za-z_][A-Za-z0-9_]*)\b"
)
_IMPL_KW_RE = re.compile(r"(?<!r#)(?<!::)(?<!\.)\bimpl\b")
_FILE_PREFIX_RE = re.compile(r"(?<![A-Za-z0-9_./-])([A-Za-z0-9_./-]+\.rs)::")

# `#[cfg(...)]`（`_eval_cfg_non_test(expr) is False` を満たすテスト専用属性）直後修飾の厳密判定用。
# 括弧を跨ぐ除外定型文 `Test-only code (#[cfg(test)], tests/*) is out of scope; ...` や
# 一般散文 `Ignore #[cfg(test)] blocks, and Foo::bar` を誤認しない。
_CFG_TEST_QUALIFIED_ITEM = (
    r"(?:"
    r"`[A-Za-z0-9_./:*{}<>, -]+(?:\(\))?`"
    r"|(?:[A-Za-z0-9_./-]+\.rs::)?(?:r#)?[A-Za-z_][A-Za-z0-9_]*"
    r"(?:<[^()\[\]{};]*>)?"
    r"(?:::(?:<[^()\[\]{};]*>::)?(?:(?:r#)?[A-Za-z_][A-Za-z0-9_]*|\*|\{[^{}()\[\];]*\}))+"
    r"(?:\(\))?"
    r"|(?:r#)?[A-Za-z_][A-Za-z0-9_]*\(\)"
    r"|(?:r#)?[A-Za-z0-9_]*_[A-Za-z0-9_]+"
    r"|[A-Z][A-Za-z0-9_]*"
    r")"
)
_CFG_TEST_CONNECTOR = r"(?:/|,\s*(?:and|or)\b|,|\band\b|\bor\b)"
_CFG_TEST_AFTER_ATTR_RE = re.compile(
    r"^`?"
    r"(?:\s+(?:wrappers?|helpers?|functions?|methods?|tests?))*"
    r"(?:\s+"
    + _CFG_TEST_QUALIFIED_ITEM
    + r"(?:\s*"
    + _CFG_TEST_CONNECTOR
    + r"\s*"
    + _CFG_TEST_QUALIFIED_ITEM
    + r")*\s*"
    + _CFG_TEST_CONNECTOR
    + r")?"
    r"\s*`?$"
)


def _is_ascii_ident_start(ch: str) -> bool:
    return ("A" <= ch <= "Z") or ("a" <= ch <= "z") or ch == "_"


def _is_ascii_ident_char(ch: str) -> bool:
    return _is_ascii_ident_start(ch) or ("0" <= ch <= "9")


def _is_rust_test_file(rel: Path) -> bool:
    """crates 配下の相対パスがテスト専用ファイルかどうかを判定する。"""
    if "tests" in rel.parts[:-1]:
        return True
    return rel.stem == "tests" or rel.stem.endswith("_tests")


def _strip_raw_prefix(ident: str) -> str:
    return ident[2:] if ident.startswith("r#") else ident


def _skip_ws(text: str, pos: int) -> int:
    n = len(text)
    while pos < n and text[pos].isspace():
        pos += 1
    return pos


def _skip_attrs_and_vis(text: str, pos: int) -> int:
    """属性 `#[...]` および可視性 `pub(...)` をスキップした位置を返す。"""
    n = len(text)
    while pos < n:
        pos = _skip_ws(text, pos)
        if pos + 1 < n and text[pos] == "#" and text[pos + 1] in ("[", "!"):
            bracket = pos + 1 if text[pos + 1] == "[" else pos + 2
            if bracket < n and text[bracket] == "[":
                pos = _skip_rust_balanced(text, bracket, "[", "]")
                continue
        m = _IDENT_AT_RE.match(text, pos)
        if m and m.group(0) == "pub":
            after = _skip_ws(text, m.end())
            if after < n and text[after] == "(":
                pos = _skip_rust_balanced(text, after, "(", ")")
            else:
                pos = m.end()
            continue
        break
    return _skip_ws(text, pos)


def _find_item_body_brace(text: str, pos: int) -> tuple[int, int] | None:
    """定義ヘッダ開始位置からトップレベル `{ ... }` の範囲 `(start, end)` を返す。"""
    n = len(text)
    p = pos
    paren_depth = 0
    bracket_depth = 0
    while p < n:
        c = text[p]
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
        elif paren_depth == 0 and bracket_depth == 0:
            if c == "<":
                end_angle = _match_rust_angle_bracket(text, p)
                if end_angle is not None:
                    p = end_angle
                    continue
            elif c == ";":
                return None
            elif c == "{":
                end_brace = _skip_rust_balanced(text, p, "{", "}")
                return (p, end_brace)
        p += 1
    return None


def _is_impl_item_start(text: str, impl_start: int) -> bool:
    """`impl` キーワードが引数・戻り値等の `impl Trait` ではなく `impl` ブロック開始位置かを判定する。"""
    p = impl_start - 1
    while p >= 0 and text[p].isspace():
        p -= 1
    if p < 0:
        return True
    if text[p] in (";", "{", "}", "]"):
        return True
    if _is_ascii_ident_char(text[p]):
        end = p + 1
        while p >= 0 and _is_ascii_ident_char(text[p]):
            p -= 1
        prev_word = text[p + 1 : end]
        if prev_word in ("unsafe", "default"):
            return _is_impl_item_start(text, p + 1)
    return False


def _extract_struct_or_union_fields(body: str) -> set[str]:
    """名前付き構造体 / union の `{ ... }` 本体からフィールド名を抽出する。"""
    fields: set[str] = set()
    n = len(body)
    pos = 0
    while pos < n:
        pos = _skip_attrs_and_vis(body, pos)
        if pos >= n:
            break
        m = _IDENT_AT_RE.match(body, pos)
        if m is not None:
            after = _skip_ws(body, m.end())
            if after < n and body[after] == ":" and body[after : after + 2] != "::":
                fields.add(m.group(1))
        # 次のトップレベル `,` までスキップ
        p = pos
        while p < n:
            c = body[p]
            if c == ",":
                p += 1
                break
            if c == "(":
                p = _skip_rust_balanced(body, p, "(", ")")
            elif c == "[":
                p = _skip_rust_balanced(body, p, "[", "]")
            elif c == "{":
                p = _skip_rust_balanced(body, p, "{", "}")
            elif c == "<":
                end_angle = _match_rust_angle_bracket(body, p)
                p = end_angle if end_angle is not None else p + 1
            else:
                p += 1
        pos = p if p > pos else pos + 1
    return fields


def _extract_enum_variants(body: str) -> set[str]:
    """enum の `{ ... }` 本体からバリアント名を抽出する。"""
    variants: set[str] = set()
    n = len(body)
    pos = 0
    while pos < n:
        pos = _skip_attrs_and_vis(body, pos)
        if pos >= n:
            break
        m = _IDENT_AT_RE.match(body, pos)
        if m is not None:
            variants.add(m.group(1))
            pos = m.end()
        # 次のトップレベル `,` までスキップ
        p = pos
        while p < n:
            c = body[p]
            if c == ",":
                p += 1
                break
            if c == "(":
                p = _skip_rust_balanced(body, p, "(", ")")
            elif c == "[":
                p = _skip_rust_balanced(body, p, "[", "]")
            elif c == "{":
                p = _skip_rust_balanced(body, p, "{", "}")
            elif c == "<":
                end_angle = _match_rust_angle_bracket(body, p)
                p = end_angle if end_angle is not None else p + 1
            else:
                p += 1
        pos = p if p > pos else pos + 1
    return variants


def _extract_block_members(body: str) -> set[str]:
    """`impl` / `trait` の `{ ... }` 本体からトップレベル `fn` / `const` / `type` 名を抽出する。"""
    members: set[str] = set()
    n = len(body)
    pos = 0
    while pos < n:
        pos = _skip_attrs_and_vis(body, pos)
        if pos >= n:
            break
        # 修飾キーワードを読み飛ばし、メンバー種別を判定する
        seen_const = False
        const_pos = -1
        kind: str | None = None
        scan = pos
        while scan < n:
            scan = _skip_ws(body, scan)
            m = _IDENT_AT_RE.match(body, scan)
            if m is None:
                break
            kw = m.group(0)
            if kw in ("default", "async", "unsafe"):
                scan = m.end()
                continue
            if kw == "extern":
                scan = _skip_ws(body, m.end())
                if scan < n and body[scan] == '"':
                    end_q = body.find('"', scan + 1)
                    scan = end_q + 1 if end_q >= 0 else n
                continue
            if kw == "const":
                seen_const = True
                const_pos = m.end()
                scan = m.end()
                continue
            if kw in ("fn", "type"):
                kind = kw
                scan = m.end()
                break
            break

        if kind is not None:
            name_pos = _skip_ws(body, scan)
            nm = _IDENT_AT_RE.match(body, name_pos)
            if nm is not None:
                members.add(nm.group(1))
        elif seen_const:
            name_pos = _skip_ws(body, const_pos)
            nm = _IDENT_AT_RE.match(body, name_pos)
            if nm is not None:
                members.add(nm.group(1))

        # 現在のアイテム末尾（`;` またはトップレベル `{ ... }` の閉じ `}`）まで進める
        p = max(scan, pos)
        while p < n:
            c = body[p]
            if c == ";":
                p += 1
                break
            if c == "{":
                p = _skip_rust_balanced(body, p, "{", "}")
                break
            if c == "(":
                p = _skip_rust_balanced(body, p, "(", ")")
            elif c == "[":
                p = _skip_rust_balanced(body, p, "[", "]")
            elif c == "<":
                end_angle = _match_rust_angle_bracket(body, p)
                p = end_angle if end_angle is not None else p + 1
            else:
                p += 1
        pos = p if p > pos else pos + 1
    return members


def _split_top_level_keyword(header: str, keyword: str) -> tuple[str, str] | None:
    """`<>`, `()`, `[]` 深さ 0 で最初に現れる指定キーワードでヘッダを 2 分割する。"""
    n = len(header)
    p = 0
    paren_depth = 0
    bracket_depth = 0
    while p < n:
        c = header[p]
        if c == "(":
            paren_depth += 1
        elif c == ")":
            if paren_depth > 0:
                paren_depth -= 1
        elif c == "[":
            bracket_depth += 1
        elif c == "]":
            if bracket_depth > 0:
                bracket_depth -= 1
        elif paren_depth == 0 and bracket_depth == 0:
            if c == "<":
                end_angle = _match_rust_angle_bracket(header, p)
                if end_angle is not None:
                    p = end_angle
                    continue
            m = _IDENT_AT_RE.match(header, p)
            if m is not None:
                if m.group(0) == keyword:
                    return (header[:p], header[m.end() :])
                p = m.end()
                continue
        p += 1
    return None


def _extract_target_type_name(type_expr: str) -> str | None:
    """`impl` ヘッダの型式（例: `crate::foo::Bar<'a, T>`）から末尾の型名 `Bar` を取り出す。"""
    s = type_expr.strip()
    if not s:
        return None
    # 先頭の `&`, `'a`, `mut`, `*const`, `*mut`, `dyn`, `!`, `?` をスキップ
    pos = 0
    n = len(s)
    while pos < n:
        pos = _skip_ws(s, pos)
        if pos >= n:
            break
        c = s[pos]
        if c in ("&", "*", "!", "?"):
            pos += 1
            continue
        if c == "'":
            pos += 1
            while pos < n and (s[pos].isalnum() or s[pos] == "_"):
                pos += 1
            continue
        m = _IDENT_AT_RE.match(s, pos)
        if m and m.group(0) in ("mut", "const", "dyn"):
            pos = m.end()
            continue
        break

    # パス `seg1::seg2<...>::Target<...>` から最後の識別子を取得
    last_ident: str | None = None
    while pos < n:
        pos = _skip_ws(s, pos)
        if pos >= n:
            break
        if s[pos : pos + 2] == "::":
            pos += 2
            continue
        m = _IDENT_AT_RE.match(s, pos)
        if m is None:
            break
        last_ident = m.group(1)
        pos = m.end()
        pos = _skip_ws(s, pos)
        if pos < n and s[pos] == "<":
            end_angle = _match_rust_angle_bracket(s, pos)
            if end_angle is None:
                break
            pos = end_angle
        pos = _skip_ws(s, pos)
        if s[pos : pos + 2] != "::":
            break
    return last_ident


def _expand_brace_group_items(inner: str) -> list[tuple[str, ...]] | None:
    """`A::{B, C::D, E as F}` の波括弧内側を展開して各アイテムのセグメント列リストを返す。"""
    if ";" in inner or "=" in inner:
        return None
    # 構造体リテラル `Foo { field: val }` の単独コロンを除外する（`::` のみ許可）
    if re.search(r"(?<!:):(?!:)", inner):
        return None

    parts: list[str] = []
    depth_brace = 0
    depth_angle = 0
    start = 0
    for idx, ch in enumerate(inner):
        if ch == "{":
            depth_brace += 1
        elif ch == "}":
            depth_brace -= 1
            if depth_brace < 0:
                return None
        elif ch == "<":
            depth_angle += 1
        elif ch == ">":
            if depth_angle > 0:
                depth_angle -= 1
        elif ch == "," and depth_brace == 0 and depth_angle == 0:
            parts.append(inner[start:idx])
            start = idx + 1
    if depth_brace != 0:
        return None
    parts.append(inner[start:])

    results: list[tuple[str, ...]] = []
    for raw_part in parts:
        item = raw_part.strip()
        if not item:
            continue
        # `as Alias` を除去
        as_match = re.search(r"\s+as\s+(?:(?:r#)?[A-Za-z_][A-Za-z0-9_]*|_)\s*$", item)
        if as_match is not None:
            item = item[: as_match.start()].strip()
        if item == "*":
            results.append(("*",))
            continue
        if item == "self":
            results.append(())
            continue
        # ネストした `{...}` あるいはサブパス `A::B` を解析
        sub_segs, rest = _parse_subpath_prefix(item)
        if sub_segs is None:
            return None
        rest = rest.strip()
        if not rest:
            results.append(tuple(sub_segs))
        elif rest.startswith("{") and rest.endswith("}"):
            nested = _expand_brace_group_items(rest[1:-1])
            if nested is None:
                return None
            for tail in nested:
                results.append(tuple(sub_segs) + tail)
        else:
            return None
    return results


def _parse_subpath_prefix(item: str) -> tuple[list[str] | None, str]:
    """波括弧グループ内要素 `A::B` または `A::{...}` の先頭セグメント列と残余を返す。"""
    n = len(item)
    pos = 0
    segs: list[str] = []
    while pos < n:
        pos = _skip_ws(item, pos)
        if pos >= n:
            break
        if item[pos] == "*":
            segs.append("*")
            return segs, item[pos + 1 :]
        if item[pos] == "{":
            return (segs if segs else None), item[pos:]
        m = _IDENT_AT_RE.match(item, pos)
        if m is None:
            return None, ""
        segs.append(m.group(1))
        pos = m.end()
        if pos < n and item[pos] == "<":
            end_angle = _match_rust_angle_bracket(item, pos)
            if end_angle is None:
                return None, ""
            pos = end_angle
        pos = _skip_ws(item, pos)
        if pos >= n:
            break
        if item[pos : pos + 2] == "::":
            pos += 2
            # ターボフィッシュ `::<...>::`
            if pos < n and item[pos] == "<":
                end_angle = _match_rust_angle_bracket(item, pos)
                if end_angle is None or item[end_angle : end_angle + 2] != "::":
                    return None, ""
                pos = end_angle + 2
            continue
        return None, ""
    return (segs if segs else None), ""


def _scan_angle_interior_paths(
    text: str,
    angle_start: int,
    angle_end: int,
    base_offset: int,
    outer_start: int | None = None,
) -> list[tuple[int, int, str, tuple[str, ...]]]:
    """`<...>` 内側スライスから `::` パスを元テキスト座標と最外郭開始位置付きで再帰抽出する。"""
    if angle_end - angle_start <= 2:
        return []
    return _scan_rust_paths_with_positions(
        text[angle_start + 1 : angle_end - 1],
        base_offset=base_offset + angle_start + 1,
        outer_start=outer_start,
    )


def _scan_brace_inner_angle_paths(
    inner: str,
    inner_base_offset: int,
    outer_start: int | None = None,
) -> list[tuple[int, int, str, tuple[str, ...]]]:
    """波括弧グループ `{...}` 内側に含まれるジェネリクス `<...>` 内の `::` パスを抽出する。"""
    nested: list[tuple[int, int, str, tuple[str, ...]]] = []
    n = len(inner)
    p = 0
    while p < n:
        if inner[p] == "<":
            end_angle = _match_rust_angle_bracket(inner, p)
            if end_angle is not None and "\n" not in inner[p:end_angle]:
                nested.extend(
                    _scan_angle_interior_paths(
                        inner, p, end_angle, inner_base_offset, outer_start=outer_start
                    )
                )
                p = end_angle
                continue
        p += 1
    return nested


def _scan_rust_paths_with_positions(
    text: str,
    base_offset: int = 0,
    outer_start: int | None = None,
) -> list[tuple[int, int, str, tuple[str, ...]]]:
    """テキストから `::` パス（ジェネリクス・ターボフィッシュ・波括弧展開・`*`・`<...>` 内再帰対応）を抽出する。

    戻り値の各タプルは `(start, effective_outer_start, raw, segments)`。
    """
    found: list[tuple[int, int, str, tuple[str, ...]]] = []
    n = len(text)
    pos = 0
    while pos < n:
        ch = text[pos]
        if not _is_ascii_ident_start(ch):
            pos += 1
            continue
        # ASCII 識別子の途中開始を防ぐ（直前が日本語等の非 ASCII 文字なら開始を許可する）
        if pos > 0 and _is_ascii_ident_char(text[pos - 1]):
            pos += 1
            continue
        m = _IDENT_AT_RE.match(text, pos)
        if m is None:
            pos += 1
            continue

        start = pos
        abs_start = base_offset + start
        eff_outer = outer_start if outer_start is not None else abs_start
        segs = [m.group(1)]
        cur = m.end()
        advance_to = cur
        has_path_sep = False
        brace_expanded = False
        nested_found: list[tuple[int, int, str, tuple[str, ...]]] = []

        while cur < n:
            probe = cur
            # ジェネリクス `Type<...>::`（直後に `::` がある場合のみ消費し、内側も再帰走査する）
            if probe < n and text[probe] == "<":
                end_angle = _match_rust_angle_bracket(text, probe)
                if (
                    end_angle is not None
                    and "\n" not in text[probe:end_angle]
                    and text[end_angle : end_angle + 2] == "::"
                ):
                    nested_found.extend(
                        _scan_angle_interior_paths(
                            text, probe, end_angle, base_offset, outer_start=eff_outer
                        )
                    )
                    probe = end_angle

            if text[probe : probe + 2] != "::":
                break
            after_sep = probe + 2

            # ターボフィッシュ `::<...>::` または末尾ターボフィッシュ `::<...>`
            if after_sep < n and text[after_sep] == "<":
                end_angle = _match_rust_angle_bracket(text, after_sep)
                if end_angle is not None and "\n" not in text[after_sep:end_angle]:
                    nested_found.extend(
                        _scan_angle_interior_paths(
                            text, after_sep, end_angle, base_offset, outer_start=eff_outer
                        )
                    )
                    if text[end_angle : end_angle + 2] == "::":
                        after_sep = end_angle + 2
                    else:
                        # 末尾ターボフィッシュは外側 `raw` へ混入させず `cur` を据え置き、`<...>` 先へ進める
                        advance_to = max(advance_to, end_angle)
                        break
                else:
                    break

            # 波括弧グループ `Prefix::{A, B}`
            if after_sep < n and text[after_sep] == "{":
                end_brace = _skip_rust_balanced(text, after_sep, "{", "}")
                if end_brace > after_sep + 1 and text[end_brace - 1] == "}":
                    inner = text[after_sep + 1 : end_brace - 1]
                    expanded = _expand_brace_group_items(inner)
                    if expanded:
                        prefix_str = "::".join(segs)
                        for tail in expanded:
                            full = tuple(segs) + tail
                            if len(full) >= 2:
                                raw_item = (
                                    f"{prefix_str}::{'::'.join(tail)}"
                                    if tail
                                    else prefix_str
                                )
                                found.append((abs_start, eff_outer, raw_item, full))
                        nested_found.extend(
                            _scan_brace_inner_angle_paths(
                                inner,
                                base_offset + after_sep + 1,
                                outer_start=eff_outer,
                            )
                        )
                        cur = end_brace
                        advance_to = max(advance_to, end_brace)
                        brace_expanded = True
                        break
                break

            # ワイルドカード `Type::*`
            if after_sep < n and text[after_sep] == "*":
                segs.append("*")
                has_path_sep = True
                cur = after_sep + 1
                advance_to = max(advance_to, cur)
                break

            # 通常セグメント
            nm = _IDENT_AT_RE.match(text, after_sep)
            if nm is None:
                break
            segs.append(nm.group(1))
            has_path_sep = True
            cur = nm.end()
            advance_to = max(advance_to, cur)

        if not brace_expanded and has_path_sep and len(segs) >= 2:
            found.append((abs_start, eff_outer, text[start:cur], tuple(segs)))
        if nested_found:
            found.extend(nested_found)
        pos = max(cur, advance_to, pos + 1)
    return found


@dataclass
class _FileSymbols:
    rel_posix: str
    is_test_file: bool
    idents: set[str]
    defined_types: dict[str, set[str]]
    type_members: dict[str, set[str]]
    impl_traits: dict[str, set[str]]
    exact_pairs: set[tuple[str, str]]


def _extract_file_symbols(
    rel_posix: str,
    rel_from_crates: Path,
    text: str,
    is_test_file: bool,
) -> _FileSymbols:
    """コメント/文字列を空白化済みの 1 ファイル分から Rust シンボル情報を抽出する。"""
    idents: set[str] = {m.group(1) for m in _IDENT_RE.finditer(text)}
    defined_types: dict[str, set[str]] = {}
    type_members: dict[str, set[str]] = {}
    impl_traits: dict[str, set[str]] = {}
    exact_pairs: set[tuple[str, str]] = set()

    # クレート名（`crates/<crate-name>/...`）およびモジュール由来の識別子を登録する
    parts = rel_from_crates.parts
    if parts:
        crate_ident = parts[0].replace("-", "_")
        idents.add(crate_ident)
        defined_types.setdefault(crate_ident, set()).add("mod")
    if len(parts) >= 3 and parts[1] == "src":
        for dir_part in parts[2:-1]:
            if dir_part != "tests":
                idents.add(dir_part)
                defined_types.setdefault(dir_part, set()).add("mod")
        stem = rel_from_crates.stem
        if stem not in ("lib", "main", "mod", "tests") and not stem.endswith("_tests"):
            idents.add(stem)
            defined_types.setdefault(stem, set()).add("mod")

    # impl ブロックから関連アイテムとトレイト実装を抽出し、ブロック範囲を記録する
    assoc_type_scopes: list[tuple[int, int]] = []
    for m in _IMPL_KW_RE.finditer(text):
        if not _is_impl_item_start(text, m.start()):
            continue
        p = _skip_ws(text, m.end())
        if p < len(text) and text[p] == "<":
            end_angle = _match_rust_angle_bracket(text, p)
            if end_angle is None:
                continue
            p = end_angle
        brace = _find_item_body_brace(text, p)
        if brace is None:
            continue
        assoc_type_scopes.append(brace)
        header = text[p : brace[0]]
        where_split = _split_top_level_keyword(header, "where")
        if where_split is not None:
            header = where_split[0]
        for_split = _split_top_level_keyword(header, "for")
        trait_name: str | None = None
        if for_split is not None:
            trait_name = _extract_target_type_name(for_split[0])
            target_type = _extract_target_type_name(for_split[1])
        else:
            target_type = _extract_target_type_name(header)
        if not target_type:
            continue
        if trait_name:
            impl_traits.setdefault(target_type, set()).add(trait_name)
        body = text[brace[0] + 1 : brace[1] - 1]
        members = _extract_block_members(body)
        if members:
            type_members.setdefault(target_type, set()).update(members)

    # struct / enum / trait / union / mod / type 定義とメンバーを抽出
    pending_type_defs: list[tuple[str, int]] = []
    for m in _DEF_ITEM_RE.finditer(text):
        kind = m.group(1)
        name = m.group(2)
        if kind == "type":
            pending_type_defs.append((name, m.start()))
            continue
        defined_types.setdefault(name, set()).add(kind)
        if kind in ("struct", "union", "enum", "trait"):
            brace = _find_item_body_brace(text, m.end())
            if brace is None:
                continue
            if kind == "trait":
                assoc_type_scopes.append(brace)
            body = text[brace[0] + 1 : brace[1] - 1]
            if kind in ("struct", "union"):
                members = _extract_struct_or_union_fields(body)
            elif kind == "enum":
                members = _extract_enum_variants(body)
            else:
                members = _extract_block_members(body)
            if members:
                type_members.setdefault(name, set()).update(members)

    # `impl` / `trait` 本体内の関連型 `type Foo = ...;` は型エイリアス定義として `defined_types` へ混ぜない
    for name, pos in pending_type_defs:
        if any(start < pos < end for start, end in assoc_type_scopes):
            continue
        defined_types.setdefault(name, set()).add("type")

    # ソース内に出現する `A::B` / `A::<...>::B` / `A::{B, C}` ペアを収集（マクロ生成メンバー対応）
    for _, _, _, segs in _scan_rust_paths_with_positions(text):
        for i in range(len(segs) - 1):
            lhs = segs[i]
            rhs = segs[i + 1]
            if lhs not in _IGNORED_PATH_SEGMENTS and rhs not in _IGNORED_PATH_SEGMENTS:
                exact_pairs.add((lhs, rhs))

    return _FileSymbols(
        rel_posix=rel_posix,
        is_test_file=is_test_file,
        idents=idents,
        defined_types=defined_types,
        type_members=type_members,
        impl_traits=impl_traits,
        exact_pairs=exact_pairs,
    )


@dataclass(frozen=True)
class _IndexedRustScope:
    idents: frozenset[str]
    defined_types: dict[str, frozenset[str]]
    type_members: dict[str, frozenset[str]]
    exact_pairs: frozenset[tuple[str, str]]
    file_idents: dict[str, frozenset[str]]

    def match_files(self, ref_file_path: str) -> list[str]:
        norm = ref_file_path.replace("\\", "/")
        while norm.startswith("./"):
            norm = norm[2:]
        suffix = "/" + norm
        return [
            fp
            for fp in self.file_idents
            if fp == norm or fp.endswith(suffix)
        ]


def _build_scope(file_syms: list[_FileSymbols]) -> _IndexedRustScope:
    idents: set[str] = set()
    defined_types: dict[str, set[str]] = {}
    type_members: dict[str, set[str]] = {}
    impl_traits: dict[str, set[str]] = {}
    exact_pairs: set[tuple[str, str]] = set()
    file_idents: dict[str, frozenset[str]] = {}

    for fs in file_syms:
        idents.update(fs.idents)
        for name, kinds in fs.defined_types.items():
            defined_types.setdefault(name, set()).update(kinds)
        for name, members in fs.type_members.items():
            type_members.setdefault(name, set()).update(members)
        for name, traits in fs.impl_traits.items():
            impl_traits.setdefault(name, set()).update(traits)
        exact_pairs.update(fs.exact_pairs)
        file_idents[fs.rel_posix] = frozenset(fs.idents)

    # `impl Trait for Type` のトレイト側デフォルトメソッド・関連型を型メンバーへマージする
    for target_type, traits in impl_traits.items():
        merged = type_members.setdefault(target_type, set())
        for trait_name in traits:
            trait_members = type_members.get(trait_name)
            if trait_members:
                merged.update(trait_members)

    return _IndexedRustScope(
        idents=frozenset(idents),
        defined_types={k: frozenset(v) for k, v in defined_types.items()},
        type_members={k: frozenset(v) for k, v in type_members.items()},
        exact_pairs=frozenset(exact_pairs),
        file_idents=file_idents,
    )


class RustSymbolIndex:
    """`crates/` 配下の Rust シンボル索引（本番用を即時構築し、テスト込み索引を遅延構築する）。"""

    def __init__(
        self,
        prod_scope: _IndexedRustScope,
        prod_file_syms: list[_FileSymbols],
        deferred_all_sources: list[tuple[str, Path, str, bool]],
    ) -> None:
        self.prod_scope = prod_scope
        self._prod_file_syms = prod_file_syms
        self._deferred_all_sources = deferred_all_sources
        self._all_scope: _IndexedRustScope | None = None

    @classmethod
    def from_root(cls, root: Path) -> RustSymbolIndex:
        crates_dir = root / "crates"
        if not crates_dir.is_dir():
            empty = _build_scope([])
            return cls(empty, [], [])

        prod_file_syms: list[_FileSymbols] = []
        deferred_all_sources: list[tuple[str, Path, str, bool]] = []

        for dirpath, dirnames, filenames in os.walk(crates_dir):
            dirnames[:] = sorted(
                d for d in dirnames if d not in SKIP_DIR_NAMES
            )
            for fname in sorted(filenames):
                if not fname.endswith(".rs"):
                    continue
                path = Path(dirpath) / fname
                rel_from_root = path.relative_to(root)
                rel_from_crates = path.relative_to(crates_dir)
                rel_posix = rel_from_root.as_posix()
                is_test = _is_rust_test_file(rel_from_crates)

                try:
                    raw = read_text(path)
                except (OSError, UnicodeDecodeError):
                    continue
                blanked = _blank_rust_comments_and_strings(raw)

                if is_test:
                    deferred_all_sources.append(
                        (rel_posix, rel_from_crates, blanked, True)
                    )
                    continue

                prod_text = _strip_cfg_test_items(blanked)
                fs = _extract_file_symbols(
                    rel_posix, rel_from_crates, prod_text, is_test_file=False
                )
                prod_file_syms.append(fs)
                # `#[cfg(test)]` 除外が実際に発生したファイルだけテスト込み再解析対象へ積む
                if prod_text != blanked:
                    deferred_all_sources.append(
                        (rel_posix, rel_from_crates, blanked, False)
                    )

        return cls(_build_scope(prod_file_syms), prod_file_syms, deferred_all_sources)

    def all_scope(self) -> _IndexedRustScope:
        """テストコード（テストファイルおよび `#[cfg(test)]` ブロック）を含む索引を返す。"""
        if self._all_scope is not None:
            return self._all_scope
        if not self._deferred_all_sources:
            self._all_scope = self.prod_scope
            return self._all_scope

        replaced_paths = {rel_posix for rel_posix, _, _, _ in self._deferred_all_sources}
        all_syms: list[_FileSymbols] = [
            fs for fs in self._prod_file_syms if fs.rel_posix not in replaced_paths
        ]
        for rel_posix, rel_from_crates, blanked, is_test in self._deferred_all_sources:
            all_syms.append(
                _extract_file_symbols(
                    rel_posix, rel_from_crates, blanked, is_test_file=is_test
                )
            )
        self._all_scope = _build_scope(all_syms)
        return self._all_scope


@dataclass(frozen=True)
class RustInvariantRef:
    kind: str  # "path" | "file_symbol"
    raw: str
    segments: tuple[str, ...]
    file_path: str | None
    cfg_test: bool


def _is_cfg_test_qualified(text: str, match_start: int) -> bool:
    """`match_start` の直前がテスト専用 `#[cfg(...)]` 直接修飾かを判定する。"""
    window_start = max(0, match_start - 260)
    window = text[window_start:match_start]
    cfg_idx = window.rfind("#[cfg(")
    if cfg_idx < 0:
        return False
    open_paren = cfg_idx + 5  # `#[cfg(` の `(`
    close_paren_after = _skip_rust_balanced(window, open_paren, "(", ")")
    if close_paren_after <= open_paren + 1 or window[close_paren_after - 1] != ")":
        return False
    expr = window[open_paren + 1 : close_paren_after - 1]
    k = _skip_ws(window, close_paren_after)
    if k >= len(window) or window[k] != "]":
        return False
    # 索引側 `_strip_cfg_test_items` と同一の判定器で test 専用属性か確認する
    if _eval_cfg_non_test(expr) is not False:
        return False
    tail = window[k + 1 :]
    return _CFG_TEST_AFTER_ATTR_RE.fullmatch(tail) is not None


def _consume_file_symbol_suffix(
    text: str,
    after_sep: int,
    file_path: str,
) -> tuple[
    int,
    list[tuple[str, tuple[str, ...]]],
    list[tuple[int, int, str, tuple[str, ...]]],
]:
    """`file.rs::` 直後のシンボル連鎖・ワイルドカード・波括弧グループ・`<...>` 内再帰パスを解析する。"""
    n = len(text)
    if after_sep >= n:
        return after_sep, [], []

    # `file.rs::*`
    if text[after_sep] == "*":
        return after_sep + 1, [(f"{file_path}::*", ("*",))], []

    # `file.rs::{a, b, Type::member}`
    if text[after_sep] == "{":
        end_brace = _skip_rust_balanced(text, after_sep, "{", "}")
        if end_brace > after_sep + 1 and text[end_brace - 1] == "}":
            inner = text[after_sep + 1 : end_brace - 1]
            expanded = _expand_brace_group_items(inner)
            if expanded:
                items = [
                    (f"{file_path}::{'::'.join(tail)}", tail)
                    for tail in expanded
                    if tail
                ]
                nested = _scan_brace_inner_angle_paths(inner, after_sep + 1)
                return end_brace, items, nested
        return after_sep, [], []

    # `file.rs::symbol`, `file.rs::Type::member`, `file.rs::Type::{a, b}`, `file.rs::func::<T>()`
    m1 = _IDENT_AT_RE.match(text, after_sep)
    if m1 is None:
        return after_sep, [], []

    segs = [m1.group(1)]
    cur = m1.end()
    mask_end = cur
    brace_items: list[tuple[str, tuple[str, ...]]] = []
    nested: list[tuple[int, int, str, tuple[str, ...]]] = []

    while cur < n:
        probe = cur
        if probe < n and text[probe] == "<":
            end_angle = _match_rust_angle_bracket(text, probe)
            if (
                end_angle is not None
                and "\n" not in text[probe:end_angle]
                and text[end_angle : end_angle + 2] == "::"
            ):
                nested.extend(_scan_angle_interior_paths(text, probe, end_angle, 0))
                probe = end_angle

        if text[probe : probe + 2] != "::":
            break
        next_pos = probe + 2

        if next_pos < n and text[next_pos] == "<":
            end_angle = _match_rust_angle_bracket(text, next_pos)
            if end_angle is not None and "\n" not in text[next_pos:end_angle]:
                nested.extend(_scan_angle_interior_paths(text, next_pos, end_angle, 0))
                if text[end_angle : end_angle + 2] == "::":
                    next_pos = end_angle + 2
                else:
                    mask_end = max(mask_end, end_angle)
                    break
            else:
                break

        if next_pos < n and text[next_pos] == "{":
            end_brace = _skip_rust_balanced(text, next_pos, "{", "}")
            if end_brace > next_pos + 1 and text[end_brace - 1] == "}":
                inner = text[next_pos + 1 : end_brace - 1]
                expanded = _expand_brace_group_items(inner)
                if expanded:
                    prefix_str = f"{file_path}::{'::'.join(segs)}"
                    for tail in expanded:
                        full = tuple(segs) + tail
                        raw_item = (
                            f"{prefix_str}::{'::'.join(tail)}" if tail else prefix_str
                        )
                        brace_items.append((raw_item, full))
                    nested.extend(_scan_brace_inner_angle_paths(inner, next_pos + 1))
                    cur = end_brace
                    mask_end = max(mask_end, end_brace)
                    break
            break

        if next_pos < n and text[next_pos] == "*":
            segs.append("*")
            cur = next_pos + 1
            mask_end = max(mask_end, cur)
            break

        nm = _IDENT_AT_RE.match(text, next_pos)
        if nm is None:
            break
        segs.append(nm.group(1))
        cur = nm.end()
        mask_end = max(mask_end, cur)

    if brace_items:
        return mask_end, brace_items, nested
    return mask_end, [(f"{file_path}::{text[after_sep:cur]}", tuple(segs))], nested


def extract_rust_invariant_refs(text: str) -> list[RustInvariantRef]:
    """自然文テキストから Rust 参照（`file.rs::...` と `::` パス）を抽出する。"""
    refs: list[RustInvariantRef] = []

    # (a) `file.rs::symbol` / `file.rs::Type::member` / `file.rs::{a, b}` を先に抽出して空白マスクする
    chars = list(text)
    cursor = 0
    for m in _FILE_PREFIX_RE.finditer(text):
        if m.start() < cursor:
            continue
        file_path = m.group(1)
        mask_end, file_items, nested_paths = _consume_file_symbol_suffix(
            text, m.end(), file_path
        )
        if not file_items:
            continue
        cfg_test = _is_cfg_test_qualified(text, m.start())
        for raw_item, segs in file_items:
            refs.append(
                RustInvariantRef(
                    kind="file_symbol",
                    raw=raw_item,
                    segments=segs,
                    file_path=file_path,
                    cfg_test=cfg_test,
                )
            )
        for nested_start, nested_outer_start, nested_raw, nested_segs in nested_paths:
            refs.append(
                RustInvariantRef(
                    kind="path",
                    raw=nested_raw,
                    segments=nested_segs,
                    file_path=None,
                    cfg_test=(
                        cfg_test
                        or _is_cfg_test_qualified(text, nested_start)
                        or _is_cfg_test_qualified(text, nested_outer_start)
                    ),
                )
            )
        for idx in range(m.start(), mask_end):
            if chars[idx] != "\n":
                chars[idx] = " "
        cursor = mask_end
    masked = "".join(chars)

    # (b) 波括弧展開 `Prefix::{A, B}` および (c) 通常 `::` パスを抽出
    for start, outer_start, raw, segs in _scan_rust_paths_with_positions(masked):
        refs.append(
            RustInvariantRef(
                kind="path",
                raw=raw,
                segments=segs,
                file_path=None,
                cfg_test=(
                    _is_cfg_test_qualified(text, start)
                    or (
                        outer_start != start
                        and _is_cfg_test_qualified(text, outer_start)
                    )
                ),
            )
        )
    return refs


def _check_path_segments(
    q_name: str,
    raw: str,
    segments: tuple[str, ...],
    scope: _IndexedRustScope,
    add_error,
) -> None:
    """2 段階照合（全セグメント実在 + 具象型メンバー結合）を実行する。"""
    # 1 段階目: `crate` / `super` / `self` / `*` 以外の全セグメントが索引に実在すること
    # （具象型末尾の標準 derive/trait メソッドはソース未出現でも 2 段階目と同様に許容する）
    last_is_std_trait_method = (
        len(segments) >= 2
        and segments[-1] in STD_DERIVE_OR_TRAIT_METHODS
        and bool(
            (lhs_kinds := scope.defined_types.get(segments[-2]))
            and lhs_kinds <= _CONCRETE_TYPE_KINDS
        )
    )
    missing = [
        seg
        for seg_idx, seg in enumerate(segments)
        if seg not in _IGNORED_PATH_SEGMENTS
        and seg not in scope.idents
        and not (last_is_std_trait_method and seg_idx == len(segments) - 1)
    ]
    if missing:
        missing_str = ", ".join(f"`{s}`" for s in missing)
        add_error(
            f".agents/invariants.json: `{q_name}` の Rust 識別子 `{raw}` に"
            f"未定義セグメント {missing_str} が含まれる"
        )
        return

    # 2 段階目: 末尾 2 セグメント `(lhs, rhs)` で `lhs` が具象型定義のみの場合のメンバー結合検査
    if len(segments) >= 2:
        lhs, rhs = segments[-2], segments[-1]
        if rhs != "*":
            lhs_kinds = scope.defined_types.get(lhs)
            if lhs_kinds and lhs_kinds <= _CONCRETE_TYPE_KINDS:
                members = scope.type_members.get(lhs, frozenset())
                if (
                    rhs not in members
                    and (lhs, rhs) not in scope.exact_pairs
                    and rhs not in STD_DERIVE_OR_TRAIT_METHODS
                ):
                    add_error(
                        f".agents/invariants.json: `{q_name}` の Rust 識別子 `{raw}` で"
                        f"型 `{lhs}` にメンバー `{rhs}` が存在しない"
                    )


def check_invariant_rust_identifiers(
    q_name: str,
    texts: list[str],
    index: RustSymbolIndex,
) -> tuple[int, list[str]]:
    """単一 invariant エントリ内の Rust 識別子参照を検証し `(検査件数, エラー一覧)` を返す。"""
    checked = 0
    errors: list[str] = []
    seen_errors: set[str] = set()

    def add_error(msg: str) -> None:
        if msg not in seen_errors:
            seen_errors.add(msg)
            errors.append(msg)

    for text in texts:
        if not text:
            continue
        for ref in extract_rust_invariant_refs(text):
            scope = index.all_scope() if ref.cfg_test else index.prod_scope

            if ref.kind == "file_symbol":
                checked += 1
                assert ref.file_path is not None
                matched_files = scope.match_files(ref.file_path)
                if not matched_files:
                    add_error(
                        f".agents/invariants.json: `{q_name}` の Rust 参照 `{ref.raw}` に対応する"
                        f"ファイル `{ref.file_path}` が crates/ 配下に存在しない"
                    )
                    continue
                head_symbol = ref.segments[0]
                if head_symbol != "*" and not any(
                    head_symbol in scope.file_idents[fp] for fp in matched_files
                ):
                    add_error(
                        f".agents/invariants.json: `{q_name}` の Rust 参照 `{ref.raw}` の"
                        f"シンボル `{head_symbol}` が対象ファイルに存在しない"
                    )
                    continue
                # `file.rs::Type::member` のように 2 セグメント以上続く場合はパス 2 段階照合も適用する
                if len(ref.segments) >= 2:
                    _check_path_segments(q_name, ref.raw, ref.segments, scope, add_error)
                continue

            # path 参照: 標準・外部クレート許可リスト（ただし内部定義があれば検査対象に残す）
            first = ref.segments[0]
            if (
                first not in scope.defined_types
                and (first in STD_RUST_PREFIXES or first in EXTERNAL_CRATE_PREFIXES)
            ):
                continue

            checked += 1
            _check_path_segments(q_name, ref.raw, ref.segments, scope, add_error)

    return checked, errors


_UNQUALIFIED_RUST_CALL_RE = re.compile(
    r"(?<![A-Za-z0-9_:])([a-z][a-z0-9]*(?:_[a-z0-9]+)+)"
)


def _is_bare_self_receiver(text: str, ident_start: int) -> bool:
    """`ident_start` の直前が独立した `self.`（`foo.self.` や `my_self.` を除く）かを判定する。"""
    if ident_start < 5 or text[ident_start - 5 : ident_start] != "self.":
        return False
    if ident_start == 5:
        return True
    ch = text[ident_start - 6]
    return not (ch.isalnum() or ch in "_.")


def _mask_qualified_rust_refs(text: str) -> str:
    """`file.rs::...` と `::` 修飾パス（波括弧・ジェネリクス含む）を等長空白でマスクする。"""
    chars = list(text)
    cursor = 0
    for m in _FILE_PREFIX_RE.finditer(text):
        if m.start() < cursor:
            continue
        mask_end, file_items, _ = _consume_file_symbol_suffix(
            text, m.end(), m.group(1)
        )
        if not file_items:
            continue
        for idx in range(m.start(), mask_end):
            if chars[idx] != "\n":
                chars[idx] = " "
        cursor = mask_end

    masked = "".join(chars)
    out = list(masked)
    n = len(masked)
    i = 0
    while i < n - 1:
        if masked[i] != ":" or masked[i + 1] != ":":
            i += 1
            continue
        j = i + 2
        end = j
        if j < n and masked[j] == "{":
            brace_end = _skip_rust_balanced(masked, j, "{", "}")
            if (
                brace_end > j + 1
                and masked[brace_end - 1] == "}"
                and _expand_brace_group_items(masked[j + 1 : brace_end - 1])
            ):
                end = brace_end
        elif j < n and masked[j] == "<":
            angle_end = _match_rust_angle_bracket(masked, j)
            if angle_end is not None and "\n" not in masked[j:angle_end]:
                end = angle_end
        else:
            ident_m = _IDENT_AT_RE.match(masked, j)
            if ident_m is not None:
                end = ident_m.end()
        for idx in range(i, end):
            if out[idx] != "\n":
                out[idx] = " "
        i = end
    return "".join(out)


def extract_unqualified_rust_calls(text: str) -> list[tuple[str, bool]]:
    """非修飾の `snake_case()`（ターボフィッシュ `::<...>()`・`self.snake_case()` 含む）を `(名前, cfg_test)` で抽出する。"""
    masked = _mask_qualified_rust_refs(text)
    calls: list[tuple[str, bool]] = []
    for m in _UNQUALIFIED_RUST_CALL_RE.finditer(masked):
        end = m.end()
        is_call = end < len(masked) and masked[end] == "("
        if not is_call and text[end : end + 3] == "::<":
            angle_end = _match_rust_angle_bracket(text, end + 2)
            is_call = (
                angle_end is not None
                and "\n" not in text[end:angle_end]
                and angle_end < len(text)
                and text[angle_end] == "("
            )
        if not is_call:
            continue
        start = m.start()
        cfg_start = start
        # `a.as_any()` 等の任意レシーバ呼び出しは外部・トレイトメソッドの誤検知を避けるため除外し、
        # 単独の `self.foo_bar()` のみ対象に含める。
        if start > 0 and masked[start - 1] == ".":
            if not _is_bare_self_receiver(masked, start):
                continue
            cfg_start = start - 5
        calls.append((m.group(1), _is_cfg_test_qualified(text, cfg_start)))
    return calls


def check_invariant_unqualified_rust_calls(
    q_name: str,
    texts: list[str],
    index: RustSymbolIndex,
    target_files: frozenset[str],
) -> list[str]:
    """`path_globs` 配下の Rust 実装に照らし、非修飾 `snake_case()` の不在候補 WARN を返す。"""
    if not target_files:
        return []
    warnings: list[str] = []
    seen_warnings: set[str] = set()
    prod_local: set[str] = set()
    for fp in target_files:
        prod_local.update(index.prod_scope.file_idents.get(fp, ()))
    all_local: set[str] | None = None

    def add_warn(msg: str) -> None:
        if msg not in seen_warnings:
            seen_warnings.add(msg)
            warnings.append(msg)

    for text in texts:
        if not text:
            continue
        for name, cfg_test in extract_unqualified_rust_calls(text):
            if name in STD_DERIVE_OR_TRAIT_METHODS:
                continue
            if cfg_test:
                scope = index.all_scope()
                if all_local is None:
                    all_local = set()
                    for fp in target_files:
                        all_local.update(scope.file_idents.get(fp, ()))
                local_idents = all_local
                target_label = "path_globs 配下の Rust 実装（テスト込み）"
            else:
                scope = index.prod_scope
                local_idents = prod_local
                target_label = "path_globs 配下の非テスト Rust 実装"

            if name in local_idents:
                continue
            if name not in scope.idents:
                add_warn(
                    f".agents/invariants.json: `{q_name}` の非修飾呼び出し `{name}()` が"
                    f" {target_label}および crates/ 全体に存在しない"
                    "（Type::member または file.rs::Symbol へ修飾してください）"
                )
            else:
                add_warn(
                    f".agents/invariants.json: `{q_name}` の非修飾呼び出し `{name}()` が"
                    f" {target_label}に存在しない"
                    "（他ファイルには存在。Type::member または file.rs::Symbol へ修飾してください）"
                )
    return warnings
