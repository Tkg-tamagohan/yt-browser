"""C-05 (doc-links) / C-06 (text-and-syntax) / C-09 (protected-settings-docs): 残存 Markdown リンク・構文健全性・保護設定キー整合検査。"""

from __future__ import annotations

import json
import os
import re
import xml.etree.ElementTree as ET
from pathlib import Path

from .model import (
    DOCS_DIR,
    Findings,
    OK,
    ROOT,
    SCRIPTS_DIR,
    SRC_YTB_CORE,
    iter_files,
    read_text,
)
from .rust_lex import strip_comments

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
# C-06 (text-and-syntax): テキスト健全性（U+FFFD・競合マーカー）と JSON/XML 構文
# ---------------------------------------------------------------------------

CONFLICT_MARKER_RE = re.compile(
    r"^(?:<{7}(?:\s|$)|={7}$|>{7}(?:\s|$))", re.M
)
TEXT_CHECK_SUFFIXES = {
    ".md", ".ts", ".js", ".rs", ".py", ".ps1", ".nsi",
    ".yml", ".yaml", ".json", ".toml", ".html", ".css", ".lua", ".xml",
}
SKIP_DIR_NAMES = {
    "node_modules", "target", ".git", "build", "__pycache__", "gen", ".ffmpeg-cache",
}


def iter_repo_text_files(root: Path = ROOT) -> list[Path]:
    out: list[Path] = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if d not in SKIP_DIR_NAMES)
        base = Path(dirpath)
        for name in filenames:
            p = base / name
            if p.suffix not in TEXT_CHECK_SUFFIXES:
                continue
            if not p.is_file():
                continue
            out.append(p)
    out.sort()
    return out


def check_text_and_syntax(root: Path = ROOT) -> Findings:
    f = Findings([])
    text_files = iter_repo_text_files(root)
    checked_text = 0
    checked_structured = 0

    for p in text_files:
        rel = p.relative_to(root)
        try:
            content = p.read_text(encoding="utf-8-sig")
        except UnicodeDecodeError as e:
            f.error(f"{rel}: UTF-8 デコードに失敗（{e}）")
            continue
        checked_text += 1
        if "\ufffd" in content:
            f.error(f"{rel}: 置換文字 U+FFFD（文字化け）が含まれている")
        if CONFLICT_MARKER_RE.search(content):
            f.error(f"{rel}: マージ競合マーカーが残存している")

        if p.suffix == ".json":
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
# C-09 (protected-settings-docs): 保護・暗号化設定キーと docs/features.md 整合
# ---------------------------------------------------------------------------

EXPORT_RS = SRC_YTB_CORE / "db" / "export.rs"
FEATURES_MD = DOCS_DIR / "features.md"

_RUST_STR_SLICE_BODY_RE = re.compile(
    r'^(?:\s*"[^"]+"\s*,)*\s*(?:"[^"]+"\s*,?)?\s*$'
)
_SAME_PARAGRAPH_GAP = r"(?:[ \t\u3000]*(?:\r?\n[ \t\u3000]*)?)"
_PROTECTED_COUNT_RE = re.compile(r"ローカル保護\s*(\d+)\s*キー")
_ENCRYPTED_COUNT_RE = re.compile(r"`ENCRYPTED_LOCAL_SETTINGS`\s*(\d+)\s*キー")
_PROTECTED_KEY_LIST_RE = re.compile(
    rf"ローカル保護\s*\d+\s*キー{_SAME_PARAGRAPH_GAP}[（(]([^）)]*`[^）)]*)[）)]"
)
_ENCRYPTED_KEY_LIST_RE = re.compile(
    rf"`ENCRYPTED_LOCAL_SETTINGS`\s*\d+\s*キー{_SAME_PARAGRAPH_GAP}[（(]([^）)]*`[^）)]*)[）)]"
)


def _extract_rust_str_slice_const(
    source: str,
    const_name: str,
    *,
    rel_label: str,
    findings: Findings,
) -> list[str] | None:
    pattern = re.compile(
        rf"\b(?:pub(?:\([^)]*\))?\s+)?const\s+{re.escape(const_name)}"
        r"\s*:\s*&\s*\[\s*&\s*str\s*\]\s*=\s*&\[(.*?)\]\s*;",
        re.DOTALL,
    )
    matches = list(pattern.finditer(source))
    if not matches:
        findings.error(f"{rel_label} から定数 `{const_name}` の文字列スライス定義を読めない")
        return None
    if len(matches) > 1:
        findings.error(f"{rel_label} に定数 `{const_name}` が複数定義されている（{len(matches)} 件）")
        return None
    body = matches[0].group(1)
    if not _RUST_STR_SLICE_BODY_RE.fullmatch(body):
        findings.error(f"{rel_label} の定数 `{const_name}` に文字列リテラル以外の要素が含まれている")
        return None
    keys = re.findall(r'"([^"]+)"', body)
    if not keys:
        findings.error(f"{rel_label} の定数 `{const_name}` が空である")
        return None
    dups = sorted({k for k in keys if keys.count(k) > 1})
    if dups:
        findings.error(f"{rel_label} の定数 `{const_name}` に重複キーがある: {dups}")
    return keys


_MARKDOWN_HEADING_RE = re.compile(r"^\s{0,3}#{1,6}(?:\s|$)")
_MARKDOWN_LIST_ITEM_RE = re.compile(r"^\s*(?:[-*+]|\d+[.)])\s+")


