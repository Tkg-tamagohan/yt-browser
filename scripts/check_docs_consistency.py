#!/usr/bin/env python3
"""docs とコードの整合を機械チェックする。

監査項目「docs↔コード整合の機械チェック」の検出器。文書が仕様の正である
前提で、文書とコードの差分を報告する（ずれを直すかどうかの判定は人が行う）。

使い方:
    python3 scripts/check_docs_consistency.py

終了コードは ERROR が 1 件でもあれば 1、それ以外は 0。
依存は Python 標準ライブラリのみで、ローカルと CI（.github/workflows/ci.yml の
consistency ジョブ）の双方から実行できる。

実装しているチェック（計画書の番号）:
    1. design.md §3.1 のコマンド表 ↔ lib.rs の generate_handler! ↔ src/ の invoke()
    2. design.md §3.2 のイベント表 ↔ Rust emit* / フロントエンド listen* の
       イベント名引数
    4. i18n の ja リソースキー ↔ フロントエンドの t() 参照
    5. テスト ID（DB-XX-NN）の docs 引用・コード側重複・#[test] 直下
    6. design.md の設定キー表 ↔ SETTING_* 定数リテラル
    7. ci.yml の集約ジョブ ci-status の needs・if: always()・changes 契約
    8. 要件 ID（FR-N / BG-N / INV-N）の参照 ↔ requirements-definition.md の見出し
    9. 決定記録 ID（仕様決定 / 技術方針）の参照 ↔ decision-records.md の表
    10. 設計書 §N / design.md §N の参照 ↔ design.md の見出し番号
    11. .test.ts のテスト ID（LP-NN 系）の宣言・索引・重複
    12. capabilities の windows glob ↔ コード側の窓ラベル
    13. 拡張・識別子定数（ホスト名・拡張 ID 導出一致・スキーム・バージョン）
    14. docs 間リンク `[..](path)` の参照先の存在
    15. design.md §11 リポジトリ構成ツリーの掲載パスの存在（WARN 限定）
    16. decision-records.md の Markdown 表構文
    17. 実装計画・実装履歴・README のフェーズ整合
    18. テキスト健全性（U+FFFD・競合マーカー）と JSON/XML 構文
    19. Rust モジュールの循環依存と下位共有層からの逆参照（rust_cycle_check.py へ分離）
    20. 開発資産および不変条件の整合（.devin/skills・scripts/README.md・onCommitted 空コールバック禁止）
チェック 3（§8 DDL と適用後スキーマの照合）は実マイグレーション経路を
通す必要があるため Rust 側テストとして src-tauri/src/db/tests/ddl.rs にある。

見出しへの anchor は節番号ではなく見出し語で行い、節の採番が変わっても
追従できるようにする。表の第 1 セルからバッククォート内の名前を取る規約は
§3.1 / §3.2 / 設定キー表で共通とする。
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

from rust_cycle_check import (  # noqa: E402
    _eval_cfg_non_test,
    _strip_cfg_test_items,
    check_rust_module_cycles as _check_rust_module_cycles_impl,
)

ROOT = Path(__file__).resolve().parent.parent
DESIGN_MD = ROOT / "docs" / "design.md"
REQUIREMENTS_MD = ROOT / "docs" / "requirements-definition.md"
DECISIONS_MD = ROOT / "docs" / "decision-records.md"
USER_GUIDE_MD = ROOT / "docs" / "user-guide.md"
LIB_RS = ROOT / "src-tauri" / "src" / "lib.rs"
I18N_TS = ROOT / "src" / "lib" / "i18n.ts"
I18N_JA_TS = ROOT / "src" / "lib" / "i18n-ja.ts"
I18N_EN_TS = ROOT / "src" / "lib" / "i18n-en.ts"
I18N_FILES = {I18N_TS, I18N_JA_TS, I18N_EN_TS}
SRC_TAURI = ROOT / "src-tauri" / "src"
SRC_TAURI_TESTS = ROOT / "src-tauri" / "tests"
SRC_FRONTEND = ROOT / "src"
EXTENSION_DIR = ROOT / "extension"
TAURI_CONF = ROOT / "src-tauri" / "tauri.conf.json"
CAPABILITIES_DIR = ROOT / "src-tauri" / "capabilities"
WHEEL_LUA = ROOT / "src-tauri" / "mpv" / "wheel.lua"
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


def table_rows(section_text: str) -> list[list[str]]:
    """`| ... |` 形式の行をセル列に分解する（区切り行は除外）。

    セル内に `|` を含める記法はない前提（エスケープの `\\|` も使わない）。
    """
    rows = []
    for line in section_text.splitlines():
        s = line.strip()
        if not s.startswith("|"):
            continue
        cells = [c.strip() for c in s.strip("|").split("|")]
        if cells and all(re.fullmatch(r":?-{2,}:?", c) for c in cells):
            continue
        rows.append(cells)
    return rows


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
# チェック 1: §3.1 コマンド表 ↔ generate_handler! ↔ src/ の invoke()
# ---------------------------------------------------------------------------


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
    design_md: Path = DESIGN_MD,
    lib_rs: Path = LIB_RS,
    src_frontend: Path = SRC_FRONTEND,
) -> Findings:
    f = Findings([])
    section_text = extract_section(read_text(design_md), r"コマンド（フロント")
    if not section_text:
        f.error("design.md に §3.1（コマンド表）の見出しが見つからない")
        return f

    doc_entries: list[tuple[str, bool]] = []  # (名前, glob か)
    for row in table_rows(section_text):
        if not row:
            continue
        for name in names_in_cell(row[0]):
            doc_entries.append((name, "*" in name))

    lib = read_text(lib_rs)
    m = re.search(r"generate_handler!\s*\[(.*?)\]", lib, re.S)
    if not m:
        f.error("lib.rs に generate_handler! ブロックが見つからない")
        return f
    code_names = set(re.findall(r"commands::(\w+)", m.group(1)))

    doc_exact = {n for n, is_glob in doc_entries if not is_glob}
    doc_globs = [n for n, is_glob in doc_entries if is_glob]
    glob_matched: set[str] = set()
    for g in doc_globs:
        glob_matched.update(fnmatch.filter(code_names, g))

    for name in sorted(code_names - doc_exact - glob_matched):
        f.error(f"コマンド `{name}` が generate_handler! にあるが §3.1 に無い")
    for name in sorted(doc_exact - code_names):
        f.error(f"コマンド `{name}` が §3.1 にあるが generate_handler! に無い")
    for g in doc_globs:
        if not fnmatch.filter(code_names, g):
            f.error(f"§3.1 の glob `{g}` に一致するコマンドがコードに無い")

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
        f.ok(f"{len(code_names)} 件のコマンド（§3.1 / generate_handler! / src invoke）が一致")
    return f


# ---------------------------------------------------------------------------
# チェック 2: §3.2 イベント表 ↔ emit / emit_to / listen のイベント名引数
# ---------------------------------------------------------------------------

EVENT_NAME_RE = r"[a-z][a-z0-9_]*://[a-z0-9_]+"
# イベント名を取る関数: emit / emit_all / emit_filter / listen /
# listen_any / once は第 1 引数、emit_to は第 2 引数（第 1 引数は
# 送信先ラベル）。trigger は SQL の CREATE TRIGGER と衝突して
# 誤検出になるため対象外。
EVENT_FN_RE = re.compile(
    r"\b(emit|emit_all|emit_filter|listen|listen_any|once|emit_to)\b"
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


def check_events(
    design_md: Path = DESIGN_MD,
    src_tauri: Path = SRC_TAURI,
    src_frontend: Path = SRC_FRONTEND,
) -> Findings:
    f = Findings([])
    section_text = extract_section(read_text(design_md), r"イベント（Rust")
    if not section_text:
        f.error("design.md に §3.2（イベント表）の見出しが見つからない")
        return f

    doc_events: set[str] = set()
    for row in table_rows(section_text):
        if not row:
            continue
        doc_events.update(re.findall(EVENT_NAME_RE, row[0]))

    emitted_events: set[str] = set()
    listened_events: set[str] = set()
    dynamic_calls: list[str] = []
    targets = iter_files(src_tauri, (".rs",)) + [
        p for p in iter_files(src_frontend, (".ts", ".svelte"))
        if not p.name.endswith(".test.ts")
    ]
    for path in targets:
        text = strip_comments(read_text(path), path.suffix)
        rust = path.suffix == ".rs"
        for m in EVENT_FN_RE.finditer(text):
            open_paren = find_call_open_paren(text, m.end(), rust=rust)
            if open_paren is None:
                continue
            fn = m.group(1)
            # イベント名の位置は emit_to だけ第 2 引数
            idx = 1 if fn == "emit_to" else 0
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
                # リテラルなのに `name://` 形式でない = §3.2 に載せられない命名
                dynamic_calls.append(loc)

    code_events = emitted_events | listened_events
    for name in sorted(code_events - doc_events):
        f.error(f"イベント `{name}` がコードにあるが §3.2 に無い")
    for name in sorted(doc_events - code_events):
        f.error(f"イベント `{name}` が §3.2 にあるがコードに無い")
    for name in sorted(emitted_events - listened_events):
        f.error(f"イベント `{name}` が emit されているがフロントエンドで listen されていない")
    for name in sorted(listened_events - emitted_events):
        f.error(f"イベント `{name}` が listen されているがバックエンドから emit されていない")
    for loc in dynamic_calls:
        f.warn(f"{loc}: イベント名が `name://` 形式のリテラルでなく照合不能（イベント名はリテラルで書く）")

    if f.worst() == OK:
        f.ok(f"{len(code_events)} 件のイベント（§3.2 / emit / listen）が一致")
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
# チェック 5: テスト ID（DB-XX-NN）
# ---------------------------------------------------------------------------

TEST_ID_DOC_COMMENT_RE = re.compile(r"^\s*///.*?\b(DB-[A-Z]+-\d+)\b")
TEST_ATTR_RE = re.compile(r"^\s*#\[(?:tokio::)?test\]")
# docs が引用するテスト ID トークン（`DB-LD-05`・`LP-01` 双方の形を拾う）。
# FR-20 / BG-3 / INV-1 / UTF-8 / ISO-8601 / RFC-3339 / HTTP-403 などの非テスト ID は除外プレフィクスで弾く。
DOC_TEST_ID_TOKEN_RE = re.compile(r"\b([A-Z]{2,3}-[A-Z]*-?\d+)\b")
NON_TEST_ID_PREFIXES = {"FR", "BG", "INV", "UTF", "ISO", "RFC", "HTTP"}


def check_test_ids(
    ts_test_ids: set[str],
    docs_dir: Path = DOCS_DIR,
    src_tauri: Path = SRC_TAURI,
    src_tauri_tests: Path = SRC_TAURI_TESTS,
) -> Findings:
    f = Findings([])

    rs_files = iter_files(src_tauri, (".rs",))
    if src_tauri_tests.is_dir():
        rs_files += iter_files(src_tauri_tests, (".rs",))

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

    # docs 引用は .rs 側（DB-XX-NN）と .test.ts 側（LP-NN 系）の
    # 両方の ID 集合と照合する。除外プレフィクスに無い形だけ比較する。
    for doc in iter_files(docs_dir, (".md",)):
        for token in sorted(set(DOC_TEST_ID_TOKEN_RE.findall(read_text(doc)))):
            if token.split("-", 1)[0] in NON_TEST_ID_PREFIXES:
                continue
            if token not in code_ids and token not in ts_test_ids:
                f.error(
                    f"テスト ID `{token}` が {doc.name} で引用されているが"
                    "コードに無い"
                )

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


# ---------------------------------------------------------------------------
# チェック 6: design.md の設定キー表 ↔ SETTING_* 定数リテラル
# ---------------------------------------------------------------------------

SETTING_CONST_RE = re.compile(r'const\s+(SETTING_\w+)\s*:\s*&str\s*=\s*"([^"]+)"')


def extract_setting_keys() -> dict[str, str]:
    """SETTING_* 定数のキー名 → 定数名の対応を返す。"""
    keys: dict[str, str] = {}
    for path in iter_files(SRC_TAURI, (".rs",)):
        for m in SETTING_CONST_RE.finditer(
            strip_comments(read_text(path), path.suffix)
        ):
            keys[m.group(2)] = f"{path.relative_to(ROOT)} の {m.group(1)}"
    return keys


def check_settings(setting_keys: set[str]) -> Findings:
    f = Findings([])
    section_text = extract_section(read_text(DESIGN_MD), r"設定キー")
    if not section_text:
        f.error("design.md に設定キー表の節（見出しに「設定キー」を含む）が無い")
        return f

    doc_keys: set[str] = set()
    for row in table_rows(section_text):
        if not row:
            continue
        doc_keys.update(names_in_cell(row[0]))

    for key in sorted(setting_keys - doc_keys):
        f.error(f"設定キー `{key}` がコードにあるが設定キー表に無い")
    for key in sorted(doc_keys - setting_keys):
        f.error(f"設定キー `{key}` が設定キー表にあるが SETTING_* 定数に無い")

    if f.worst() == OK:
        f.ok(f"{len(setting_keys)} 件の設定キーが一致")
    return f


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
    changes_outputs: set[str] = set()
    referenced_change_outputs: list[tuple[str, str]] = []
    in_jobs = False
    current_job: str | None = None
    in_changes_outputs = False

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
        elif current_job == "changes":
            if re.match(r"^    outputs:\s*(?:#.*)?$", line):
                in_changes_outputs = True
                continue
            if re.match(r"^    [A-Za-z0-9_-]+:", line):
                in_changes_outputs = False
            elif in_changes_outputs:
                m = re.match(r"^      ([A-Za-z0-9_-]+):\s*", line)
                if m:
                    changes_outputs.add(m.group(1))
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
        for job_id, ref in referenced_change_outputs:
            if ref not in changes_outputs:
                f.error(
                    f"ジョブ `{job_id}` が参照する `needs.changes.outputs.{ref}` が "
                    "`changes.outputs` に定義されていない"
                )
        used_refs = {ref for _, ref in referenced_change_outputs}
        for out_key in sorted(changes_outputs - used_refs):
            f.warn(f"`changes.outputs.{out_key}` が他ジョブの if 条件で使われていない")

    if f.worst() == OK:
        f.ok(
            f"{len(job_ids) - 1} 件のジョブが `{GATE_JOB_ID}`（if: always()）の "
            "needs に網羅されている"
        )
    return f


# ---------------------------------------------------------------------------
# チェック 8〜10 共通: 参照の走査対象
# ---------------------------------------------------------------------------

# 要件 ID・決定記録 ID・設計書節番号の参照を拾う対象。
# コードはコメントも本文も走査する（これらの ID はコメントに書く規約）。
def doc_and_code_files() -> list[Path]:
    files = iter_files(DOCS_DIR, (".md",))
    files += [ROOT / "README.md", ROOT / "AGENTS.md"]
    files += iter_files(SRC_FRONTEND, (".ts", ".svelte"))
    files += iter_files(SRC_TAURI, (".rs",))
    files += iter_files(EXTENSION_DIR, (".js",))
    files += [
        p for p in iter_files(SCRIPTS_DIR, (".md", ".py"))
        if p.name != "check_docs_consistency.py"
    ]
    if WORKFLOWS_DIR.is_dir():
        files += iter_files(WORKFLOWS_DIR, (".yml", ".yaml"))
    files.append(WHEEL_LUA)
    return [p for p in files if p.is_file()]


# ---------------------------------------------------------------------------
# チェック 8: 要件 ID（FR-N / BG-N / INV-N）の参照 ↔ requirements-definition.md
# ---------------------------------------------------------------------------

REQ_ID_RE = re.compile(r"\b(FR|BG|INV)-(\d+)\b")
REQ_HEADING_RE = re.compile(r"^###\s+(FR|BG|INV)-(\d+)\b", re.M)


def check_requirement_ids() -> Findings:
    f = Findings([])
    req_text = read_text(REQUIREMENTS_MD)
    defined = {
        f"{m.group(1)}-{m.group(2)}" for m in REQ_HEADING_RE.finditer(req_text)
    }
    if not defined:
        f.error("requirements-definition.md から要件 ID 見出しを抽出できない")
        return f

    refs: dict[str, int] = {}
    for path in doc_and_code_files():
        for line in read_text(path).splitlines():
            # 定義見出し行そのものは参照として数えない
            # （他に参照が無い ID を未参照として検出するため）
            if path == REQUIREMENTS_MD and REQ_HEADING_RE.match(line):
                continue
            for m in REQ_ID_RE.finditer(line):
                rid = f"{m.group(1)}-{m.group(2)}"
                refs[rid] = refs.get(rid, 0) + 1

    for rid in sorted(refs, key=lambda r: (r.split("-")[0], int(r.split("-")[1]))):
        if rid not in defined:
            f.error(f"要件 ID `{rid}` が参照されているが requirements-definition.md に節が無い")
    for rid in sorted(
        defined - set(refs),
        key=lambda r: (r.split("-")[0], int(r.split("-")[1])),
    ):
        f.warn(f"要件 ID `{rid}` は定義済みだがどこからも参照されていない")

    if f.worst() == OK:
        f.ok(f"{len(refs)} 件の要件 ID 参照が定義と一致")
    return f


# ---------------------------------------------------------------------------
# チェック 9: 決定記録 ID（仕様決定 / 技術方針）の参照 ↔ decision-records.md
# ---------------------------------------------------------------------------

# 「仕様決定 A」「仕様決定 AM・AS」「仕様決定 AT と AU」「仕様決定 AC・AH」
# のような単記・連記を 1 塊で拾い、区切りで分割して各 ID を照合する。
# トークンは `-\d` 接尾辞（FR-19・INV-1 など決定 ID でない並記 ID）を
# 許容して後で除外し、後続が英数字の場合はトークンとみなさない
# （「仕様決定 AH、Phase 23」の Phase の P を ID と誤認しないため）。
DECISION_ID_TOKEN = r"[A-Z]+(?:-\d+)?(?![a-zA-Z0-9])"
DECISION_REF_RE = re.compile(
    rf"(仕様決定|技術方針)\s*({DECISION_ID_TOKEN}"
    rf"(?:(?:[・,、]|と)\s*{DECISION_ID_TOKEN})*)"
)


def decision_table_ids(heading: str) -> set[str]:
    """decision-records.md の指定見出しの表から ID 集合を取る。

    行内で `^[A-Z]+$` に一致する最初のセルを ID とする（ヘッダ行の `ID` セルは除く）。
    """
    section_text = extract_section(read_text(DECISIONS_MD), heading)
    ids: set[str] = set()
    for row in table_rows(section_text):
        for cell in row:
            if cell == "ID":
                continue
            if re.fullmatch(r"[A-Z]+", cell):
                ids.add(cell)
                break
    return ids


def check_decision_ids() -> Findings:
    f = Findings([])
    spec_ids = decision_table_ids(r"^仕様決定")
    tech_ids = decision_table_ids(r"^技術方針")
    if not spec_ids or not tech_ids:
        f.error("decision-records.md の「仕様決定」/「技術方針」表を読めない")
        return f

    refs_spec: set[str] = set()
    refs_tech: set[str] = set()
    for path in doc_and_code_files():
        text = read_text(path)
        for m in DECISION_REF_RE.finditer(text):
            ids = re.split(r"[・,、]|と", m.group(2))
            for rid in (i.strip() for i in ids if i.strip()):
                if "-" in rid:
                    # FR-19・INV-1 など、決定 ID ではない並記の要件/テスト ID
                    continue
                if m.group(1) == "仕様決定":
                    refs_spec.add(rid)
                    if rid in tech_ids:
                        f.error(
                            f"「仕様決定 {rid}」と参照されているが {rid} は"
                            f"技術方針表の ID（技術方針 {rid} の誤記か。{path.relative_to(ROOT)}）"
                        )
                    elif rid not in spec_ids:
                        f.error(
                            f"「仕様決定 {rid}」が参照されているが仕様決定表に無い"
                            f"（{path.relative_to(ROOT)}）"
                        )
                else:
                    refs_tech.add(rid)
                    if rid in spec_ids:
                        f.error(
                            f"「技術方針 {rid}」と参照されているが {rid} は"
                            f"仕様決定表の ID（仕様決定 {rid} の誤記か。{path.relative_to(ROOT)}）"
                        )
                    elif rid not in tech_ids:
                        f.error(
                            f"「技術方針 {rid}」が参照されているが技術方針表に無い"
                            f"（{path.relative_to(ROOT)}）"
                        )

    for rid in sorted(spec_ids - refs_spec):
        f.warn(f"仕様決定 {rid} は定義済みだがどこからも参照されていない")
    for rid in sorted(tech_ids - refs_tech):
        f.warn(f"技術方針 {rid} は定義済みだがどこからも参照されていない")

    if f.worst() == OK:
        f.ok(f"仕様決定 {len(refs_spec)} 件・技術方針 {len(refs_tech)} 件の参照が定義と一致")
    return f


# ---------------------------------------------------------------------------
# チェック 10: 設計書 §N / design.md §N の参照 ↔ design.md 見出し番号
# ---------------------------------------------------------------------------

# コード・docs 中の「設計書 §4.5」「design.md §3.4.1」参照。
# 範囲参照 `§6.2〜§7` / `§6.2〜6.3` は終端も照合する。
# 「要件定義 §5」等の非設計書参照は接頭辞必須で拾わない。
SECTION_REF_RE = re.compile(
    r"(?:設計書|design\.md)\s*§\s*(\d+(?:\.\d+)*)"
    r"(?:\s*〜\s*§?\s*(\d+(?:\.\d+)*))?"
)
# design.md 自内の裸 `§N` 参照（接頭辞なし）
DESIGN_SELF_SECTION_RE = re.compile(r"§\s*(\d+(?:\.\d+)*)")
HEADING_NUM_RE = re.compile(r"^#{2,4}\s+(\d+(?:\.\d+)*)", re.M)


def check_design_sections() -> Findings:
    f = Findings([])
    design_text = read_text(DESIGN_MD)
    defined = set(HEADING_NUM_RE.findall(design_text))
    if not defined:
        f.error("design.md から見出し番号を抽出できない")
        return f

    refs: list[tuple[str, str]] = []  # (番号, 出所)
    for path in doc_and_code_files():
        for m in SECTION_REF_RE.finditer(read_text(path)):
            refs.append((m.group(1), f"{path.relative_to(ROOT)}"))
            if m.group(2):
                refs.append((m.group(2), f"{path.relative_to(ROOT)}"))
    # design.md 自内の裸 § 参照（上記で拾った接頭辞付きと重複してもよい）
    for m in DESIGN_SELF_SECTION_RE.finditer(design_text):
        refs.append((m.group(1), "docs/design.md（自内参照）"))

    bad = sorted({num for num, _ in refs if num not in defined})
    for num in bad:
        locs = sorted({src for n, src in refs if n == num})
        f.error(f"§{num} への参照があるが design.md に該当見出しが無い（{', '.join(locs)}）")

    if f.worst() == OK:
        f.ok(f"{len({n for n, _ in refs})} 件の節番号参照が見出しと一致")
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
    for path in iter_files(SRC_TAURI, (".rs",)):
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
    for path in iter_files(SRC_TAURI, (".rs",)):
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

    nh_file = native_host_path or (ROOT / "src-tauri" / "src" / "native_host.rs")
    mf_file = manifest_path or (EXTENSION_DIR / "manifest.json")
    native_host = read_text(nh_file)
    background = read_text(EXTENSION_DIR / "background.js")
    deep_link = read_text(ROOT / "src-tauri" / "src" / "deep_link.rs")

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
    section_341 = extract_section(read_text(DESIGN_MD), r"^3\.4\.1\b")
    if section_341 and host_name_expected not in section_341:
        f.error(f"design.md §3.4.1 にホスト名 `{host_name_expected}` の記載が無い")

    m = re.search(r'EXTENSION_ID\s*:\s*&str\s*=\s*"([^"]+)"', native_host)
    if not m:
        f.error("native_host.rs の EXTENSION_ID を読めない")
    else:
        ext_id = m.group(1)
        if ext_id not in read_text(DECISIONS_MD):
            f.error(
                f"EXTENSION_ID `{ext_id}` が decision-records.md に記載されていない"
            )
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
# チェック 14: docs 間リンク [..](path) の存在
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
        f.ok(f"{checked} 件の docs 間リンクが全て有効")
    return f


# ---------------------------------------------------------------------------
# チェック 15: design.md §11 リポジトリ構成ツリーの掲載パス存在（WARN 限定）
# ---------------------------------------------------------------------------


def check_repo_tree() -> Findings:
    """§11 のツリーは説明図で完全網羅を意図していないため、列挙されたパスの
    存在だけを WARN で報告し、逆方向（実在するが未掲載）は検出しない。
    """
    f = Findings([])
    section_text = extract_section(read_text(DESIGN_MD), r"リポジトリ構成")
    if not section_text:
        f.error("design.md にリポジトリ構成の節が無い")
        return f
    m = re.search(r"```(?:text)?\n(.*?)```", section_text, re.S)
    if not m:
        f.error("リポジトリ構成のツリー（``` ブロック）が見つからない")
        return f

    checked = 0
    stack: list[tuple[int, str]] = []  # (インデント幅, ディレクトリ名)
    for line in m.group(1).splitlines():
        # `#` 以降はコメント、空行は飛ばす
        body = re.sub(r"\s+#.*$", "", line).rstrip()
        stripped = body.strip()
        if not stripped:
            continue
        indent = len(line) - len(line.lstrip())
        is_dir = stripped.endswith("/")
        # `A / B / C` は同階層の並記。パス内の / はスペースを伴わない
        tokens = [
            t.strip().rstrip("/") for t in stripped.split(" / ") if t.strip()
        ]
        for token in tokens:
            if token == "yt-browser":  # ルート行はリポジトリ根自体
                continue
            while stack and stack[-1][0] >= indent:
                stack.pop()
            parts = [name for _, name in stack] + [token]
            rel = "/".join(parts)
            checked += 1
            if not (ROOT / rel).exists():
                f.warn(f"ツリー掲載パス `{rel}` がリポジトリに存在しない")
        if is_dir and tokens and tokens[-1] != "yt-browser":
            stack.append((indent, tokens[-1]))
    if f.worst() == OK:
        f.ok(f"§11 ツリーの {checked} 件の掲載パスが全て存在")
    return f


# ---------------------------------------------------------------------------
# チェック 16: decision-records.md の Markdown 表構文
# ---------------------------------------------------------------------------


def check_decision_tables(decisions_md: Path = DECISIONS_MD) -> Findings:
    f = Findings([])
    text = read_text(decisions_md)
    checked_rows = 0
    for heading in (r"^仕様決定", r"^技術方針"):
        section_text = extract_section(text, heading)
        if not section_text:
            f.error(f"decision-records.md に見出し `{heading}` が無い")
            continue
        in_table = False
        seen_blank = False
        for i, line in enumerate(section_text.splitlines(), 1):
            s = line.strip()
            if s.startswith("|"):
                if seen_blank:
                    f.error(
                        f"decision-records.md（{heading} 節内 +{i} 行目）: "
                        "表の途中に空行があり表が分断されている"
                    )
                    seen_blank = False
                in_table = True
                if s.startswith("||"):
                    f.error(
                        f"decision-records.md（{heading} 節内 +{i} 行目）: "
                        "行頭に余分な `|`（`||`）がある"
                    )
                    continue
                cells = [c.strip() for c in re.split(r"(?<!\\)\|", s.strip("|"))]
                if len(cells) != 3:
                    f.error(
                        f"decision-records.md（{heading} 節内 +{i} 行目）: "
                        f"表の列数が 3 ではない（{len(cells)} 列）"
                    )
                    continue
                if not all(re.fullmatch(r":?-{2,}:?", c) for c in cells):
                    checked_rows += 1
            elif in_table and not s:
                seen_blank = True
    if f.worst() == OK:
        f.ok(f"仕様決定・技術方針表の全 {checked_rows} 行が 3 列・空行分断なし")
    return f


# ---------------------------------------------------------------------------
# チェック 17: 実装計画・実装履歴・README のフェーズ整合
# ---------------------------------------------------------------------------

README_MD = ROOT / "README.md"
IMPL_PLAN_MD = DOCS_DIR / "implementation-plan.md"
IMPL_HISTORY_MD = DOCS_DIR / "implementation-history.md"
PHASE_HEADING_RE = re.compile(r"^###\s+Phase\s+(\d+)：", re.M)
README_TOTAL_PHASE_RE = re.compile(r"全フェーズ（Phase\s+0〜(\d+)）")
README_HISTORY_PHASE_RE = re.compile(r"Phase\s+0〜(\d+)\s+の完了済み実装履歴")
PLAN_HISTORY_PHASE_RE = re.compile(r"Phase\s+0〜(\d+)\s+の完了済み記録")


def check_implementation_phases(
    impl_plan_md: Path = IMPL_PLAN_MD,
    impl_history_md: Path = IMPL_HISTORY_MD,
    readme_md: Path = README_MD,
) -> Findings:
    f = Findings([])
    missing_files = [
        p for p in (impl_history_md, impl_plan_md, readme_md) if not p.is_file()
    ]
    if missing_files:
        for p in missing_files:
            rel = p.relative_to(ROOT) if p.is_relative_to(ROOT) else p
            f.error(f"{rel} が見つからない")
        return f

    history_text = read_text(impl_history_md)
    plan_text = read_text(impl_plan_md)
    readme_text = read_text(readme_md)

    history_nums = [int(n) for n in PHASE_HEADING_RE.findall(history_text)]
    plan_nums = [int(n) for n in PHASE_HEADING_RE.findall(plan_text)]

    if not history_nums:
        f.error("implementation-history.md に `### Phase N：` 見出しが無い")
    if not plan_nums:
        f.error("implementation-plan.md に `### Phase N：` 見出しが無い")
    if not history_nums or not plan_nums:
        return f

    counts: dict[int, list[str]] = {}
    for n in history_nums:
        counts.setdefault(n, []).append("implementation-history.md")
    for n in plan_nums:
        counts.setdefault(n, []).append("implementation-plan.md")
    for n, locs in sorted(counts.items()):
        if len(locs) > 1:
            f.error(f"Phase {n} の見出しが重複している（{', '.join(locs)}）")

    if history_nums != sorted(history_nums):
        f.error("implementation-history.md の Phase 見出し順が昇順になっていない")
    if plan_nums != sorted(plan_nums):
        f.error("implementation-plan.md の Phase 見出し順が昇順になっていない")

    all_nums = sorted(counts)
    expected = list(range(0, all_nums[-1] + 1))
    missing = sorted(set(expected) - set(all_nums))
    if missing:
        f.error(f"Phase 見出しに連番の抜けがある: {missing}")

    last_all = all_nums[-1]
    last_hist = max(history_nums)
    first_plan = min(plan_nums)
    if last_hist >= first_plan:
        f.error(
            f"implementation-history.md の末尾 Phase {last_hist} と "
            f"implementation-plan.md の先頭 Phase {first_plan} の境界が逆転している"
        )

    range_checks = [
        (
            README_TOTAL_PHASE_RE,
            readme_text,
            last_all,
            "README.md に `全フェーズ（Phase 0〜N）` の表記が無い",
            "README.md の全フェーズ表記",
            "実見出しの末尾",
        ),
        (
            README_HISTORY_PHASE_RE,
            readme_text,
            last_hist,
            "README.md に `Phase 0〜N の完了済み実装履歴` の表記が無い",
            "README.md の実装履歴表記",
            "implementation-history.md の末尾",
        ),
        (
            PLAN_HISTORY_PHASE_RE,
            plan_text,
            last_hist,
            "implementation-plan.md に `Phase 0〜N の完了済み記録` の表記が無い",
            "implementation-plan.md の完了済み記録表記",
            "implementation-history.md の末尾",
        ),
    ]
    for pattern, text, expected_num, missing_msg, label, target_label in range_checks:
        matches = pattern.findall(text)
        if not matches:
            f.error(missing_msg)
            continue
        for num_str in matches:
            if int(num_str) != expected_num:
                f.error(
                    f"{label} Phase 0〜{num_str} が {target_label} Phase {expected_num} と不一致"
                )

    if f.worst() == OK:
        f.ok(
            f"Phase 0〜{last_all}（履歴 0〜{last_hist} / "
            f"計画 {first_plan}〜{max(plan_nums)} / README 表記）が重複・欠番なく一致"
        )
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
    r"(?<![A-Za-z0-9_.-])((?:scripts|docs|src-tauri|extension)[/\\][A-Za-z0-9_.*\\/-]+)"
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


def check_window_min_width(
    decisions_md: Path = DECISIONS_MD, tauri_conf: Path = TAURI_CONF
) -> Findings:
    f = Findings([])

    # 決定記録側: 「仕様決定」節の EH 行だけから指定値を読む。
    # 行内には実測幅（540px 等）も並ぶため、バッククートを外したうえで
    # `minWidth: <数値>` の形に直結する値だけを拾う
    decisions = read_text(decisions_md)
    spec_section = extract_section(decisions, r"^仕様決定")
    spec_values: list[int] = []
    for row in table_rows(spec_section):
        if len(row) < 3 or row[0] != "EH":
            continue
        m = re.search(r"minWidth\s*:\s*(\d+)", row[2].replace("`", ""))
        if m:
            spec_values.append(int(m.group(1)))
    if len(spec_values) != 1:
        f.error(
            f"決定記録の minWidth 指定が {len(spec_values)} 件（1 件であること）"
        )
        return f
    spec = spec_values[0]

    # コード側: tauri.conf.json の本体ウィンドウ（windows 先頭）の minWidth
    conf = json.loads(read_text(tauri_conf))
    windows = conf.get("app", {}).get("windows", [])
    if not windows:
        f.error("tauri.conf.json に windows 定義が無い")
        return f
    actual = windows[0].get("minWidth")
    if actual is None:
        f.error("tauri.conf.json の本体ウィンドウに minWidth が無い")
    elif actual != spec:
        f.error(f"minWidth が不一致（conf: {actual} / 仕様決定: {spec}）")

    if f.worst() == OK:
        f.ok(f"本体ウィンドウ minWidth {spec} が仕様決定と一致")
    return f

# ---------------------------------------------------------------------------


def main() -> int:
    checks: list[tuple[str, Findings]] = []
    setting_keys = set(extract_setting_keys())
    ts_decl_ids, _ = scan_ts_test_ids()

    checks.append(("check 1: コマンド表", check_commands()))
    checks.append(("check 2: イベント表", check_events()))
    checks.append(("check 4: i18n キー", check_i18n(setting_keys)))
    checks.append(("check 5: テスト ID", check_test_ids(set(ts_decl_ids))))
    checks.append(("check 6: 設定キー表", check_settings(setting_keys)))
    checks.append(("check 7: CI 集約ジョブ", check_ci_gate()))
    checks.append(("check 8: 要件 ID", check_requirement_ids()))
    checks.append(("check 9: 決定記録 ID", check_decision_ids()))
    checks.append(("check 10: 設計書節参照", check_design_sections()))
    checks.append(("check 11: .test.ts テスト ID", check_ts_test_ids()))
    checks.append(("check 12: 窓ラベルと capability", check_window_labels()))
    checks.append(("check 13: 拡張・識別子定数", check_extension_constants()))
    checks.append(("check 14: docs 間リンク", check_doc_links()))
    checks.append(("check 15: リポジトリ構成ツリー", check_repo_tree()))
    checks.append(("check 16: 決定記録表構文", check_decision_tables()))
    checks.append(("check 17: 実装計画フェーズ番号", check_implementation_phases()))
    checks.append(("check 18: テキスト健全性と構文", check_text_and_syntax()))
    checks.append(("check 19: Rust モジュール循環依存・層方向", check_rust_module_cycles()))
    checks.append(("check 20: 開発資産・不変条件整合", check_dev_assets_and_invariants()))
    checks.append(("check 21: 本体ウィンドウ最小幅", check_window_min_width()))
    # チェック 3（§8 DDL ↔ 適用後スキーマ）は src-tauri の
    # ddl_matches_design_section8 テストが担う

    has_error = False
    for title, findings in checks:
        print(f"[{findings.worst()}] {title}")
        for level, message in findings.items:
            print(f"    {level}: {message}")
        has_error = has_error or findings.worst() == ERROR

    return 1 if has_error else 0


if __name__ == "__main__":
    sys.exit(main())
