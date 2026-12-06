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

実装しているチェック（移行前の番号を維持）:
    1. Rust generate_handler! ↔ src/ の invoke()
    2. Rust emit* ↔ フロントエンド listen* のイベント名引数
    4. i18n の ja リソースキー ↔ フロントエンドの t() 参照
    4b. GPUI i18n（JA_MESSAGES / EN_MESSAGES）↔ crates/ytb-gpui/src/ の参照・プレースホルダ
    5. Rust テスト ID（DB-XX-NN）のコード側重複と #[test] 直下配置
    7. ci.yml の集約ジョブ ci-status の needs・if: always()・changes 契約
    11. .test.ts のテスト ID（LP-NN 系）の宣言・索引・重複
    12. capabilities の windows glob ↔ コード側の窓ラベル
    13. 拡張・識別子定数（ホスト名・拡張 ID 導出一致・スキーム・バージョン）
    14. 残存 Markdown のリンク切れ検証
    18. テキスト健全性（U+FFFD・競合マーカー）と JSON/XML 構文
    19. Rust モジュールの循環依存と下位共有層からの逆参照（rust_cycle_check.py へ分離）
    20. 開発資産および不変条件の整合（.devin/skills・scripts/README.md・onCommitted 空コールバック禁止）

見出しへの anchor は節番号ではなく見出し語で行い、節の採番が変わっても
追従できるようにする。
"""

from __future__ import annotations

import base64
import fnmatch
import hashlib
import json
import re
import sys
import xml.etree.ElementTree as ET
from dataclasses import dataclass
from pathlib import Path

_SCRIPTS_DIR = Path(__file__).resolve().parent
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))

import ci_changes  # noqa: E402
from rust_cycle_check import (  # noqa: E402
    _blank_rust_comments_and_strings,
    _eval_cfg_non_test,
    _strip_cfg_test_items,
    check_rust_module_cycles as _check_rust_module_cycles_impl,
)

ROOT = Path(__file__).resolve().parent.parent
USER_GUIDE_MD = ROOT / "docs" / "user-guide.md"
LIB_RS = ROOT / "src-tauri" / "src" / "lib.rs"
I18N_TS = ROOT / "src" / "lib" / "i18n.ts"
I18N_JA_TS = ROOT / "src" / "lib" / "i18n-ja.ts"
I18N_EN_TS = ROOT / "src" / "lib" / "i18n-en.ts"
I18N_FILES = {I18N_TS, I18N_JA_TS, I18N_EN_TS}
SRC_TAURI = ROOT / "src-tauri" / "src"
SRC_TAURI_TESTS = ROOT / "src-tauri" / "tests"
SRC_YTB_CORE = ROOT / "crates" / "ytb-core" / "src"
SRC_YTB_CORE_TESTS = ROOT / "crates" / "ytb-core" / "tests"
SRC_YTB_GPUI = ROOT / "crates" / "ytb-gpui" / "src"
SRC_FRONTEND = ROOT / "src"
EXTENSION_DIR = ROOT / "extension"
TAURI_CONF = ROOT / "src-tauri" / "tauri.conf.json"
CAPABILITIES_DIR = ROOT / "src-tauri" / "capabilities"
WHEEL_LUA = ROOT / "crates" / "ytb-core" / "mpv" / "wheel.lua"
WORKFLOWS_DIR = ROOT / ".github" / "workflows"
DOCS_DIR = ROOT / "docs"
SCRIPTS_DIR = ROOT / "scripts"

OK = "OK"
WARN = "WARN"
ERROR = "ERROR"

RUST_UPPER_MODULES = frozenset({"lib", "main", "commands", "error"})
RUST_SHARED_MODULES = frozenset({"db", "model", "util"})


@dataclass
class Findings:
    items: list[tuple[str, str]]  # (level, message)

    def ok(self, message: str) -> None:
        self.items.append((OK, message))

    def warn(self, message: str) -> None:
        self.items.append((WARN, message))

    def error(self, message: str) -> None:
        self.items.append((ERROR, message))

    def worst(self) -> str:
        if any(level == ERROR for level, _ in self.items):
            return ERROR
        if any(level == WARN for level, _ in self.items):
            return WARN
        return OK


def read_text(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def iter_files(root: Path, suffixes: tuple[str, ...]) -> list[Path]:
    return sorted(
        p for p in root.rglob("*") if p.is_file() and p.suffix in suffixes
    )


def extract_section(text: str, heading_re: str) -> str:
    """見出し語が heading_re に一致する節を返す（同レベル以上の次の見出しまで）。

    一致する節が無ければ空文字列を返す。
    """
    lines = text.splitlines()
    start = None
    level = 0
    for i, line in enumerate(lines):
        m = re.match(r"^(#{1,6})\s+(.*)$", line)
        if not m:
            continue
        if start is None:
            if re.search(heading_re, m.group(2)):
                start = i
                level = len(m.group(1))
        elif len(m.group(1)) <= level:
            return "\n".join(lines[start:i])
    if start is None:
        return ""
    return "\n".join(lines[start:])


def names_in_cell(cell: str) -> list[str]:
    """第 1 セルの `name` トークンを取り、`/` 区切りの複数記載を展開する。

    `playlist_*` のような末尾 `*` はそのまま返し、呼び出し側で glob
    として解釈する。
    """
    names = []
    for tok in re.findall(r"`([^`]+)`", cell):
        for part in tok.split("/"):
            part = part.strip()
            if part:
                names.append(part)
    return names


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


# ---------------------------------------------------------------------------
# チェック 1: generate_handler! ↔ src/ の invoke()
# ---------------------------------------------------------------------------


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


def check_commands(
    lib_rs: Path = LIB_RS,
    src_frontend: Path = SRC_FRONTEND,
) -> Findings:
    f = Findings([])

    lib = read_text(lib_rs)
    m = re.search(r"generate_handler!\s*\[(.*?)\]", lib, re.S)
    if not m:
        f.error("lib.rs に generate_handler! ブロックが見つからない")
        return f
    code_names = set(re.findall(r"commands::(\w+)", m.group(1)))

    # フロントエンド本番コードの invoke(...) 呼び出し ↔ generate_handler!
    invoked: set[str] = set()
    dynamic_invokes: list[str] = []
    for path in iter_files(src_frontend, (".ts", ".svelte")):
        if path.name.endswith(".test.ts"):
            continue
        text = strip_comments(read_text(path), path.suffix)
        for mi in re.finditer(r"\binvoke\b", text):
            if mi.start() > 0 and text[mi.start() - 1] == ".":
                continue
            open_paren = find_call_open_paren(text, mi.end())
            if open_paren is None:
                continue
            args = split_call_args(text, open_paren, rust=False)
            if not args:
                continue
            line_no = text.count("\n", 0, mi.start()) + 1
            loc = f"{path.relative_to(ROOT) if path.is_relative_to(ROOT) else path}:{line_no}"
            inner = single_string_literal(args[0])
            if inner is None:
                dynamic_invokes.append(loc)
            else:
                invoked.add(inner)

    for name in sorted(invoked - code_names):
        f.error(f"フロントエンドの invoke `{name}` が generate_handler! に無い")
    for name in sorted(code_names - invoked):
        f.warn(f"コマンド `{name}` が generate_handler! にあるが src/ から invoke されていない")
    for loc in dynamic_invokes:
        f.warn(f"{loc}: invoke のコマンド名が文字列リテラルでなく照合不能")

    if f.worst() == OK:
        f.ok(f"{len(code_names)} 件のコマンド（generate_handler! / src invoke）が整合")
    return f


# ---------------------------------------------------------------------------
# チェック 2: emit / emit_to / listen のイベント名引数
# ---------------------------------------------------------------------------

EVENT_NAME_RE = r"[a-z][a-z0-9_]*://[a-z0-9_]+"
# イベント名を取る関数: emit / emit_all / emit_filter / listen /
# listen_any / once は第 1 引数、emit_to は第 2 引数（第 1 引数は
# 送信先ラベル）。trigger は SQL の CREATE TRIGGER と衝突して
# 誤検出になるため対象外。
EVENT_FN_RE = re.compile(
    r"\b(emit|emit_all|emit_event|emit_filter|listen|listen_any|once|emit_to)\b"
)


def split_call_args(text: str, open_paren: int, rust: bool) -> list[str]:
    """`text[open_paren]` の `(` に対応する呼び出しの引数をトップレベルの
    カンマで分割して返す。

    引数内の文字列リテラルは対として読み飛ばし、入れ子の括弧
    （丸・角・波）は深さを数える。`rust=True` では `'` を char
    リテラル（`'x'` / `'\\x'`）のときだけ引用符として扱い、
    ライフタイムは読み飛ばさない。
    """
    args: list[str] = []
    depth = 1
    start = open_paren + 1
    i = start
    n = len(text)
    while i < n:
        c = text[i]
        if rust and c in "rbc":
            raw_end = _skip_rust_raw_string(text, i)
            if raw_end is not None:
                i = raw_end
                continue
        if c in "\"'`":
            if c == "'" and rust:
                # char リテラルだけスキップ。'a / 'static はライフタイム
                if i + 2 < n and text[i + 2] == "'":
                    i += 3
                    continue
                if i + 3 < n and text[i + 1] == "\\" and text[i + 3] == "'":
                    i += 4
                    continue
                i += 1
                continue
            i += 1
            while i < n:
                if text[i] == "\\":
                    i += 2
                    continue
                if text[i] == c:
                    break
                i += 1
            i += 1
            continue
        if c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
            if depth == 0:
                args.append(text[start:i])
                return args
        elif c == "," and depth == 1:
            args.append(text[start:i])
            start = i + 1
        i += 1
    return args


def single_string_literal(arg: str) -> str | None:
    """引数式が「単一の補間なし文字列リテラル」ならその中身を返す。

    `"x" + y` のような連結、`player://${x}` のような補間、`"x".into()`
    のようなメソッド呼び出しは None を返す（照合不能として警告される）。
    Rust の `r#"..."#` 生文字列と byte string も受理する。
    イベント名にエスケープ・補間は要らないため、`\\` と `${` を含む
    中身も None とする。
    """
    a = arg.strip()
    m = re.match(r'^(?:b?r|rb)?(#*)(["\'`])', a)
    if not m:
        return None
    quote_at = m.end() - 1
    closing = m.group(2) + m.group(1)  # 引用符 + # の順で閉じる（r#"..."#）
    # 引用符で始まり引用符で終わること（後続の式・連結を許さない）
    if not a.endswith(closing) or quote_at + 1 > len(a) - len(closing):
        return None
    inner = a[quote_at + 1 : len(a) - len(closing)]
    if "${" in inner or "\\" in inner:
        return None
    return inner


def _rust_src_files(src_tauri: Path) -> list[Path]:
    """Rust ソース一覧を返す。既定ルート時は `crates/ytb-core/src` と `crates/ytb-gpui/src` も含める。"""
    files: list[Path] = []
    if src_tauri == SRC_TAURI and SRC_YTB_CORE.is_dir():
        files += iter_files(SRC_YTB_CORE, (".rs",))
    if src_tauri == SRC_TAURI and SRC_YTB_GPUI.is_dir():
        files += iter_files(SRC_YTB_GPUI, (".rs",))
    if src_tauri.is_dir():
        files += iter_files(src_tauri, (".rs",))
    return files


def check_events(
    src_tauri: Path = SRC_TAURI,
    src_frontend: Path = SRC_FRONTEND,
) -> Findings:
    f = Findings([])

    emitted_events: set[str] = set()
    listened_events: set[str] = set()
    dynamic_calls: list[str] = []
    targets = _rust_src_files(src_tauri) + [
        p for p in iter_files(src_frontend, (".ts", ".svelte"))
        if not p.name.endswith(".test.ts")
    ]
    for path in targets:
        # EventSink の転送ラッパ（adapters.rs / ports.rs）は動的イベント名を受け取る
        # 定義・転送箇所であり、実際の送出サイト側（emit_event 呼び出し）で検証する。
        # また crates/ytb-gpui の GPUI EventEmitter::emit は Tauri IPC イベントではないため除外する。
        if path.name in ("adapters.rs", "ports.rs") or (
            SRC_YTB_GPUI in path.parents
        ):
            continue
        text = strip_comments(read_text(path), path.suffix)
        rust = path.suffix == ".rs"
        for m in EVENT_FN_RE.finditer(text):
            open_paren = find_call_open_paren(text, m.end(), rust=rust)
            if open_paren is None:
                continue
            fn = m.group(1)
            # イベント名の位置は emit_to / emit_event だけ第 2 引数
            idx = 1 if fn in ("emit_to", "emit_event") else 0
            args = split_call_args(text, open_paren, rust)
            if len(args) <= idx:
                continue
            event_arg = args[idx].strip()
            line_no = text.count("\n", 0, m.start()) + 1
            loc = f"{path.relative_to(ROOT) if path.is_relative_to(ROOT) else path}:{line_no}"
            inner = single_string_literal(event_arg)
            if inner is None:
                dynamic_calls.append(loc)
                continue
            if re.fullmatch(EVENT_NAME_RE, inner):
                if fn.startswith("emit"):
                    emitted_events.add(inner)
                else:
                    listened_events.add(inner)
            else:
                # リテラルなのに `name://` 形式でない = イベント名として静的照合できない命名
                dynamic_calls.append(loc)

    for name in sorted(emitted_events - listened_events):
        f.error(f"イベント `{name}` が emit されているがフロントエンドで listen されていない")
    for name in sorted(listened_events - emitted_events):
        f.error(f"イベント `{name}` が listen されているがバックエンドから emit されていない")
    for loc in dynamic_calls:
        f.warn(f"{loc}: イベント名が `name://` 形式のリテラルでなく照合不能（イベント名はリテラルで書く）")

    if f.worst() == OK:
        code_events = emitted_events | listened_events
        f.ok(f"{len(code_events)} 件のイベント（emit / listen）が整合")
    return f


# ---------------------------------------------------------------------------
# チェック 4: i18n の ja キー ↔ t() 参照
# ---------------------------------------------------------------------------

# t(`prefix.${var}`) のテンプレート参照に対応するドメイン定数。
# 接頭辞ごとの定数配列の全要素にキーがあることを確認する。
DOMAIN_CONSTANTS: dict[str, tuple[str, str]] = {
    "sponsor.cat.": ("src/lib/settings-consts.ts", "SPONSOR_CATEGORIES"),
    "filter.target.": ("src/lib/settings-consts.ts", "FILTER_TARGETS"),
    "filter.kind.": ("src/lib/settings-consts.ts", "FILTER_KINDS"),
}

DOTTED_KEY_RE = re.compile(
    r"""["']([a-zA-Z][a-zA-Z0-9_]*(?:\.[a-zA-Z0-9_]+)+)["']"""
)
TEMPLATE_REF_RE = re.compile(r"\bt\(\s*`([a-zA-Z0-9_.]+)\$\{")


