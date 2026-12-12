"""C-02 (rust-test-ids): Rust テスト ID（DB-XX-NN）のコード側重複と #[test] 直下配置検査。"""

from __future__ import annotations

import re
from pathlib import Path

from .model import (
    Findings,
    OK,
    ROOT,
    SRC_YTB_CORE,
    SRC_YTB_CORE_TESTS,
    SRC_YTB_GPUI,
    SRC_YTB_GPUI_TESTS,
    SRC_YTB_PLAYER,
    SRC_YTB_PLAYER_TESTS,
    iter_files,
    read_text,
)

TEST_ID_DOC_COMMENT_RE = re.compile(r"^\s*///.*?\b(DB-[A-Z]+-\d+)\b")
TEST_ATTR_RE = re.compile(r"^\s*#\[(?:tokio::)?test\]")


def _rust_workspace_files(
    src_dir: Path | None = None,
    tests_dir: Path | None = None,
) -> list[Path]:
    """Rust ソース・テストファイル一覧を返す。"""
    files: list[Path] = []
    if src_dir is not None:
        if src_dir.is_dir():
            files += iter_files(src_dir, (".rs",))
        if tests_dir is not None and tests_dir.is_dir():
            files += iter_files(tests_dir, (".rs",))
        return files
    for d in (
        SRC_YTB_CORE,
        SRC_YTB_CORE_TESTS,
        SRC_YTB_GPUI,
        SRC_YTB_GPUI_TESTS,
        SRC_YTB_PLAYER,
        SRC_YTB_PLAYER_TESTS,
    ):
        if d.is_dir():
            files += iter_files(d, (".rs",))
    return files


def check_test_ids(
    src_dir: Path | None = None,
    tests_dir: Path | None = None,
) -> Findings:
    f = Findings([])

    rs_files = _rust_workspace_files(src_dir, tests_dir)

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

