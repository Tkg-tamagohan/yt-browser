"""整合チェック共通のパス定数・結果モデル・ファイル補助関数。"""

from __future__ import annotations

import re
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
USER_GUIDE_MD = ROOT / "docs" / "user-guide.md"
SRC_YTB_CORE = ROOT / "crates" / "ytb-core" / "src"
SRC_YTB_CORE_TESTS = ROOT / "crates" / "ytb-core" / "tests"
SRC_YTB_GPUI = ROOT / "crates" / "ytb-gpui" / "src"
SRC_YTB_GPUI_TESTS = ROOT / "crates" / "ytb-gpui" / "tests"
SRC_YTB_PLAYER = ROOT / "crates" / "ytb-player" / "src"
SRC_YTB_PLAYER_TESTS = ROOT / "crates" / "ytb-player" / "tests"
EXTENSION_DIR = ROOT / "extension"
WHEEL_LUA = ROOT / "crates" / "ytb-core" / "mpv" / "wheel.lua"
WORKFLOWS_DIR = ROOT / ".github" / "workflows"
DOCS_DIR = ROOT / "docs"
SCRIPTS_DIR = ROOT / "scripts"

OK = "OK"
WARN = "WARN"
ERROR = "ERROR"

RUST_UPPER_MODULES = frozenset({"lib", "main", "commands", "error", "adapters"})
RUST_SHARED_MODULES = frozenset({"db", "model", "util", "ports"})
PLAYER_UPPER_MODULES = frozenset({"main", "lib", "cli", "ipc", "session"})
PLAYER_SHARED_MODULES = frozenset({"model", "protocol", "ringbuf", "error", "sync"})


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