def extract_const_elements(path: Path, name: str) -> list[str] | None:
    """`const NAME = [ "a", "b", ... ]` の要素を返す。見つからなければ None。"""
    text = strip_comments(read_text(path), path.suffix)
    m = re.search(rf"const\s+{name}\s*=\s*\[(.*?)\]", text, re.S)
    if not m:
        return None
    return re.findall(r'"([^"]+)"', m.group(1))


def check_i18n(setting_keys: set[str]) -> Findings:
    f = Findings([])
    i18n_text = read_text(I18N_JA_TS)
    m = re.search(r"const\s+ja\s*=\s*\{(.*?)\}\s*as\s+const", i18n_text, re.S)
    if not m:
        f.error("i18n-ja.ts に `const ja` リソースが見つからない")
        return f
    keys = set(re.findall(r"^\s*\"([^\"]+)\"\s*:", m.group(1), re.M))
    if not keys:
        f.error("i18n-ja.ts の ja リソースからキーを抽出できない")
        return f

    # 静的参照: t("key") / t('key') に限らず、ドット区切りの文字列リテラル
    # 全般を参照として拾う（cond ? "a" : "b" 経由の間接参照を拾うため）。
    # 設定キー（SETTING_* の値）は i18n キーではないので参照から除く。
    static_refs: set[str] = set()
    template_prefixes: set[str] = set()
    # ドメイン名リテラル（"youtube.com" 等）を i18n 参照と誤認しないよう、
    # 末尾セグメントが TLD の文字列は参照から除く。i18n キーは TLD で終わらない
    KNOWN_TLDS = {"com", "net", "org", "be", "io", "dev", "jp", "app"}
    for path in iter_files(SRC_FRONTEND, (".ts", ".svelte")):
        if path in I18N_FILES:
            continue
        text = strip_comments(read_text(path), path.suffix)
        for m2 in DOTTED_KEY_RE.finditer(text):
            lit = m2.group(1)
            if lit.rsplit(".", 1)[-1] in KNOWN_TLDS:
                continue
            if lit not in setting_keys:
                static_refs.add(lit)
        for m3 in TEMPLATE_REF_RE.finditer(text):
            template_prefixes.add(m3.group(1))

    for ref in sorted(static_refs - keys):
        f.error(f"i18n キー `{ref}` が参照されているが ja リソースに無い")

    domain_elements: dict[str, list[str]] = {}
    for prefix in sorted(template_prefixes):
        if not any(k.startswith(prefix) for k in keys):
            f.error(f"テンプレート参照 `{prefix}${{...}}` に一致するキーが無い")
        if prefix in DOMAIN_CONSTANTS:
            rel, const_name = DOMAIN_CONSTANTS[prefix]
            elements = extract_const_elements(ROOT / rel, const_name)
            if elements is None:
                f.error(f"ドメイン定数 {const_name} が {rel} に見つからない")
                continue
            domain_elements[prefix] = elements
            for el in elements:
                if prefix + el not in keys:
                    f.error(f"ドメイン要素 `{el}` のキー `{prefix}{el}` が無い")
        else:
            f.warn(
                f"テンプレート参照 `{prefix}` はドメイン定数の対応表"
                "（DOMAIN_CONSTANTS）に無く、要素網羅を確認できない"
            )

    # ドメイン外の余剰キー（接頭辞は合うが定数配列に無い要素）は警告
    for prefix, elements in domain_elements.items():
        for key in sorted(keys):
            if key.startswith(prefix) and key[len(prefix):] not in elements:
                f.warn(f"キー `{key}` は `{prefix}` 配下だがドメイン定数の要素に無い")

    # 静的・テンプレートのいずれでも到達しないキーは未使用として警告
    def reachable(key: str) -> bool:
        return key in static_refs or any(
            key.startswith(p) for p in template_prefixes
        )

    for key in sorted(k for k in keys if not reachable(k)):
        f.warn(f"キー `{key}` はどこからも参照されていない")

    if f.worst() == OK:
        f.ok(f"{len(keys)} 件のキーが全て参照経路を持つ")
    return f


