"""C-05 (doc-links) / C-06 (text-and-syntax): 残存 Markdown リンクとテキスト・構文健全性検査。"""

from __future__ import annotations

import json
import re
import xml.etree.ElementTree as ET
from pathlib import Path, PurePosixPath

from .model import DOCS_DIR, Findings, OK, ROOT, SCRIPTS_DIR, iter_files, read_text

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

