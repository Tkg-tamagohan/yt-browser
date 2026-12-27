#!/usr/bin/env python3
"""CI の変更ファイル判定（二層制御・クレート依存別スコープ）およびローカル差分検証を行う。

GitHub Ruleset の必須ステータスチェック（名前 `CI` / ジョブ `ci-status`）は
ワークフロー自体が起動して `ci-status` が完了しないと永久 Pending になるため、
`on:` の `paths-ignore` ではなく本スクリプトによるジョブ単位スキップを使う。

二層制御の原則:
- 第 1 層（`pull_request` イベント）: 変更ファイル群とクレート逆依存関係に基づき、
  必要なジョブおよび Windows 内検証スコープのみを有効化する。
- 第 2 層（`push` / `merge_group` / `workflow_dispatch` / 未知イベント / 差分取得不能 / 空リスト）:
  フェイルセーフおよび統合ゲートとして全 6 フラグを `true`（フルスイート）へ強制フォールバックする。

ローカル Inner-loop 検証モード:
  python3 scripts/ci_changes.py --local-base origin/main --plan
  python3 scripts/ci_changes.py --local-base origin/main --run
  python3 scripts/ci_changes.py --local-base origin/main --full --plan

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

try:
    import download_ffmpeg
except ImportError:
    from scripts import download_ffmpeg

ROOT = Path(__file__).resolve().parent.parent
ZERO_SHA = "0" * 40

ALL_FLAG_NAMES = (
    "run_rustfmt",
    "run_rust",
    "run_windows",
    "run_windows_gpui",
    "run_windows_signing",
    "run_player",
)

PLAYER_INTEGRATION_TESTS = (
    "it_decode_playback",
    "it_ipc_cli",
    "it_render_hdr_gpu",
    "manual_real_youtube",
)
PLAYER_INTEGRATION_TEST_SET = frozenset(PLAYER_INTEGRATION_TESTS)

# 下位共有層・上位統合層の変更は影響範囲が全体に及ぶため全結合テストを実行する
PLAYER_FULL_MODULES = frozenset(
    {"model", "protocol", "ringbuf", "error", "sync", "session", "lib", "main"}
)

# 個別ドメインモジュール変更時の対象結合テスト写像
PLAYER_DOMAIN_TESTS: dict[str, tuple[str, ...]] = {
    "cli": ("it_ipc_cli",),
    "ipc": ("it_ipc_cli",),
    "audio": ("it_decode_playback", "it_ipc_cli"),
    "clock": ("it_decode_playback", "it_ipc_cli"),
    "demux": ("it_decode_playback", "it_render_hdr_gpu"),
    "decode": ("it_decode_playback",),
    "ffmpeg": ("it_decode_playback", "it_render_hdr_gpu"),
    "overlay": ("it_decode_playback", "it_ipc_cli", "it_render_hdr_gpu"),
    "render": ("it_decode_playback", "it_render_hdr_gpu"),
    "hdr": ("it_render_hdr_gpu",),
    "subtitle": ("it_ipc_cli",),
    "window": ("it_decode_playback", "it_ipc_cli", "it_render_hdr_gpu"),
    "ytdl": ("it_decode_playback", "it_ipc_cli", "manual_real_youtube"),
}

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

# build_and_sign_windows.ps1 が直接実行する Windows 署名・同梱文書生成 Python スクリプト。
# SC-11 により全パスの実在が検証される。
WINDOWS_SIGNING_PYTHON_SCRIPTS = frozenset(
    {
        "scripts/prepare_windows_licenses.py",
    }
)

RUST_COMMON_FILES = {
    "Cargo.toml",
    "Cargo.lock",
    "clippy.toml",
    "rust-toolchain",
    "rust-toolchain.toml",
}


@dataclass(frozen=True)
class VerificationStep:
    """ローカル検証 1 ステップの定義。"""

    name: str
    display_command: str
    argv: tuple[str, ...] | None = None
    env_overrides: dict[str, str] = field(default_factory=dict)
    skip_reason: str | None = None


def all_true_flags() -> dict[str, bool]:
    """全フラグ True（フルスイート / フェイルセーフ）を返す。"""
    return {name: True for name in ALL_FLAG_NAMES}


def all_false_flags() -> dict[str, bool]:
    """全フラグ False（consistency 常時実行のみ）を返す。"""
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


def _is_direct_file_in_dir(p: str, prefix: str, suffix: str) -> bool:
    if not p.startswith(prefix) or not p.endswith(suffix):
        return False
    rest = p[len(prefix) :]
    return bool(rest) and "/" not in rest


def _is_root_script_file(p: str, suffix: str) -> bool:
    return _is_direct_file_in_dir(p, "scripts/", suffix)


def _classify_single_path(p: str) -> dict[str, bool]:
    """正規化済み単一パスに対応する 6 フラグを返す（未知パスは全 True）。"""
    # 1. 非コード文書・開発メタ
    if is_doc_or_meta_path(p):
        return all_false_flags()

    # 2. CI 判定本体・ワークフロー（全フラグ True）
    if p == "scripts/ci_changes.py" or p.startswith(".github/"):
        return all_true_flags()

    # 2b. FFmpeg LGPL 取得・検査スクリプト（ytb-player の両 OS 検証および Windows Python 単体テストを起動）
    if p == "scripts/download_ffmpeg.py":
        flags = all_false_flags()
        flags["run_player"] = True
        flags["run_windows"] = True
        return flags

    # 2c. Windows 署名・同梱文書生成 Python スクリプト（build_and_sign_windows.ps1 が直接実行）
    if p in WINDOWS_SIGNING_PYTHON_SCRIPTS:
        flags = all_false_flags()
        flags["run_windows"] = True
        flags["run_windows_signing"] = True
        return flags

    # 3. 補助 Python スクリプト（ci_changes.py / download_ffmpeg.py / WINDOWS_SIGNING_PYTHON_SCRIPTS 除く）。
    # consistency 常時実行に加え、Windows 厳格警告 Python 単体テストを回すため run_windows のみ有効化する。
    if (
        _is_root_script_file(p, ".py")
        or _is_direct_file_in_dir(p, "scripts/_test_support/", ".py")
        or _is_direct_file_in_dir(p, "scripts/_consistency/", ".py")
        or _is_direct_file_in_dir(p, "scripts/_bench/", ".py")
    ):
        flags = all_false_flags()
        flags["run_windows"] = True
        return flags

    # 4. Chrome 拡張（consistency 常時実行の node --check / node --test / check_consistency で検証）
    if p.startswith("extension/"):
        return all_false_flags()

    # 5. Windows 署名 PowerShell スクリプト・NSIS インストーラ定義
    if _is_root_script_file(p, ".ps1") or p.startswith("installer/"):
        flags = all_false_flags()
        flags["run_windows"] = True
        flags["run_windows_signing"] = True
        return flags

    # 6. Rust ワークスペース共通基盤（ytb-core / ytb-gpui / ytb-player 全クレートへ波及）
    if p in RUST_COMMON_FILES or p.startswith(".cargo/"):
        flags = all_false_flags()
        flags["run_rustfmt"] = True
        flags["run_rust"] = True
        flags["run_windows"] = True
        flags["run_windows_gpui"] = True
        flags["run_player"] = True
        return flags

    # 6b. 共有コア ytb-core（ytb-gpui へ波及、独立ワーカー ytb-player には波及しない）
    if p.startswith("crates/ytb-core/"):
        flags = all_false_flags()
        flags["run_rustfmt"] = True
        flags["run_rust"] = True
        flags["run_windows"] = True
        flags["run_windows_gpui"] = True
        return flags

    # 7. GPUI 上位クレート単独
    if p.startswith("crates/ytb-gpui/"):
        flags = all_false_flags()
        flags["run_rustfmt"] = True
        flags["run_windows"] = True
        flags["run_windows_gpui"] = True
        return flags

    # 7b. メディアワーカー ytb-player 単独
    if p.startswith("crates/ytb-player/"):
        flags = all_false_flags()
        flags["run_rustfmt"] = True
        flags["run_player"] = True
        return flags

    # 8. 未知パスは安全側へ倒して全フラグ True
    return all_true_flags()


def select_player_integration_tests(
    paths: Sequence[str] | None,
) -> tuple[str, ...] | None:
    """変更ファイル群から ytb-player の対象結合テストを決定論的に選ぶ。

    Returns:
        - `None`: フル実行（`--all-targets`、統合ゲート・共有層/統合層・共通基盤変更・未知パス）
        - `()`: `run_player` 対象の変更なし
        - `tuple[str, ...]`: PR サブセット実行する結合テストターゲット名（昇順）
    """
    if not paths:
        return None

    normalized = [normalize_path(p) for p in paths if normalize_path(p)]
    if not normalized:
        return None

    selected: set[str] = set()
    for p in normalized:
        if (
            p == "scripts/ci_changes.py"
            or p == "scripts/download_ffmpeg.py"
            or p.startswith(".github/")
            or p in RUST_COMMON_FILES
            or p.startswith(".cargo/")
            or p == "crates/ytb-player/Cargo.toml"
        ):
            return None

        if not p.startswith("crates/ytb-player/"):
            # 未知パス（run_player=True に倒れる安全側対象）はフル実行へ倒す
            if _classify_single_path(p)["run_player"]:
                return None
            continue

        rel = p[len("crates/ytb-player/") :]
        if rel.startswith("src/") and rel.endswith(".rs"):
            mod_name = rel[len("src/") : -len(".rs")].split("/", 1)[0]
            if mod_name.endswith("_tests"):
                mod_name = mod_name[: -len("_tests")]
            if mod_name in PLAYER_FULL_MODULES:
                return None
            if mod_name in PLAYER_DOMAIN_TESTS:
                selected.update(PLAYER_DOMAIN_TESTS[mod_name])
                continue
            return None

        if rel.startswith("tests/") and rel.endswith(".rs"):
            stem = rel[len("tests/") : -len(".rs")]
            top_stem = stem.split("/", 1)[0]
            if top_stem in PLAYER_INTEGRATION_TEST_SET:
                selected.add(top_stem)
                continue
            return None

        return None

    return tuple(sorted(selected))


def build_player_test_args(targets: tuple[str, ...] | None) -> list[str]:
    """`cargo test -p ytb-player --locked` へ渡すターゲット引数一覧を組み立てる。"""
    if not targets:
        return ["--all-targets"]
    args = ["--lib"]
    for name in targets:
        args.extend(["--test", name])
    return args


def classify_paths(paths: Sequence[str] | None) -> dict[str, bool]:
    """変更ファイル一覧から各ジョブ・スコープの実行フラグ（6 種）を返す。

    `paths` が None（差分取得不能または統合ゲートイベント）または空列の場合は
    フェイルセーフとして全 6 フラグを True にする。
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
        merged["run_windows"] or merged["run_windows_gpui"] or merged["run_windows_signing"]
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