# ---------------------------------------------------------------------------
# チェック 4b: GPUI i18n（JA_MESSAGES / EN_MESSAGES ↔ crates/ytb-gpui/src/）
# ---------------------------------------------------------------------------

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


def _extract_gpui_placeholders(template: str) -> tuple[set[str], list[str]]:
    """`i18n.rs::format_placeholders` と同じ走査規則で `{...}` を抽出・検証する。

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
    """`i18n.rs` の空白化マスク `code` と原本 `raw` から `(key, value)` 一覧を抽出する。"""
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
    i18n_rs = gpui_src / "i18n.rs"
    if not i18n_rs.is_file():
        f.error(f"GPUI i18n 定義ファイルが見つからない: {i18n_rs}")
        return f

    i18n_raw = read_text(i18n_rs)
    i18n_code = _strip_rust_tests_masked(i18n_raw)
    ja_entries = _parse_gpui_message_table(i18n_code, i18n_raw, "JA_MESSAGES")
    en_entries = _parse_gpui_message_table(i18n_code, i18n_raw, "EN_MESSAGES")
    if not ja_entries:
        f.error("crates/ytb-gpui/src/i18n.rs の JA_MESSAGES からキーを抽出できない")
        return f
    if not en_entries:
        f.error("crates/ytb-gpui/src/i18n.rs の EN_MESSAGES からキーを抽出できない")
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
        if path == i18n_rs:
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


# ---------------------------------------------------------------------------
# チェック 5: テスト ID（DB-XX-NN）
# ---------------------------------------------------------------------------

TEST_ID_DOC_COMMENT_RE = re.compile(r"^\s*///.*?\b(DB-[A-Z]+-\d+)\b")
TEST_ATTR_RE = re.compile(r"^\s*#\[(?:tokio::)?test\]")


def check_test_ids(
    src_tauri: Path = SRC_TAURI,
    src_tauri_tests: Path = SRC_TAURI_TESTS,
) -> Findings:
    f = Findings([])

    rs_files = _rust_src_files(src_tauri)
    if src_tauri_tests.is_dir():
        rs_files += iter_files(src_tauri_tests, (".rs",))
    if src_tauri == SRC_TAURI and SRC_YTB_CORE_TESTS.is_dir():
        rs_files += iter_files(SRC_YTB_CORE_TESTS, (".rs",))

    code_ids: dict[str, list[str]] = {}
    for path in rs_files:
        lines = read_text(path).splitlines()
        rel = path.relative_to(ROOT) if path.is_relative_to(ROOT) else path.name
        for i, line in enumerate(lines):
            for test_id in TEST_ID_DOC_COMMENT_RE.findall(line):
                loc = f"{rel}:{i + 1}"
                code_ids.setdefault(test_id, []).append(loc)
                # ID コメントの直後は `///` の続行を挟んで #[test] /
                # #[tokio::test] が続く規約
                j = i + 1
                while j < len(lines) and lines[j].lstrip().startswith("///"):
                    j += 1
                if j >= len(lines) or not TEST_ATTR_RE.match(lines[j]):
                    f.error(
                        f"{loc}: テスト ID `{test_id}` の直後に "
                        "#[test] / #[tokio::test] が無い"
                    )

    for test_id, locs in sorted(code_ids.items()):
        if len(locs) > 1:
            f.error(f"テスト ID `{test_id}` が重複: {', '.join(locs)}")

    # プレフィクスごとの連番の抜けは報告のみ（判定には含めない）
    by_prefix: dict[str, list[int]] = {}
    for test_id in code_ids:
        prefix, num = test_id.rsplit("-", 1)
        by_prefix.setdefault(prefix, []).append(int(num))
    gap_notes = []
    for prefix, nums in sorted(by_prefix.items()):
        expected = set(range(min(nums), max(nums) + 1))
        missing = sorted(expected - set(nums))
        if missing:
            gap_notes.append(
                f"{prefix}: " + ", ".join(f"{n:02d}" for n in missing)
            )
    if gap_notes:
        f.ok("連番の抜け（報告のみ）: " + " / ".join(gap_notes))

    if f.worst() == OK:
        f.ok(f"{len(code_ids)} 件のテスト ID が正しく配置されている")
    return f
SETTING_CONST_RE = re.compile(r'const\s+(SETTING_\w+)\s*:\s*&str\s*=\s*"([^"]+)"')


def extract_setting_keys() -> dict[str, str]:
    """SETTING_* 定数のキー名 → 定数名の対応を返す。"""
    keys: dict[str, str] = {}
    for path in _rust_src_files(SRC_TAURI):
        for m in SETTING_CONST_RE.finditer(
            strip_comments(read_text(path), path.suffix)
        ):
            keys[m.group(2)] = f"{path.relative_to(ROOT)} の {m.group(1)}"
    return keys


# ---------------------------------------------------------------------------
# チェック 7: ci.yml の集約ジョブ ci-status の needs ↔ jobs 一覧
# ---------------------------------------------------------------------------

CI_YML = WORKFLOWS_DIR / "ci.yml"
GATE_JOB_ID = "ci-status"
GATE_JOB_NAME = "CI"


def check_ci_gate(ci_yml: Path = CI_YML) -> Findings:
    f = Findings([])
    if not ci_yml.is_file():
        rel = ci_yml.relative_to(ROOT) if ci_yml.is_relative_to(ROOT) else ci_yml
        f.error(f"{rel} が見つからない")
        return f

    # jobs: 直下の 2 スペースインデントのキーをジョブ ID として拾う。
    # ジョブ属性（runs-on 等）は 4 スペース以上のため誤拾しない。
    job_ids: list[str] = []
    gate_needs: list[str] | None = None
    gate_name: str | None = None
    gate_if: str | None = None
    gate_conditional: dict[str, str] | None = None
    changes_outputs: set[str] = set()
    referenced_change_outputs: list[tuple[str, str]] = []
    job_conditional_flags: dict[str, str] = {}
    job_needs: dict[str, set[str]] = {}
    in_jobs = False
    current_job: str | None = None
    in_changes_outputs = False
    in_gate_conditional = False
    in_job_needs = False

    for line in read_text(ci_yml).splitlines():
        if re.match(r"^jobs:\s*(?:#.*)?$", line):
            in_jobs = True
            continue
        if not in_jobs or re.match(r"^\s*#", line) or not line.strip():
            continue
        if re.match(r"^\S", line):
            break  # トップレベルキーの復帰 = jobs 節の終わり
        m = re.match(r"^  ([A-Za-z0-9_-]+):\s*(?:#.*)?$", line)
        if m:
            current_job = m.group(1)
            job_ids.append(current_job)
            in_changes_outputs = False
            in_gate_conditional = False
            in_job_needs = False
            continue
        if current_job == GATE_JOB_ID:
            m = re.match(r"^    needs:\s*\[([^\]]*)\]\s*(?:#.*)?$", line)
            if m:
                gate_needs = [
                    s.strip() for s in m.group(1).split(",") if s.strip()
                ]
                continue
            m = re.match(r"^    name:\s*(\S+)\s*(?:#.*)?$", line)
            if m:
                gate_name = m.group(1)
                continue
            m = re.match(r"^    if:\s*(.+?)\s*(?:#.*)?$", line)
            if m:
                gate_if = m.group(1)
                continue
            m_cond_start = re.match(r"^\s*conditional\s*=\s*\{(.*)$", line)
            if m_cond_start:
                gate_conditional = {}
                rest = m_cond_start.group(1)
                for k, v in re.findall(
                    r"""['"]([A-Za-z0-9_-]+)['"]\s*:\s*['"]([A-Za-z0-9_-]+)['"]""",
                    rest,
                ):
                    gate_conditional[k] = v
                if "}" not in rest:
                    in_gate_conditional = True
                continue
            if in_gate_conditional:
                for k, v in re.findall(
                    r"""['"]([A-Za-z0-9_-]+)['"]\s*:\s*['"]([A-Za-z0-9_-]+)['"]""",
                    line,
                ):
                    assert gate_conditional is not None
                    gate_conditional[k] = v
                if "}" in line:
                    in_gate_conditional = False
                continue
        elif current_job == "changes":
            if re.match(r"^    outputs:\s*(?:#.*)?$", line):
                in_changes_outputs = True
                continue
            if re.match(r"^    [A-Za-z0-9_-]+:", line):
                in_changes_outputs = False
            elif in_changes_outputs:
                m = re.match(r"^      ([A-Za-z0-9_-]+):\s*(.+?)\s*(?:#.*)?$", line)
                if m:
                    out_key, out_expr = m.group(1), m.group(2)
                    changes_outputs.add(out_key)
                    m_step_out = re.search(
                        r"steps\.[A-Za-z0-9_-]+\.outputs\.([A-Za-z0-9_-]+)",
                        out_expr,
                    )
                    if not m_step_out or m_step_out.group(1) != out_key:
                        f.error(
                            f"`changes.outputs.{out_key}` の参照式 `{out_expr}` が "
                            f"`steps.<id>.outputs.{out_key}` と一致しない"
                        )
        elif current_job is not None:
            if in_job_needs:
                if re.match(r"^    [A-Za-z0-9_-]+:", line):
                    in_job_needs = False
                else:
                    m_need_item = re.match(r"^      -\s*([A-Za-z0-9_-]+)\s*(?:#.*)?$", line)
                    if m_need_item:
                        job_needs.setdefault(current_job, set()).add(m_need_item.group(1))
                        continue
            m_needs_list = re.match(r"^    needs:\s*\[([^\]]*)\]\s*(?:#.*)?$", line)
            if m_needs_list:
                job_needs.setdefault(current_job, set()).update(
                    s.strip() for s in m_needs_list.group(1).split(",") if s.strip()
                )
                in_job_needs = False
                continue
            m_needs_single = re.match(r"^    needs:\s*([A-Za-z0-9_-]+)\s*(?:#.*)?$", line)
            if m_needs_single:
                job_needs.setdefault(current_job, set()).add(m_needs_single.group(1))
                in_job_needs = False
                continue
            if re.match(r"^    needs:\s*(?:#.*)?$", line):
                job_needs.setdefault(current_job, set())
                in_job_needs = True
                continue
            # ジョブ直下（4 スペース）の if: のみを conditional 照合対象とする。
            # ステップ内（8 スペース以上）の if: は下の referenced_change_outputs で
            # changes.outputs 参照整合のみ検証する。
            m_job_if = re.match(r"^    if:\s*(.+?)\s*(?:#.*)?$", line)
            if m_job_if:
                cond_expr = m_job_if.group(1)
                m_flag = re.fullmatch(
                    r"needs\.changes\.outputs\.([A-Za-z0-9_-]+)\s*==\s*['\"]true['\"]",
                    cond_expr,
                )
                if m_flag:
                    job_conditional_flags[current_job] = m_flag.group(1)
                else:
                    f.error(
                        f"ジョブ `{current_job}` の if 条件 `{cond_expr}` は "
                        "`needs.changes.outputs.<flag> == 'true'` の単一フラグ形式にする必要がある"
                    )
        if current_job is not None and current_job != GATE_JOB_ID:
            for ref in re.findall(r"needs\.changes\.outputs\.([A-Za-z0-9_-]+)", line):
                referenced_change_outputs.append((current_job, ref))

    if GATE_JOB_ID not in job_ids:
        f.error(f"ci.yml に集約ジョブ `{GATE_JOB_ID}` が無い")
        return f
    if gate_name != GATE_JOB_NAME:
        f.error(
            f"`{GATE_JOB_ID}` の name が `{gate_name}` になっている"
            f"（必須チェック名 `{GATE_JOB_NAME}` と一致させる契約）"
        )
    if gate_if != "always()":
        f.error(
            f"`{GATE_JOB_ID}` に `if: always()` が無い（現在: {gate_if!r}）"
        )
    if gate_needs is None:
        f.error(f"`{GATE_JOB_ID}` の needs がインライン `[a, b]` 形式で読めない")
    else:
        expected = {j for j in job_ids if j != GATE_JOB_ID}
        for j in sorted(expected - set(gate_needs)):
            f.error(f"ジョブ `{j}` が `{GATE_JOB_ID}` の needs に無い")
        for j in sorted(set(gate_needs) - expected):
            f.error(f"`{GATE_JOB_ID}` の needs の `{j}` は存在しないジョブ")

    if "changes" in job_ids:
        if ci_yml.resolve() == CI_YML.resolve():
            expected_flags = set(ci_changes.ALL_FLAG_NAMES)
            for missing_flag in sorted(expected_flags - changes_outputs):
                f.error(
                    f"`ci_changes.ALL_FLAG_NAMES` の `{missing_flag}` が "
                    "`changes.outputs` に定義されていない"
                )
            for extra_flag in sorted(changes_outputs - expected_flags):
                f.error(
                    f"`changes.outputs.{extra_flag}` が "
                    "`ci_changes.ALL_FLAG_NAMES` に定義されていない"
                )

        for job_id in sorted({j for j, _ in referenced_change_outputs}):
            if "changes" not in job_needs.get(job_id, set()):
                f.error(
                    f"ジョブ `{job_id}` が `needs.changes.outputs.*` を参照しているが "
                    "`needs:` に `changes` が含まれていない"
                )

        for job_id, ref in referenced_change_outputs:
            if ref not in changes_outputs:
                f.error(
                    f"ジョブ `{job_id}` が参照する `needs.changes.outputs.{ref}` が "
                    "`changes.outputs` に定義されていない"
                )
        used_refs = {ref for _, ref in referenced_change_outputs}
        for out_key in sorted(changes_outputs - used_refs):
            f.warn(f"`changes.outputs.{out_key}` が他ジョブの if 条件で使われていない")

        if job_conditional_flags or gate_conditional is not None:
            if gate_conditional is None:
                f.error(
                    f"`{GATE_JOB_ID}` に `conditional = {{ ... }}` マッピングが見つからない"
                )
            else:
                for job_id, expected_flag in sorted(job_conditional_flags.items()):
                    actual_flag = gate_conditional.get(job_id)
                    if actual_flag is None:
                        f.error(
                            f"条件付きジョブ `{job_id}`（`{expected_flag}`）が "
                            f"`{GATE_JOB_ID}` の `conditional` に登録されていない"
                        )
                    elif actual_flag != expected_flag:
                        f.error(
                            f"`{GATE_JOB_ID}` の `conditional['{job_id}']` が "
                            f"`{actual_flag}` だがジョブ if 条件は `{expected_flag}`"
                        )
                for job_id in sorted(set(gate_conditional) - set(job_conditional_flags)):
                    f.error(
                        f"`{GATE_JOB_ID}` の `conditional` にある `{job_id}` に対応する "
                        "ジョブ直下 `if: needs.changes.outputs.<flag> == 'true'` が無い"
                    )

    if f.worst() == OK:
        f.ok(
            f"{len(job_ids) - 1} 件のジョブが `{GATE_JOB_ID}`（if: always()）の "
            "needs および conditional に網羅されている"
        )
    return f


