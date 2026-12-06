#!/usr/bin/env python3
"""CI の変更ファイル判定（二層制御・クレート依存別スコープ）およびローカル差分検証を行う。

GitHub Ruleset の必須ステータスチェック（名前 `CI` / ジョブ `ci-status`）は
ワークフロー自体が起動して `ci-status` が完了しないと永久 Pending になるため、
`on:` の `paths-ignore` ではなく本スクリプトによるジョブ単位スキップを使う。

二層制御の原則:
- 第 1 層（`pull_request` イベント）: 変更ファイル群とクレート逆依存関係に基づき、
  必要なジョブおよび Windows 内クレートスコープのみを有効化する。
- 第 2 層（`push` / `merge_group` / `workflow_dispatch` / 未知イベント / 差分取得不能 / 空リスト）:
  フェイルセーフおよび統合ゲートとして全 7 フラグを `true`（フルスイート）へ強制フォールバックする。

ローカル Inner-loop 検証モード:
  python3 scripts/ci_changes.py --local-base origin/gpui --plan
  python3 scripts/ci_changes.py --local-base origin/gpui --run
  python3 scripts/ci_changes.py --local-base origin/gpui --full --plan

CI モード:
  python3 scripts/ci_changes.py --event pull_request --base <sha> --head <sha>
  python3 scripts/ci_changes.py --event push --before <sha> --after <sha>
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
import os
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Sequence

ROOT = Path(__file__).resolve().parent.parent
ZERO_SHA = "0" * 40

ALL_FLAG_NAMES = (
    "run_frontend",
    "run_rustfmt",
    "run_rust",
    "run_windows",
    "run_windows_tauri",
    "run_windows_gpui",
    "run_windows_signing",
)

# 非コードファイル（スキップ判定で安全にコード検証から外せる対象）
# SC-11 により全パスの実在が検証される。
NON_CODE_FILES = {
    "README.md",
    "AGENTS.md",
    "LICENSE",
    "scripts/README.md",
}
NON_CODE_PREFIXES = (
    "docs/",
    ".devin/",
    ".vscode/",
    ".agents/",
)

RUST_COMMON_FILES = {
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain",
    "rust-toolchain.toml",
}

FRONTEND_FILES = {
    "package.json",
    "pnpm-lock.yaml",
    "index.html",
}

FRONTEND_PREFIXES = (
    "src/",
    "static/",
    "extension/",
)

COMMON_CONTROLS_ENCODED_RUSTFLAGS = (
    "-Clink-arg=/MANIFEST:EMBED"
    "\x1f"
    "-Clink-arg=/MANIFESTDEPENDENCY:type='win32' "
    "name='Microsoft.Windows.Common-Controls' version='6.0.0.0' "
    "processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
)


@dataclass(frozen=True)
class VerificationStep:
    """ローカル検証 1 ステップの定義。"""

    name: str
    display_command: str
    argv: tuple[str, ...] | None = None
    env_overrides: dict[str, str] = field(default_factory=dict)
    skip_reason: str | None = None


def all_true_flags() -> dict[str, bool]:
    """全 7 フラグ True（フルスイート / フェイルセーフ）を返す。"""
    return {name: True for name in ALL_FLAG_NAMES}


def all_false_flags() -> dict[str, bool]:
    """全 7 フラグ False（consistency 常時実行のみ）を返す。"""
    return {name: False for name in ALL_FLAG_NAMES}


def normalize_path(path: str) -> str:
    """パス区切りを POSIX 形式に揃え、先頭の `./` を除く。"""
    p = path.strip().replace("\\", "/")
    while p.startswith("./"):
        p = p[2:]
    return p


def is_doc_or_meta_path(path: str) -> bool:
    """変更ファイルがドキュメントまたは開発メタファイルのみに属するか判定する。"""
    p = normalize_path(path)
    if not p:
        return False
    if p in NON_CODE_FILES:
        return True
    return any(p.startswith(prefix) for prefix in NON_CODE_PREFIXES)


def _is_root_script_file(p: str, suffix: str) -> bool:
    if not p.startswith("scripts/") or not p.endswith(suffix):
        return False
    rest = p[len("scripts/") :]
    return bool(rest) and "/" not in rest


def _is_frontend_path(p: str) -> bool:
    if p in FRONTEND_FILES:
        return True
    if any(p.startswith(prefix) for prefix in FRONTEND_PREFIXES):
        return True
    if "/" not in p:
        if p.startswith("svelte.config.") or p.startswith("vite.config."):
            return True
        if p.startswith("tsconfig") and p.endswith(".json"):
            return True
    return False


def _classify_single_path(p: str) -> dict[str, bool]:
    """正規化済み単一パスに対応する 7 フラグを返す（未知パスは全 True）。"""
    # 1. 非コード文書・開発メタ
    if is_doc_or_meta_path(p):
        return all_false_flags()

    # 2. CI 判定本体・ワークフロー（全 7 フラグ True）
    if p == "scripts/ci_changes.py" or p.startswith(".github/"):
        return all_true_flags()

    # 3. 補助 Python スクリプト（ci_changes.py 除く、consistency 常時実行で検証）
    if _is_root_script_file(p, ".py"):
        return all_false_flags()

    # 4. Windows 署名 PowerShell スクリプト
    if _is_root_script_file(p, ".ps1"):
        flags = all_false_flags()
        flags["run_windows"] = True
        flags["run_windows_signing"] = True
        return flags

    # 5. Rust ワークスペース共通基盤・共有コア ytb-core（両上位クレートへ波及）
    if p in RUST_COMMON_FILES or p.startswith("crates/ytb-core/"):
        flags = all_false_flags()
        flags["run_rustfmt"] = True
        flags["run_rust"] = True
        flags["run_windows"] = True
        flags["run_windows_tauri"] = True
        flags["run_windows_gpui"] = True
        return flags

    # 6. GPUI 上位クレート単独
    if p.startswith("crates/ytb-gpui/"):
        flags = all_false_flags()
        flags["run_rustfmt"] = True
        flags["run_windows"] = True
        flags["run_windows_gpui"] = True
        return flags

    # 7. Tauri バンドル連携設定（frontendDist 連携のため frontend も有効化）
    if p == "src-tauri/tauri.conf.json":
        flags = all_false_flags()
        flags["run_frontend"] = True
        flags["run_rustfmt"] = True
        flags["run_rust"] = True
        flags["run_windows"] = True
        flags["run_windows_tauri"] = True
        return flags

    # 8. Tauri 上位クレート単独
    if p.startswith("src-tauri/"):
        flags = all_false_flags()
        flags["run_rustfmt"] = True
        flags["run_rust"] = True
        flags["run_windows"] = True
        flags["run_windows_tauri"] = True
        return flags

    # 9. フロントエンド・ブラウザ拡張
    if _is_frontend_path(p):
        flags = all_false_flags()
        flags["run_frontend"] = True
        return flags

    # 10. 未知パスは安全側へ倒して全 7 フラグ True
    return all_true_flags()


def classify_paths(paths: Sequence[str] | None) -> dict[str, bool]:
    """変更ファイル一覧から各ジョブ・スコープの実行フラグ（7 種）を返す。

    `paths` が None（差分取得不能または統合ゲートイベント）または空列の場合は
    フェイルセーフとして全 7 フラグを True にする。
    """
    if not paths:
        return all_true_flags()

    normalized = [normalize_path(p) for p in paths if normalize_path(p)]
    if not normalized:
        return all_true_flags()

    merged = all_false_flags()
    for path in normalized:
        single = _classify_single_path(path)
        for key in ALL_FLAG_NAMES:
            merged[key] = merged[key] or single[key]

    merged["run_windows"] = (
        merged["run_windows_tauri"]
        or merged["run_windows_gpui"]
        or merged["run_windows_signing"]
    )
    return merged


def _git(repo_root: Path, args: list[str]) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        ["git", "-c", "core.quotePath=false", *args],
        cwd=repo_root,
        capture_output=True,
    )


def _resolve_commit_ref(repo_root: Path, ref: str | None) -> str | None:
    """ref が安全（先頭 `-` 不可）かつ有効なコミットを指す場合のみフル 40 桁 SHA を返す。"""
    if not ref or ref.startswith("-"):
        return None
    res = _git(repo_root, ["rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}"])
    if res.returncode != 0:
        return None
    sha = res.stdout.decode("utf-8", errors="replace").strip()
    if len(sha) != 40 or any(c not in "0123456789abcdefABCDEF" for c in sha):
        return None
    return sha


def _git_diff_names(
    repo_root: Path,
    rev_a: str,
    rev_b: str | None = None,
    *,
    cached: bool = False,
) -> list[str] | None:
    # リネーム検出を有効にすると「コードファイル → docs/ への移動」で
    # 削除側が消え、文書専用変更と誤認するため --no-renames を必ず指定する
    args = ["diff", "--no-renames", "-z", "--name-only"]
    if cached:
        args.append("--cached")
    args.append(rev_a)
    if rev_b is not None:
        args.append(rev_b)
    res = _git(repo_root, args)
    if res.returncode != 0:
        return None
    raw = res.stdout.decode("utf-8", errors="surrogateescape")
    return [p for p in raw.split("\0") if p]


def detect_changed_files(
    *,
    event: str,
    base: str | None = None,
    head: str | None = None,
    before: str | None = None,
    after: str | None = None,
    repo_root: Path = ROOT,
) -> list[str] | None:
    """GitHub イベント情報から変更ファイル一覧を返す。

    第 1 層（`pull_request`）のみ変更差分を抽出し、第 2 層（`push` / `merge_group` /
    `workflow_dispatch` / 未知イベント）および差分取得不能時は `None` を返して
    フルスイートへフォールバックさせる。
    """
    del before, after  # 第 2 層イベントは常にフルスイート強制のため未使用
    if event != "pull_request":
        return None

    base_sha = _resolve_commit_ref(repo_root, base)
    head_sha = _resolve_commit_ref(repo_root, head)
    if not base_sha or not head_sha:
        return None
    mb = _git(repo_root, ["merge-base", base_sha, head_sha])
    if mb.returncode != 0:
        return None
    merge_base_sha = mb.stdout.decode("utf-8").strip()
    if not merge_base_sha:
        return None
    return _git_diff_names(repo_root, merge_base_sha, head_sha)


def detect_local_changed_files(
    base_ref: str,
    *,
    repo_root: Path = ROOT,
) -> tuple[list[str] | None, str, bool]:
    """ローカル基準 ref と作業ツリー全体（コミット済み・ステージ済み・未ステージ・未追跡）の差分を収集する。

    Returns:
        (changed_files_or_none, head_sha_40_or_unknown, is_dirty)
    """
    head_sha = _resolve_commit_ref(repo_root, "HEAD") or "unknown"

    status_res = _git(repo_root, ["status", "--porcelain", "-z"])
    is_dirty = status_res.returncode == 0 and bool(status_res.stdout)

    base_sha = _resolve_commit_ref(repo_root, base_ref)
    if not base_sha or head_sha == "unknown":
        return None, head_sha, is_dirty

    mb = _git(repo_root, ["merge-base", base_sha, head_sha])
    if mb.returncode != 0:
        return None, head_sha, is_dirty
    merge_base_sha = mb.stdout.decode("utf-8").strip()
    if not merge_base_sha:
        return None, head_sha, is_dirty

    tracked_diff = _git_diff_names(repo_root, merge_base_sha)
    if tracked_diff is None:
        return None, head_sha, is_dirty

    staged_diff = _git_diff_names(repo_root, merge_base_sha, cached=True)
    if staged_diff is None:
        return None, head_sha, is_dirty

    untracked_res = _git(repo_root, ["ls-files", "--others", "--exclude-standard", "-z"])
    if untracked_res.returncode != 0:
        return None, head_sha, is_dirty
    untracked_raw = untracked_res.stdout.decode("utf-8", errors="surrogateescape")
    untracked = [p for p in untracked_raw.split("\0") if p]

    combined = sorted(
        {
            normalize_path(p)
            for p in [*tracked_diff, *staged_diff, *untracked]
            if normalize_path(p)
        }
    )
    return combined, head_sha, is_dirty


def _resolve_tool(tool: str, platform: str) -> str:
    if platform == "win32":
        # PATHEXT に .PS1 が含まれる環境で pnpm.ps1 が解決されると CreateProcessW が
        # [WinError 193] で失敗するため、実行可能バイナリ / cmd / bat シムを優先解決する
        if "." not in Path(tool).name:
            for ext in (".exe", ".cmd", ".bat"):
                resolved = shutil.which(f"{tool}{ext}")
                if resolved:
                    return resolved
        resolved = shutil.which(tool)
        if resolved:
            return resolved
    return tool


def build_local_verification_plan(
    flags: dict[str, bool],
    *,
    platform: str = sys.platform,
    repo_root: Path = ROOT,
    python_exe: str = sys.executable,
) -> list[VerificationStep]:
    """判定フラグと実行 OS からローカル検証ステップ一覧を組み立てる。"""
    py_env = {"PYTHONUTF8": "1", "PYTHONIOENCODING": "utf-8"}
    scripts_dir = repo_root / "scripts"
    py_scripts = (
        sorted(p.relative_to(repo_root).as_posix() for p in scripts_dir.glob("*.py"))
        if scripts_dir.is_dir()
        else []
    )
    py_compile_argv = (python_exe, "-m", "py_compile", *py_scripts) if py_scripts else (
        python_exe,
        "-m",
        "py_compile",
        "scripts/ci_changes.py",
    )

    steps: list[VerificationStep] = [
        VerificationStep(
            name="consistency:py_compile",
            display_command="python -m py_compile scripts/*.py",
            argv=py_compile_argv,
            env_overrides=py_env,
        ),
        VerificationStep(
            name="consistency:unittest",
            display_command='python -m unittest discover -s scripts -p "test_*.py" -v',
            argv=(python_exe, "-m", "unittest", "discover", "-s", "scripts", "-p", "test_*.py", "-v"),
            env_overrides=py_env,
        ),
        VerificationStep(
            name="consistency:check_consistency",
            display_command="python scripts/check_consistency.py",
            argv=(python_exe, "scripts/check_consistency.py"),
            env_overrides=py_env,
        ),
        VerificationStep(
            name="consistency:bump_version",
            display_command="python scripts/bump_version.py --check",
            argv=(python_exe, "scripts/bump_version.py", "--check"),
            env_overrides=py_env,
        ),
        VerificationStep(
            name="consistency:e2e_dev",
            display_command="python scripts/e2e_dev.py --dry-run",
            argv=(python_exe, "scripts/e2e_dev.py", "--dry-run"),
            env_overrides=py_env,
        ),
    ]

    if flags["run_frontend"]:
        pnpm = _resolve_tool("pnpm", platform)
        steps.extend(
            [
                VerificationStep(
                    name="frontend:check",
                    display_command="pnpm check",
                    argv=(pnpm, "check"),
                ),
                VerificationStep(
                    name="frontend:test",
                    display_command="pnpm test",
                    argv=(pnpm, "test"),
                ),
                VerificationStep(
                    name="frontend:build",
                    display_command="pnpm build",
                    argv=(pnpm, "build"),
                ),
            ]
        )

    cargo = _resolve_tool("cargo", platform)
    if flags["run_rustfmt"]:
        steps.append(
            VerificationStep(
                name="rustfmt:check",
                display_command="cargo fmt --all --check",
                argv=(cargo, "fmt", "--all", "--check"),
            )
        )

    if platform == "win32":
        cc_env = {"CARGO_ENCODED_RUSTFLAGS": COMMON_CONTROLS_ENCODED_RUSTFLAGS}
        win_tauri = flags["run_windows_tauri"]
        win_gpui = flags["run_windows_gpui"]

        if win_tauri and win_gpui:
            steps.extend(
                [
                    VerificationStep(
                        name="windows:clippy-workspace",
                        display_command="cargo clippy --workspace --all-targets --locked -- -D warnings",
                        argv=(cargo, "clippy", "--workspace", "--all-targets", "--locked", "--", "-D", "warnings"),
                    ),
                    VerificationStep(
                        name="windows:test-tauri-core-lib",
                        display_command="(Common Controls v6) cargo test --workspace --exclude ytb-gpui --locked --lib",
                        argv=(cargo, "test", "--workspace", "--exclude", "ytb-gpui", "--locked", "--lib"),
                        env_overrides=cc_env,
                    ),
                    VerificationStep(
                        name="windows:test-gpui-lib",
                        display_command="cargo test --locked -p ytb-gpui --lib",
                        argv=(cargo, "test", "--locked", "-p", "ytb-gpui", "--lib"),
                    ),
                    VerificationStep(
                        name="windows:test-tauri-bin",
                        display_command="cargo test --locked -p yt-browser --bin yt-browser",
                        argv=(cargo, "test", "--locked", "-p", "yt-browser", "--bin", "yt-browser"),
                    ),
                    VerificationStep(
                        name="windows:test-gpui-bin",
                        display_command="cargo test --locked -p ytb-gpui --bin yt-browser-gpui",
                        argv=(cargo, "test", "--locked", "-p", "ytb-gpui", "--bin", "yt-browser-gpui"),
                    ),
                    VerificationStep(
                        name="windows:test-workspace-doc",
                        display_command="cargo test --workspace --locked --doc",
                        argv=(cargo, "test", "--workspace", "--locked", "--doc"),
                    ),
                ]
            )
        elif win_tauri:
            steps.extend(
                [
                    VerificationStep(
                        name="windows:clippy-tauri",
                        display_command="cargo clippy -p yt-browser --all-targets --locked -- -D warnings",
                        argv=(cargo, "clippy", "-p", "yt-browser", "--all-targets", "--locked", "--", "-D", "warnings"),
                    ),
                    VerificationStep(
                        name="windows:test-tauri-lib",
                        display_command="(Common Controls v6) cargo test --locked -p yt-browser --lib",
                        argv=(cargo, "test", "--locked", "-p", "yt-browser", "--lib"),
                        env_overrides=cc_env,
                    ),
                    VerificationStep(
                        name="windows:test-tauri-bin",
                        display_command="cargo test --locked -p yt-browser --bin yt-browser",
                        argv=(cargo, "test", "--locked", "-p", "yt-browser", "--bin", "yt-browser"),
                    ),
                    VerificationStep(
                        name="windows:test-tauri-doc",
                        display_command="cargo test --locked -p yt-browser --doc",
                        argv=(cargo, "test", "--locked", "-p", "yt-browser", "--doc"),
                    ),
                ]
            )
        elif win_gpui:
            steps.extend(
                [
                    VerificationStep(
                        name="windows:clippy-gpui",
                        display_command="cargo clippy -p ytb-gpui --all-targets --locked -- -D warnings",
                        argv=(cargo, "clippy", "-p", "ytb-gpui", "--all-targets", "--locked", "--", "-D", "warnings"),
                    ),
                    VerificationStep(
                        name="windows:test-gpui-lib",
                        display_command="cargo test --locked -p ytb-gpui --lib",
                        argv=(cargo, "test", "--locked", "-p", "ytb-gpui", "--lib"),
                    ),
                    VerificationStep(
                        name="windows:test-gpui-bin",
                        display_command="cargo test --locked -p ytb-gpui --bin yt-browser-gpui",
                        argv=(cargo, "test", "--locked", "-p", "ytb-gpui", "--bin", "yt-browser-gpui"),
                    ),
                    VerificationStep(
                        name="windows:test-gpui-doc",
                        display_command="cargo test --locked -p ytb-gpui --doc",
                        argv=(cargo, "test", "--locked", "-p", "ytb-gpui", "--doc"),
                    ),
                ]
            )

        if flags["run_windows_signing"]:
            ps_exe = _resolve_tool("powershell.exe", platform)
            steps.append(
                VerificationStep(
                    name="windows:signing-scripts",
                    display_command=r"powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts\test_windows_signing_ci.ps1",
                    argv=(
                        ps_exe,
                        "-NoProfile",
                        "-NonInteractive",
                        "-ExecutionPolicy",
                        "Bypass",
                        "-File",
                        r"scripts\test_windows_signing_ci.ps1",
                    ),
                )
            )
    else:
        if flags["run_rust"]:
            steps.extend(
                [
                    VerificationStep(
                        name="rust:clippy",
                        display_command="cargo clippy --workspace --exclude ytb-gpui --all-targets --locked -- -D warnings",
                        argv=(
                            cargo,
                            "clippy",
                            "--workspace",
                            "--exclude",
                            "ytb-gpui",
                            "--all-targets",
                            "--locked",
                            "--",
                            "-D",
                            "warnings",
                        ),
                    ),
                    VerificationStep(
                        name="rust:test",
                        display_command="cargo test --workspace --exclude ytb-gpui --locked",
                        argv=(cargo, "test", "--workspace", "--exclude", "ytb-gpui", "--locked"),
                    ),
                ]
            )
        if flags["run_windows_gpui"]:
            steps.append(
                VerificationStep(
                    name="windows:gpui",
                    display_command="cargo clippy/test -p ytb-gpui (Windows only)",
                    skip_reason="non-Windows",
                )
            )
        if flags["run_windows_signing"]:
            steps.append(
                VerificationStep(
                    name="windows:signing-scripts",
                    display_command=r"scripts\test_windows_signing_ci.ps1 (Windows only)",
                    skip_reason="non-Windows",
                )
            )

    return steps


def format_local_summary(
    *,
    base_ref: str,
    head_sha: str,
    is_dirty: bool,
    changed: list[str] | None,
    flags: dict[str, bool],
    results: Sequence[tuple[VerificationStep, str]],
    full: bool,
    executed: bool,
) -> str:
    """Markdown 貼り付け可能なローカル検証証跡サマリを整形する。"""
    short_sha = head_sha[:7] if head_sha != "unknown" else "unknown"
    changed_desc = (
        f"{len(changed)} files" if changed is not None else "unavailable (fail-safe full)"
    )
    flag_pairs = ", ".join(
        f"`{k}={'true' if flags[k] else 'false'}`" for k in ALL_FLAG_NAMES
    )
    lines = [
        "### Local Verification Summary",
        f"- `head_sha`: `{short_sha}` (`{head_sha}`)",
        f"- `base_ref`: `{base_ref}`",
        f"- `dirty`: `{'true' if is_dirty else 'false'}`",
        f"- `mode`: `{'run' if executed else 'plan'}` (`full={'true' if full else 'false'}`)",
        f"- `changed_files`: {changed_desc}",
        f"- `flags`: {flag_pairs}",
        "",
        "| Step | Command | Result |",
        "|------|---------|--------|",
    ]
    for step, status in results:
        cmd = step.display_command.replace("|", "\\|")
        lines.append(f"| `{step.name}` | `{cmd}` | `{status}` |")
    return "\n".join(lines)


def run_local_mode(
    *,
    base_ref: str | None,
    run_steps: bool,
    full: bool,
    repo_root: Path = ROOT,
    platform: str = sys.platform,
) -> int:
    """ローカル Inner-loop 検証モード（--plan / --run）を実行する。"""
    effective_base = base_ref or "<full>"
    if base_ref is not None:
        changed, head_sha, is_dirty = detect_local_changed_files(
            base_ref, repo_root=repo_root
        )
    else:
        head_res = _git(repo_root, ["rev-parse", "--verify", "HEAD"])
        head_sha = (
            head_res.stdout.decode("utf-8").strip()
            if head_res.returncode == 0
            else "unknown"
        )
        status_res = _git(repo_root, ["status", "--porcelain", "-z"])
        is_dirty = status_res.returncode == 0 and bool(status_res.stdout)
        changed = None

    flags = all_true_flags() if full else classify_paths(changed)
    plan = build_local_verification_plan(flags, platform=platform, repo_root=repo_root)

    results: list[tuple[VerificationStep, str]] = []
    exit_code = 0

    if not run_steps:
        for step in plan:
            status = f"SKIP ({step.skip_reason})" if step.skip_reason else "PLAN"
            results.append((step, status))
    else:
        aborted = False
        for step in plan:
            if step.skip_reason:
                results.append((step, f"SKIP ({step.skip_reason})"))
                continue
            if aborted:
                results.append((step, "SKIP (aborted)"))
                continue
            assert step.argv is not None
            print(f"==> [{step.name}] {step.display_command}", flush=True)
            env = os.environ.copy()
            env.update(step.env_overrides)
            try:
                completed = subprocess.run(list(step.argv), cwd=repo_root, env=env)
            except OSError as exc:
                print(f"ERROR [{step.name}]: {exc}", file=sys.stderr, flush=True)
                results.append((step, f"FAIL ({exc.__class__.__name__})"))
                exit_code = 127
                aborted = True
                continue
            if completed.returncode == 0:
                results.append((step, "PASS"))
            else:
                results.append((step, f"FAIL (exit {completed.returncode})"))
                exit_code = completed.returncode
                aborted = True

    print(
        format_local_summary(
            base_ref=effective_base,
            head_sha=head_sha,
            is_dirty=is_dirty,
            changed=changed,
            flags=flags,
            results=results,
            full=full,
            executed=run_steps,
        )
    )
    return exit_code


def write_github_outputs(flags: dict[str, bool], output_path: Path) -> None:
    """GitHub Actions の $GITHUB_OUTPUT へ lowercase boolean 文字列を書き出す。"""
    lines = [f"{k}={'true' if v else 'false'}\n" for k, v in flags.items()]
    with output_path.open("a", encoding="utf-8", newline="\n") as f:
        f.writelines(lines)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="CI の変更ファイル判定（二層制御）およびローカル差分検証"
    )
    parser.add_argument("--event", default=os.environ.get("GITHUB_EVENT_NAME", ""))
    parser.add_argument("--base", default=None)
    parser.add_argument("--head", default=None)
    parser.add_argument("--before", default=None)
    parser.add_argument("--after", default=None)
    parser.add_argument(
        "--github-output",
        default=os.environ.get("GITHUB_OUTPUT"),
        help="出力先の GITHUB_OUTPUT ファイルパス",
    )
    parser.add_argument(
        "--local-base",
        default=None,
        help="ローカル差分検証の基準 ref（例: origin/gpui）",
    )
    parser.add_argument(
        "--plan",
        action="store_true",
        help="ローカル検証モードで実行計画のみ出力する（既定動作）",
    )
    parser.add_argument(
        "--run",
        action="store_true",
        help="ローカル検証モードで計画したコマンド列を順次実行する",
    )
    parser.add_argument(
        "--full",
        action="store_true",
        help="ローカル検証モードで変更差分にかかわらずフルスイートを対象にする",
    )
    args = parser.parse_args(list(argv) if argv is not None else None)

    if args.plan and args.run:
        parser.error("--plan と --run は同時に指定できません")

    local_mode = args.local_base is not None or args.plan or args.run or args.full
    if local_mode:
        if args.local_base is None and not args.full:
            parser.error("--plan / --run には --local-base または --full が必要です")
        return run_local_mode(
            base_ref=args.local_base,
            run_steps=args.run,
            full=args.full,
        )

    changed = detect_changed_files(
        event=args.event,
        base=args.base,
        head=args.head,
        before=args.before,
        after=args.after,
    )
    flags = classify_paths(changed)

    if changed is None:
        if args.event and args.event != "pull_request":
            print(f"changed files: <full-suite gate for event={args.event}>")
        else:
            print("changed files: <unavailable -> fail-safe run all>")
    else:
        print(f"changed files ({len(changed)}):")
        for p in changed[:50]:
            print(f"  - {normalize_path(p)}")
        if len(changed) > 50:
            print(f"  ... (+{len(changed) - 50} more)")

    for k, v in flags.items():
        print(f"{k}={'true' if v else 'false'}")

    if args.github_output:
        write_github_outputs(flags, Path(args.github_output))

    return 0


if __name__ == "__main__":
    sys.exit(main())