def resolve_default_local_base(repo_root: Path = ROOT) -> str | None:
    """特定開発ブランチ名をハードコードせず、既定のローカル比較基準 ref を動的解決する。"""
    sym = _git(repo_root, ["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"])
    if sym.returncode == 0:
        ref = sym.stdout.decode("utf-8", errors="replace").strip()
        if ref and _resolve_commit_ref(repo_root, ref):
            return ref
    for candidate in ("origin/main", "main"):
        if _resolve_commit_ref(repo_root, candidate):
            return candidate
    return None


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
        # PATHEXT に .PS1 が含まれる環境で .ps1 が解決されると CreateProcessW が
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


MIN_NODE_MAJOR = 24


def check_node_major_version(
    node_exe: str, min_major: int = MIN_NODE_MAJOR
) -> str | None:
    """Node.js のメジャーバージョンを確認し、不足・未検出時は案内文を返す。"""
    try:
        res = subprocess.run(
            [node_exe, "--version"],
            capture_output=True,
            text=True,
            timeout=10,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        return (
            f"NOTE: `{node_exe}` を確認できませんでした ({exc})。"
            f"CI（node-version: \"{min_major}\"）に合わせて Node.js {min_major}+ の導入を確認してください。"
        )
    raw_ver = (res.stdout or "").strip()
    if res.returncode != 0 or not raw_ver:
        return (
            f"NOTE: `{node_exe} --version` から版数を取得できませんでした。"
            f"CI に合わせて Node.js {min_major}+ の導入を確認してください。"
        )
    major_str = raw_ver.lstrip("vV").split(".", 1)[0]
    if not major_str.isdigit():
        return (
            f"NOTE: Node.js バージョン `{raw_ver}` を解釈できませんでした。"
            f"CI に合わせて Node.js {min_major}+ を推奨します。"
        )
    major = int(major_str)
    if major < min_major:
        return (
            f"NOTE: 検出された Node.js は {raw_ver} です。"
            f"CI は node-version: \"{min_major}\" を使用しているため、Node.js {min_major}+ への更新を推奨します。"
        )
    return None


def _build_player_ffmpeg_env(
    repo_root: Path,
    platform: str,
    base_env: dict[str, str] | None = None,
) -> dict[str, str]:
    """ytb-player のビルド・テスト向け FFmpeg 環境変数（FFMPEG_DIR / PATH / LD_LIBRARY_PATH）を組み立てる。"""
    is_win = platform == "win32"
    host = "windows" if is_win else "linux"
    sep = ";" if is_win else ":"
    current = os.environ if base_env is None else base_env
    ffmpeg_root, _ = download_ffmpeg.resolve_player_ffmpeg_dir(
        repo_root,
        host,
        base_env=current,
        reuse_env_ffmpeg_dir=True,
    )
    ffmpeg_root = ffmpeg_root.resolve()
    ffmpeg_bin = ffmpeg_root / "bin"
    existing_path = current.get("PATH", "")
    overrides: dict[str, str] = {
        "FFMPEG_DIR": str(ffmpeg_root),
        "PATH": f"{ffmpeg_bin}{sep}{existing_path}" if existing_path else str(ffmpeg_bin),
    }
    if not is_win:
        ffmpeg_lib = ffmpeg_root / "lib"
        existing_ld = current.get("LD_LIBRARY_PATH", "")
        overrides["LD_LIBRARY_PATH"] = (
            f"{ffmpeg_lib}{sep}{existing_ld}" if existing_ld else str(ffmpeg_lib)
        )
    return overrides


def build_local_verification_plan(
    flags: dict[str, bool],
    *,
    platform: str = sys.platform,
    repo_root: Path = ROOT,
    python_exe: str = sys.executable,
    player_targets: tuple[str, ...] | None = None,
) -> list[VerificationStep]:
    """判定フラグと実行 OS からローカル検証ステップ一覧を組み立てる。"""
    py_env = {"PYTHONUTF8": "1", "PYTHONIOENCODING": "utf-8"}
    scripts_dir = repo_root / "scripts"
    py_scripts = (
        sorted(p.relative_to(repo_root).as_posix() for p in scripts_dir.rglob("*.py"))
        if scripts_dir.is_dir()
        else []
    )
    py_compile_argv = (
        (python_exe, "-W", "error", "-m", "py_compile", *py_scripts)
        if py_scripts
        else (python_exe, "-W", "error", "-m", "py_compile", "scripts/ci_changes.py")
    )

    steps: list[VerificationStep] = [
        VerificationStep(
            name="consistency:py_compile",
            display_command='python -W error -m py_compile <scripts/**/*.py (rglob("*.py"))>',
            argv=py_compile_argv,
            env_overrides=py_env,
        ),
        VerificationStep(
            name="consistency:unittest",
            display_command='python -W error -m unittest discover -s scripts -p "test_*.py" -v',
            argv=(
                python_exe,
                "-W",
                "error",
                "-m",
                "unittest",
                "discover",
                "-s",
                "scripts",
                "-p",
                "test_*.py",
                "-v",
            ),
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
    ]

    ext_test = repo_root / "extension" / "shared.test.js"
    if ext_test.is_file():
        node = _resolve_tool("node", platform)
        steps.append(
            VerificationStep(
                name="consistency:extension-test",
                display_command="node --test extension/shared.test.js",
                argv=(node, "--test", "extension/shared.test.js"),
            )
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
        if flags["run_windows_gpui"]:
            steps.extend(
                [
                    VerificationStep(
                        name="windows:clippy-default",
                        display_command="cargo clippy -p ytb-core -p ytb-gpui --all-targets --locked -- -D warnings",
                        argv=(
                            cargo,
                            "clippy",
                            "-p",
                            "ytb-core",
                            "-p",
                            "ytb-gpui",
                            "--all-targets",
                            "--locked",
                            "--",
                            "-D",
                            "warnings",
                        ),
                    ),
                    VerificationStep(
                        name="windows:test-default",
                        display_command="cargo test -p ytb-core -p ytb-gpui --locked",
                        argv=(cargo, "test", "-p", "ytb-core", "-p", "ytb-gpui", "--locked"),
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
                        display_command="cargo clippy -p ytb-core --all-targets --locked -- -D warnings",
                        argv=(
                            cargo,
                            "clippy",
                            "-p",
                            "ytb-core",
                            "--all-targets",
                            "--locked",
                            "--",
                            "-D",
                            "warnings",
                        ),
                    ),
                    VerificationStep(
                        name="rust:test",
                        display_command="cargo test -p ytb-core --locked",
                        argv=(cargo, "test", "-p", "ytb-core", "--locked"),
                    ),
                ]
            )
        if flags["run_windows_gpui"]:
            steps.append(
                VerificationStep(
                    name="windows:gpui",
                    display_command="cargo clippy/test -p ytb-core -p ytb-gpui (Windows only)",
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

    if flags.get("run_player"):
        player_args = build_player_test_args(player_targets)
        player_args_str = " ".join(player_args)
        player_env = _build_player_ffmpeg_env(repo_root, platform)
        steps.extend(
            [
                VerificationStep(
                    name="player:download-ffmpeg",
                    display_command="python scripts/download_ffmpeg.py --reuse-env-ffmpeg-dir",
                    argv=(python_exe, "scripts/download_ffmpeg.py", "--reuse-env-ffmpeg-dir"),
                    env_overrides=py_env,
                ),
                VerificationStep(
                    name="player:clippy",
                    display_command="cargo clippy -p ytb-player --locked --all-targets -- -D warnings",
                    argv=(
                        cargo,
                        "clippy",
                        "-p",
                        "ytb-player",
                        "--locked",
                        "--all-targets",
                        "--",
                        "-D",
                        "warnings",
                    ),
                    env_overrides=player_env,
                ),
                VerificationStep(
                    name="player:test",
                    display_command=f"cargo test -p ytb-player --locked {player_args_str}",
                    argv=(cargo, "test", "-p", "ytb-player", "--locked", *player_args),
                    env_overrides=player_env,
                ),
            ]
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
    player_targets = (
        None if full else select_player_integration_tests(changed)
    )
    plan = build_local_verification_plan(
        flags,
        platform=platform,
        repo_root=repo_root,
        player_targets=player_targets,
    )

    results: list[tuple[VerificationStep, str]] = []
    exit_code = 0

    if not run_steps:
        for step in plan:
            status = f"SKIP ({step.skip_reason})" if step.skip_reason else "PLAN"
            results.append((step, status))
    else:
        ext_step = next(
            (s for s in plan if s.name == "consistency:extension-test" and not s.skip_reason and s.argv),
            None,
        )
        if ext_step is not None and ext_step.argv:
            node_notice = check_node_major_version(ext_step.argv[0])
            if node_notice:
                print(node_notice, file=sys.stderr, flush=True)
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
        help="ローカル差分検証の基準 ref（例: origin/main）",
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
    parser.add_argument(
        "--player-test-args",
        action="store_true",
        help="ytb-player の cargo test 対象引数（1 行 1 引数）のみ出力して終了する",
    )
    args = parser.parse_args(list(argv) if argv is not None else None)

    if args.plan and args.run:
        parser.error("--plan と --run は同時に指定できません")

    if args.player_test_args:
        changed = detect_changed_files(
            event=args.event,
            base=args.base,
            head=args.head,
            before=args.before,
            after=args.after,
        )
        targets = select_player_integration_tests(changed)
        for token in build_player_test_args(targets):
            print(token)
        return 0

    local_mode = args.local_base is not None or args.plan or args.run or args.full
    if local_mode:
        effective_base = args.local_base
        if effective_base is None and not args.full:
            effective_base = resolve_default_local_base()
            if effective_base is None:
                parser.error("--plan / --run には --local-base または --full が必要です")
        return run_local_mode(
            base_ref=effective_base,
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