# ---------------------------------------------------------------------------
# チェック 11: .test.ts のテスト ID（LP-NN 系）
# ---------------------------------------------------------------------------

# describe/it/test("LP-01 ..." の先頭 ID を宣言、冒頭コメントの
# `// LP-01: 概要` を索引として拾う。FR-20 等の非テスト ID は
# テスト ID 規約の対象外として除外する。
TS_TEST_DECL_RE = re.compile(
    r"(?:describe|it|test)\s*\(\s*\"([A-Z]{2,3}-\d{2})(?=[\s\":：])"
)
TS_TEST_TITLE_RE = re.compile(
    r"(?:describe|it|test)\s*\(\s*\"([^\"]+)\""
)
TS_TEST_INDEX_RE = re.compile(r"^\s*//\s*([A-Z]{2,3}-\d{2})\s*:", re.M)
TS_TEST_ID_TOKEN_RE = re.compile(r"[A-Z]{2,3}-\d{2}")
TS_TEST_ID_EXCLUDE_PREFIXES = {"FR", "BG", "INV", "DB"}


def iter_test_ts() -> list[Path]:
    """`*.test.ts` と `extension/*.test.js` を返す（Path.suffix は `.ts` 等しか返さないため名前で判定）。"""
    ts_tests = [
        p for p in SRC_FRONTEND.rglob("*")
        if p.is_file() and p.name.endswith(".test.ts")
    ]
    ext_tests = [
        p for p in EXTENSION_DIR.glob("*.test.js")
        if p.is_file()
    ]
    return sorted(ts_tests + ext_tests)