def _split_markdown_paragraphs(text: str) -> list[str]:
    """簡易ブロック境界（空行・ATX 見出し・箇条書き開始）で Markdown 段落へ分割する。"""
    paragraphs: list[str] = []
    current: list[str] = []
    for line in text.splitlines():
        if not line.strip():
            if current:
                paragraphs.append("\n".join(current))
                current = []
            continue
        if _MARKDOWN_HEADING_RE.match(line):
            if current:
                paragraphs.append("\n".join(current))
                current = []
            paragraphs.append(line)
            continue
        if _MARKDOWN_LIST_ITEM_RE.match(line) and current:
            paragraphs.append("\n".join(current))
            current = [line]
            continue
        current.append(line)
    if current:
        paragraphs.append("\n".join(current))
    return paragraphs


def _check_docs_setting_mentions(
    docs_text: str,
    *,
    label: str,
    rel_label: str,
    count_re: re.Pattern[str],
    key_list_re: re.Pattern[str],
    expected_keys: list[str],
    findings: Findings,
) -> None:
    expected_count = len(expected_keys)
    expected_set = set(expected_keys)

    count_matches = list(count_re.finditer(docs_text))
    if not count_matches:
        findings.error(f"{rel_label} に {label} の件数表記が見つからない")
    else:
        for m in count_matches:
            actual_count = int(m.group(1))
            if actual_count != expected_count:
                findings.error(
                    f"{rel_label} の {label} 件数表記 `{m.group(0)}` が "
                    f"実装定義（{expected_count} 件）と不一致"
                )

    paragraphs = _split_markdown_paragraphs(docs_text)
    list_matches = [m for para in paragraphs for m in key_list_re.finditer(para)]
    if not list_matches:
        findings.error(f"{rel_label} に {label} のキー一覧表記が見つからない")
    else:
        for m in list_matches:
            listed = re.findall(r"`([^`]+)`", m.group(1))
            dups = sorted({k for k in listed if listed.count(k) > 1})
            if dups:
                findings.error(
                    f"{rel_label} の {label} キー一覧 `{m.group(0)}` に重複キーがある: {dups}"
                )
            listed_set = set(listed)
            missing = sorted(expected_set - listed_set)
            extra = sorted(listed_set - expected_set)
            if missing or extra:
                findings.error(
                    f"{rel_label} の {label} キー一覧が実装定義と不一致 "
                    f"(不足={missing}, 余剰={extra})"
                )


def _display_rel(path: Path) -> str:
    return path.relative_to(ROOT).as_posix() if path.is_relative_to(ROOT) else str(path)


def check_protected_settings_docs(
    export_rs: Path = EXPORT_RS,
    features_md: Path = FEATURES_MD,
) -> Findings:
    """LOCAL_PROTECTED_SETTINGS / ENCRYPTED_LOCAL_SETTINGS の真部分集合性と docs/features.md 整合を検査する。"""
    f = Findings([])
    export_label = _display_rel(export_rs)
    features_label = _display_rel(features_md)

    if not export_rs.is_file():
        f.error(f"{export_label} が見つからない")
        return f
    if not features_md.is_file():
        f.error(f"{features_label} が見つからない")
        return f

    stripped_rs = strip_comments(read_text(export_rs), ".rs")
    protected_keys = _extract_rust_str_slice_const(
        stripped_rs,
        "LOCAL_PROTECTED_SETTINGS",
        rel_label=export_label,
        findings=f,
    )
    encrypted_keys = _extract_rust_str_slice_const(
        stripped_rs,
        "ENCRYPTED_LOCAL_SETTINGS",
        rel_label=export_label,
        findings=f,
    )
    if protected_keys is None or encrypted_keys is None:
        return f

    protected_set = set(protected_keys)
    encrypted_set = set(encrypted_keys)
    not_protected = sorted(encrypted_set - protected_set)
    if not_protected:
        f.error(
            f"{export_label} の ENCRYPTED_LOCAL_SETTINGS に "
            f"LOCAL_PROTECTED_SETTINGS 外のキーが含まれている: {not_protected}"
        )
    elif encrypted_set == protected_set:
        f.error(
            f"{export_label} の ENCRYPTED_LOCAL_SETTINGS は "
            "LOCAL_PROTECTED_SETTINGS の真部分集合である必要がある（現在同集合）"
        )

    docs_text = read_text(features_md)
    _check_docs_setting_mentions(
        docs_text,
        label="LOCAL_PROTECTED_SETTINGS",
        rel_label=features_label,
        count_re=_PROTECTED_COUNT_RE,
        key_list_re=_PROTECTED_KEY_LIST_RE,
        expected_keys=protected_keys,
        findings=f,
    )
    _check_docs_setting_mentions(
        docs_text,
        label="ENCRYPTED_LOCAL_SETTINGS",
        rel_label=features_label,
        count_re=_ENCRYPTED_COUNT_RE,
        key_list_re=_ENCRYPTED_KEY_LIST_RE,
        expected_keys=encrypted_keys,
        findings=f,
    )

    if f.worst() == OK:
        f.ok(
            f"ローカル保護 {len(protected_set)} キー / "
            f"ENCRYPTED_LOCAL_SETTINGS {len(encrypted_set)} キーの真部分集合性と "
            f"{features_label} の件数・キー集合が一致"
        )
    return f