def scan_ts_test_ids() -> tuple[dict[str, list[str]], dict[str, list[str]]]:
    """`.test.ts` / `.test.js` の宣言 ID（describe 先頭）と索引 ID（冒頭コメント）を返す。"""
    decl: dict[str, list[str]] = {}
    index: dict[str, list[str]] = {}
    for path in iter_test_ts():
        rel = str(path.relative_to(ROOT))
        text = read_text(path)
        for m in TS_TEST_DECL_RE.finditer(text):
            decl.setdefault(m.group(1), []).append(rel)
        for m in TS_TEST_INDEX_RE.finditer(text):
            index.setdefault(m.group(1), []).append(rel)
    return decl, index


def check_ts_test_ids() -> Findings:
    f = Findings([])
    decl, index = scan_ts_test_ids()

    for test_id, locs in sorted(decl.items()):
        if len(locs) > 1:
            f.error(f"テスト ID `{test_id}` が重複: {', '.join(locs)}")
    for test_id, locs in sorted(index.items()):
        if len(locs) > 1:
            f.error(f"テスト索引 ID `{test_id}` が重複: {', '.join(locs)}")

    for path in iter_test_ts():
        rel = str(path.relative_to(ROOT))
        text = read_text(path)
        if not TS_TEST_DECL_RE.search(text):
            f.error(f"{rel}: テスト ID 宣言（describe/it/test）が 1 件も無い")
        for m in TS_TEST_TITLE_RE.finditer(text):
            title = m.group(1)
            tokens = [
                t for t in TS_TEST_ID_TOKEN_RE.findall(title)
                if t.split("-", 1)[0] not in TS_TEST_ID_EXCLUDE_PREFIXES
            ]
            for tok in tokens:
                if not title.startswith(tok):
                    f.error(
                        f"{rel}: タイトル `{title}` の ID `{tok}` が先頭に無い"
                        "（テスト ID はタイトル先頭に置く規約）"
                    )

    for test_id in sorted(set(decl) | set(index)):
        decl_locs = decl.get(test_id, [])
        index_locs = index.get(test_id, [])
        if not decl_locs:
            f.warn(f"索引コメントの `{test_id}` に対応する describe/it が無い（{', '.join(index_locs)}）")
        elif not index_locs:
            f.warn(f"`{test_id}` の describe 宣言に対応する索引コメントが無い（{', '.join(decl_locs)}）")
        elif set(decl_locs) != set(index_locs):
            f.error(
                f"`{test_id}` の宣言ファイル（{', '.join(decl_locs)}）と"
                f"索引ファイル（{', '.join(index_locs)}）が一致しない"
            )

    # 連番の抜けは報告のみ（check 5 と同じ扱い）
    by_prefix: dict[str, list[int]] = {}
    for test_id in decl:
        prefix, num = test_id.rsplit("-", 1)
        by_prefix.setdefault(prefix, []).append(int(num))
    gap_notes = []
    for prefix, nums in sorted(by_prefix.items()):
        expected = set(range(min(nums), max(nums) + 1))
        missing = sorted(expected - set(nums))
        if missing:
            gap_notes.append(
                f"{prefix}: " + ", ".join(f"{n:02d}" for n in missing)
            )
    if gap_notes:
        f.ok("連番の抜け（報告のみ）: " + " / ".join(gap_notes))

    if f.worst() == OK:
        f.ok(f"{len(decl)} 件の .test.ts / .test.js テスト ID が規約通り")
    return f


# ---------------------------------------------------------------------------
# チェック 12: capabilities の windows glob ↔ 窓ラベル
# ---------------------------------------------------------------------------

# 関数経由で窓ラベルを生成する生産関数 → 期待するラベル glob の宣言表。
# 関数本体の format!("...{...}...") から `{...}` を `*` に置換した
# glob と照合する。窓生成を増やしたらここへ登録する（未登録の生成は
# 静的に追えないため検出対象外になる）。
WINDOW_LABEL_PRODUCERS: dict[str, str] = {
    "popup_label": "chat-popup-*",
}


def extract_label_glob(fn_name: str) -> str | None:
    """`fn <name>` 本体内の最初の format!("...") から glob を導出する。"""
    for path in _rust_src_files(SRC_TAURI):
        text = read_text(path)
        m = re.search(rf"fn\s+{re.escape(fn_name)}\b.*?\{{(.*?)\n\}}", text, re.S)
        if not m:
            continue
        f = re.search(r'format!\s*\(\s*"([^"]+)"', m.group(1))
        if not f:
            continue
        return re.sub(r"\{[^}]*\}", "*", f.group(1))
    return None


def check_window_labels() -> Findings:
    f = Findings([])

    cap_globs: set[str] = set()
    for path in sorted(CAPABILITIES_DIR.glob("*.json")):
        data = json.loads(read_text(path))
        cap_globs.update(data.get("windows", []))
    if not cap_globs:
        f.error("capabilities/*.json から windows 指定を抽出できない")
        return f

    code_literals: set[str] = set()
    for path in _rust_src_files(SRC_TAURI):
        text = strip_comments(read_text(path), ".rs")
        code_literals.update(
            re.findall(r'get_webview_window\s*\(\s*"([^"]+)"', text)
        )
        for m in re.finditer(r"\bemit_to\s*\(", text):
            args = split_call_args(text, m.end() - 1, rust=True)
            if args:
                lit = single_string_literal(args[0])
                if lit:
                    code_literals.add(lit)
        code_literals.update(
            re.findall(
                r"WebviewWindowBuilder::new\s*\(\s*[^,]+,\s*\"([^\"]+)\"",
                text,
            )
        )

    # tauri.conf.json の windows[].label（未指定は Tauri 既定の "main"）
    conf = json.loads(read_text(TAURI_CONF))
    conf_labels = {
        w.get("label", "main") for w in conf.get("app", {}).get("windows", [])
    }

    producer_globs: dict[str, str] = {}
    for fn_name, expected in WINDOW_LABEL_PRODUCERS.items():
        actual = extract_label_glob(fn_name)
        if actual is None:
            f.error(f"窓ラベル生産関数 `{fn_name}` から format! リテラルを読めない")
            continue
        if actual != expected:
            f.error(
                f"`{fn_name}` の生成ラベル `{actual}` が宣言 glob `{expected}` と不一致"
            )
        producer_globs[fn_name] = actual

    produced = code_literals | conf_labels
    for lit in sorted(produced):
        if not any(fnmatch.fnmatch(lit, g) for g in cap_globs):
            f.error(f"窓ラベル `{lit}` に一致する capability の windows glob が無い")
    for g in sorted(producer_globs.values()):
        if g not in cap_globs:
            f.error(f"生成ラベル glob `{g}` が capability の windows に無い")

    for g in sorted(cap_globs):
        hit = g in producer_globs.values() or any(
            fnmatch.fnmatch(lit, g) for lit in produced
        )
        if not hit:
            f.warn(f"capability の windows glob `{g}` に一致する窓生成が見つからない")

    if f.worst() == OK:
        f.ok(f"{len(cap_globs)} 件の capability と窓ラベルが一致")
    return f


# ---------------------------------------------------------------------------
# チェック 13: 拡張・識別子定数の一致
# ---------------------------------------------------------------------------


def derive_extension_id(pubkey_b64: str) -> str:
    """Chrome 拡張 manifest.json の Base64 公開鍵 `key` から 32 文字の拡張 ID を導出する。"""
    digest = hashlib.sha256(base64.b64decode(pubkey_b64)).digest()[:16]
    return "".join(chr(ord("a") + (b >> 4)) + chr(ord("a") + (b & 0xF)) for b in digest)


def check_extension_constants(
    manifest_path: Path | None = None,
    native_host_path: Path | None = None,
) -> Findings:
    f = Findings([])
    conf = json.loads(read_text(TAURI_CONF))
    identifier = conf.get("identifier")
    if not identifier:
        f.error("tauri.conf.json の identifier を読めない")
        return f
    host_name_expected = identifier.replace("-", "_")

    nh_file = native_host_path or (SRC_YTB_CORE / "native_host.rs")
    mf_file = manifest_path or (EXTENSION_DIR / "manifest.json")
    native_host = read_text(nh_file)
    background = read_text(EXTENSION_DIR / "background.js")
    deep_link = read_text(SRC_YTB_CORE / "deep_link.rs")

    m = re.search(r'HOST_NAME\s*:\s*&str\s*=\s*"([^"]+)"', native_host)
    if not m:
        f.error("native_host.rs の HOST_NAME を読めない")
    elif m.group(1) != host_name_expected:
        f.error(
            f"native_host.rs の HOST_NAME `{m.group(1)}` が identifier の"
            f"`_` 置換形 `{host_name_expected}` と不一致"
        )
    m = re.search(r'HOST_NAME\s*=\s*"([^"]+)"', background)
    if not m:
        f.error("background.js の HOST_NAME を読めない")
    elif m.group(1) != host_name_expected:
        f.error(
            f"background.js の HOST_NAME `{m.group(1)}` が"
            f"`{host_name_expected}` と不一致"
        )

    m = re.search(r'EXTENSION_ID\s*:\s*&str\s*=\s*"([^"]+)"', native_host)
    if not m:
        f.error("native_host.rs の EXTENSION_ID を読めない")
    else:
        ext_id = m.group(1)
        try:
            manifest = json.loads(read_text(mf_file))
        except Exception as e:
            f.error(f"extension/manifest.json を読めない: {e}")
            manifest = None
        if isinstance(manifest, dict):
            pubkey = manifest.get("key")
            if not isinstance(pubkey, str) or not pubkey.strip():
                f.error("extension/manifest.json に公開鍵 `key` が無い")
            else:
                try:
                    derived = derive_extension_id(pubkey)
                except Exception as e:
                    f.error(f"extension/manifest.json の key から拡張 ID を導出できない: {e}")
                else:
                    if derived != ext_id:
                        f.error(
                            f"extension/manifest.json の公開鍵から導出した ID `{derived}` と "
                            f"native_host.rs の EXTENSION_ID `{ext_id}` が不一致"
                        )
            # manifest.json が参照する拡張ファイルの実在確認
            ext_dir = mf_file.parent
            bg_sw = (manifest.get("background") or {}).get("service_worker")
            if bg_sw and not (ext_dir / bg_sw).is_file():
                f.error(f"manifest.json の service_worker `{bg_sw}` が存在しない")
            popup_file = (manifest.get("action") or {}).get("default_popup")
            if popup_file and not (ext_dir / popup_file).is_file():
                f.error(f"manifest.json の default_popup `{popup_file}` が存在しない")
            for cs in manifest.get("content_scripts") or []:
                for js_rel in cs.get("js") or []:
                    if not (ext_dir / js_rel).is_file():
                        f.error(f"manifest.json の content_scripts `{js_rel}` が存在しない")

    schemes = (
        conf.get("plugins", {})
        .get("deep-link", {})
        .get("desktop", {})
        .get("schemes", [])
    )
    if not schemes:
        f.error("tauri.conf.json の deep-link schemes を読めない")
    for scheme in schemes:
        if f"{scheme}://" not in background:
            f.error(f"スキーム `{scheme}://` が background.js に無い")
        if f"{scheme}:" not in deep_link:
            f.error(f"スキーム `{scheme}` が deep_link.rs に無い")

    # バージョン 4 箇所の一致は bump_version.py の current_versions() を借用
    sys.path.insert(0, str(ROOT / "scripts"))
    try:
        from bump_version import current_versions

        versions = current_versions()
        distinct = {v for v in versions.values()}
        if len(distinct) != 1 or None in distinct:
            f.error(f"バージョンが 4 箇所で不一致: {versions}")
    except Exception as e:  # import 失敗は WARN に留める
        f.warn(f"bump_version.current_versions の読み込みに失敗: {e}")
    finally:
        sys.path.remove(str(ROOT / "scripts"))

    # 補助: user-guide.md の identifier リテラル
    for lit in set(
        re.findall(r"io\.github\.[a-zA-Z0-9_.-]+", read_text(USER_GUIDE_MD))
    ):
        if lit != identifier:
            f.warn(
                f"user-guide.md の `{lit}` が identifier `{identifier}` と不一致"
            )

    if f.worst() == OK:
        f.ok("拡張・識別子定数が全箇所で一致")
    return f


# ---------------------------------------------------------------------------
# チェック 14: 残存 Markdown リンク [..](path) の存在
# ---------------------------------------------------------------------------

DOC_LINK_RE = re.compile(r"\[[^\]]*\]\(([^)\s]+)")


def check_doc_links() -> Findings:
    f = Findings([])
    targets = iter_files(DOCS_DIR, (".md",)) + [
        ROOT / "README.md",
        ROOT / "AGENTS.md",
        SCRIPTS_DIR / "README.md",
    ]
    checked = 0
    for path in targets:
        for m in DOC_LINK_RE.finditer(read_text(path)):
            target = m.group(1)
            if target.startswith(("http://", "https://", "#", "mailto:")):
                continue
            # `path "title"` のタイトル部と `#anchor` フラグメントは外す
            target = target.split()[0].split("#", 1)[0]
            if not target:
                continue
            checked += 1
            resolved = (path.parent / target).resolve()
            if not resolved.exists():
                f.error(
                    f"{path.relative_to(ROOT)} のリンク `{m.group(1)}` の"
                    "参照先が存在しない"
                )
    if f.worst() == OK:
        f.ok(f"{checked} 件の Markdown リンクが全て有効")
    return f


# ---------------------------------------------------------------------------
# チェック 18: テキスト健全性（U+FFFD・競合マーカー）と JSON/XML 構文
# ---------------------------------------------------------------------------

CONFLICT_MARKER_RE = re.compile(
    r"^(?:<{7}(?:\s|$)|={7}$|>{7}(?:\s|$))", re.M
)
TEXT_CHECK_SUFFIXES = {
    ".md", ".ts", ".js", ".svelte", ".rs", ".py",
    ".yml", ".yaml", ".json", ".toml", ".html", ".css", ".lua", ".xml",
}
SKIP_DIR_NAMES = {
    "node_modules", "target", ".svelte-kit", ".git", "build", "__pycache__", "gen",
}


def iter_repo_text_files(root: Path = ROOT) -> list[Path]:
    out: list[Path] = []
    for p in sorted(root.rglob("*")):
        if not p.is_file() or p.suffix not in TEXT_CHECK_SUFFIXES:
            continue
        rel_parts = p.relative_to(root).parts
        if any(part in SKIP_DIR_NAMES for part in rel_parts):
            continue
        out.append(p)
    return out


def check_text_and_syntax(root: Path = ROOT) -> Findings:
    f = Findings([])
    text_files = iter_repo_text_files(root)
    checked_text = 0
    checked_structured = 0

    for p in text_files:
        rel = p.relative_to(root)
        try:
            content = p.read_text(encoding="utf-8")
        except UnicodeDecodeError as e:
            f.error(f"{rel}: UTF-8 デコードに失敗（{e}）")
            continue
        checked_text += 1
        if "\ufffd" in content:
            f.error(f"{rel}: 置換文字 U+FFFD（文字化け）が含まれている")
        if CONFLICT_MARKER_RE.search(content):
            f.error(f"{rel}: マージ競合マーカーが残存している")

        # tsconfig.json は JSONC（コメント可）のため純粋 JSON 検査から外す
        if p.suffix == ".json" and p.name != "tsconfig.json":
            checked_structured += 1
            try:
                json.loads(content)
            except json.JSONDecodeError as e:
                f.error(f"{rel}: JSON 構文エラー（{e}）")
        elif p.suffix == ".xml":
            checked_structured += 1
            try:
                ET.fromstring(content)
            except ET.ParseError as e:
                f.error(f"{rel}: XML 構文エラー（{e}）")

    if f.worst() == OK:
        f.ok(
            f"テキスト {checked_text} 件（文字化け・競合なし）・"
            f"JSON/XML {checked_structured} 件の構文が正常"
        )
    return f


# ---------------------------------------------------------------------------
# チェック 19: Rust モジュールの循環依存と層逆参照（scripts/rust_cycle_check.py へ分離）
# ---------------------------------------------------------------------------


def check_rust_module_cycles(src_tauri: Path = SRC_TAURI) -> Findings:
    """rust_cycle_check.check_rust_module_cycles への委譲ラッパ。"""
    return _check_rust_module_cycles_impl(src_tauri, findings=Findings([]))


# ---------------------------------------------------------------------------
# チェック 20: 開発資産（.devin/skills・scripts/README.md）と不変条件（onCommitted）
# ---------------------------------------------------------------------------

_SKILL_PATH_REF_RE = re.compile(
    r"(?<![A-Za-z0-9_.-])((?:scripts|docs|src-tauri|crates|extension)[/\\][A-Za-z0-9_.*\\/-]+)"
)
_EMPTY_ON_COMMITTED_PROP_RE = re.compile(
    r"\bonCommitted\s*(?::\s*(?:async\s*)?(?:\(\s*\)|[A-Za-z_$][\w$]*)\s*=>\s*\{\s*\}"
    r"|:\s*(?:async\s*)?function\s*\(\s*\)\s*\{\s*\}"
    r"|\(\s*\)\s*\{\s*\})"
)
_EMPTY_CALLBACK_EXPR_RE = re.compile(
    r"(?:async\s*)?(?:\(\s*\)|[A-Za-z_$][\w$]*)\s*=>\s*\{\s*\}"
    r"|(?:async\s*)?function\s*\(\s*\)\s*\{\s*\}"
)
_SAVE_HELPER_ON_COMMITTED_IDX = {
    "saveToggleSetting": 5,
    "saveStringSetting": 5,
    "saveOptionalRangeSetting": 8,
}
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
    """check 20 で扱う YAML の単純スカラを文字列へ正規化する。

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


def _mask_ts_strings_preserve_keys(text: str) -> str:
    """TS/Svelte の文字列内容を長さ維持で空白化する。

    プロパティキーとして使われる "onCommitted" / 'onCommitted' だけは検出のため残す。
    テンプレートリテラルも式を含めて文字列として扱う簡易実装で、check 20 の
    空コールバック検出における文字列由来の誤検出を防ぐ目的に限定する。
    正規表現リテラルは文字クラス内の引用符を文字列開始と誤認しないよう、
    直前の意味のあるトークンから regex 開始と判断できる場合に一つのトークンとして読み飛ばす。
    """
    out = list(text)
    i = 0
    n = len(text)

    def prev_significant(pos: int) -> str:
        j = pos - 1
        while j >= 0 and text[j].isspace():
            j -= 1
        return text[j] if j >= 0 else ""

    def regex_context(pos: int) -> bool:
        prev = prev_significant(pos)
        if prev == "":
            return True
        if prev in "=([{,:;!&|?+-*%^~<>":
            return True
        if prev.isalnum() or prev in "_$":
            j = pos - 1
            while j >= 0 and (text[j].isalnum() or text[j] in "_$"):
                j -= 1
            word = text[j + 1 : pos].strip()
            return word in {
                "return", "typeof", "case", "delete", "void", "in", "of",
                "instanceof", "yield", "await",
            }
        return False

    def skip_regex(pos: int) -> int | None:
        if not regex_context(pos):
            return None
        j = pos + 1
        in_class = False
        escaped = False
        while j < n:
            ch = text[j]
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == "[":
                in_class = True
            elif ch == "]":
                in_class = False
            elif ch == "/" and not in_class:
                j += 1
                while j < n and (text[j].isalpha() or text[j] in "_$"):
                    j += 1
                return j
            elif ch == "\n":
                return None
            j += 1
        return None

    while i < n:
        ch = text[i]
        if ch == "/" and i + 1 < n and text[i + 1] not in ("/", "*"):
            end_regex = skip_regex(i)
            if end_regex is not None:
                i = end_regex
                continue
        quote = ch
        if quote not in ('"', "'", "`"):
            i += 1
            continue
        start = i
        i += 1
        escaped = False
        while i < n:
            ch = text[i]
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == quote:
                break
            i += 1
        end = min(i + 1, n)
        body = text[start + 1 : max(start + 1, end - 1)]
        if body != "onCommitted":
            for j in range(start + 1, max(start + 1, end - 1)):
                if out[j] != "\n":
                    out[j] = " "
        i = end
    return "".join(out)


def _strip_wrapping_parens(expr: str) -> str:
    """式全体を囲む釣り合った括弧を繰り返し外す。"""
    s = expr.strip()
    changed = True
    while changed and len(s) >= 2 and s[0] == "(":
        changed = False
        depth = 0
        quote: str | None = None
        escaped = False
        for i, ch in enumerate(s):
            if escaped:
                escaped = False
                continue
            if quote is not None:
                if ch == "\\":
                    escaped = True
                elif ch == quote:
                    quote = None
                continue
            if ch in ('"', "'", "`"):
                quote = ch
            elif ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                if depth == 0 and i != len(s) - 1:
                    break
        else:
            if depth == 0 and s[-1] == ")":
                s = s[1:-1].strip()
                changed = True
    return s


def _is_empty_callback_expr(expr: str) -> bool:
    """括弧で包まれた場合を含め、空本体の関数式またはアロー関数かを判定する。"""
    s = _strip_wrapping_parens(expr)
    return _EMPTY_CALLBACK_EXPR_RE.fullmatch(s) is not None


def _empty_oncommitted_property_present(text: str) -> bool:
    """onCommitted プロパティ（引用符付きキーを含む）の値が空関数かを判定する。"""
    method_re = re.compile(
        r"(?<![A-Za-z0-9_$])(?:async\s+)?(?:onCommitted|[\"']onCommitted[\"'])\s*\(\s*\)\s*(?::\s*[^\{;]+)?\{\s*\}"
    )
    if method_re.search(text):
        return True
    key_re = re.compile(r"(?:\bonCommitted\b|[\"']onCommitted[\"'])\s*:")
    for m in key_re.finditer(text):
        i = m.end()
        start = i
        depth = 0
        quote: str | None = None
        escaped = False
        while i < len(text):
            ch = text[i]
            if escaped:
                escaped = False
            elif quote is not None:
                if ch == "\\":
                    escaped = True
                elif ch == quote:
                    quote = None
            elif ch in ('"', "'", "`"):
                quote = ch
            elif ch in "([{":
                depth += 1
            elif ch in ")]}":
                if depth == 0:
                    break
                depth -= 1
            elif ch == "," and depth == 0:
                break
            i += 1
        if _is_empty_callback_expr(text[start:i]):
            return True
    return False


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


def check_dev_assets_and_invariants(root: Path = ROOT) -> Findings:
    """開発資産と恒久不変条件の整合を検証する（check 20）。

    1. `.devin/skills/*/SKILL.md` の frontmatter（name == 親ディレクトリ名、
       description 非空）、本文中のリポジトリ相対パス引用の存在、および
       廃止済み `.e2e-backup` 不在。
    2. `scripts/README.md` のスクリプト一覧表と `scripts/*.{py,ps1}` 実ファイル集合の一致。
    3. 非テスト `src/**/*.{ts,svelte}` に空の `onCommitted: () => {}` が含まれないこと。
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

    # 3. 非テスト src/**/*.{ts,svelte} の空 onCommitted 禁止
    src_dir = root / "src"
    checked_prod_files = 0
    if not src_dir.is_dir():
        f.error("src/ ディレクトリが見つからない")
    else:
        for p in iter_files(src_dir, (".ts", ".svelte")):
            if p.name.endswith((".test.ts", ".spec.ts")):
                continue
            checked_prod_files += 1
            rel_p = p.relative_to(root).as_posix()
            try:
                source_text = read_text(p)
            except UnicodeDecodeError as e:
                f.error(f"{rel_p}: UTF-8 デコードに失敗（{e}）")
                continue
            cleaned = _mask_ts_strings_preserve_keys(strip_comments(source_text, p.suffix))
            if _empty_oncommitted_property_present(cleaned):
                f.error(f"{rel_p}: 非テストコードに空の onCommitted コールバックがある")
            for m in re.finditer(
                r"\b(saveToggleSetting|saveStringSetting|saveOptionalRangeSetting)\b",
                cleaned,
            ):
                if re.search(r"\bfunction(?:\s*\*)?\s+$", cleaned[: m.start()]):
                    continue
                open_paren = find_call_open_paren(cleaned, m.end(), rust=False)
                if open_paren is None:
                    continue
                args = split_call_args(cleaned, open_paren, rust=False)
                idx = _SAVE_HELPER_ON_COMMITTED_IDX[m.group(1)]
                if len(args) > idx and _is_empty_callback_expr(args[idx]):
                    f.error(
                        f"{rel_p}: {m.group(1)} に空の onCommitted コールバックが渡されている"
                    )

    if f.worst() == OK:
        f.ok(
            f"スキル {len(skill_files)} 件（参照 {checked_skill_refs} 件）・"
            f"scripts 一覧 {len(actual_scripts)} 件・"
            f"非テスト TS/Svelte {checked_prod_files} 件が整合"
        )
    return f

# ---------------------------------------------------------------------------
# チェック 21: 本体ウィンドウ最小幅（仕様決定 ↔ tauri.conf.json）
# ---------------------------------------------------------------------------


# ---------------------------------------------------------------------------


def main() -> int:
    checks: list[tuple[str, Findings]] = []
    setting_keys = set(extract_setting_keys())
    checks.append(("check 1: コマンド登録と invoke", check_commands()))
    checks.append(("check 2: emit と listen", check_events()))
    checks.append(("check 4: i18n キー", check_i18n(setting_keys)))
    checks.append(("check 4b: GPUI i18n キー", check_gpui_i18n()))
    checks.append(("check 5: Rust テスト ID", check_test_ids()))
    checks.append(("check 7: CI 集約ジョブ", check_ci_gate()))
    checks.append(("check 11: .test.ts テスト ID", check_ts_test_ids()))
    checks.append(("check 12: 窓ラベルと capability", check_window_labels()))
    checks.append(("check 13: 拡張・識別子定数", check_extension_constants()))
    checks.append(("check 14: 残存 Markdown リンク", check_doc_links()))
    checks.append(("check 18: テキスト健全性と構文", check_text_and_syntax()))
    checks.append(("check 19: Rust モジュール循環依存・層方向", check_rust_module_cycles()))
    checks.append(("check 20: 開発資産・不変条件整合", check_dev_assets_and_invariants()))

    has_error = False
    for title, findings in checks:
        print(f"[{findings.worst()}] {title}")
        for level, message in findings.items:
            print(f"    {level}: {message}")
        has_error = has_error or findings.worst() == ERROR

    return 1 if has_error else 0


if __name__ == "__main__":
    sys.exit(main())
