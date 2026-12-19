"""C-03 (ci-gate) / C-04 (extension-constants): CI 集約ジョブと拡張・識別子定数の一致検査。"""

from __future__ import annotations

import base64
import hashlib
import json
import re
import sys
from pathlib import Path

_SCRIPTS_DIR = Path(__file__).resolve().parent.parent
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))

import ci_changes  # noqa: E402

from .model import (
    EXTENSION_DIR,
    Findings,
    OK,
    ROOT,
    SRC_YTB_CORE,
    SRC_YTB_GPUI,
    USER_GUIDE_MD,
    WORKFLOWS_DIR,
    read_text,
)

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
    gate_lines: list[str] = []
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
            gate_lines.append(line)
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

            gate_body = "\n".join(gate_lines)
            if not re.search(
                r"EVENT_NAME:\s*\$\{\{\s*github\.event_name\s*\}\}", gate_body
            ):
                f.error(
                    f"`{GATE_JOB_ID}` に `EVENT_NAME: ${{{{ github.event_name }}}}` の受け渡しが無い"
                )
            if not re.search(
                r"""flag\s+not\s+in\s*\(\s*['"]true['"]\s*,\s*['"]false['"]\s*\)""",
                gate_body,
            ):
                f.error(
                    f"`{GATE_JOB_ID}` に `changes.outputs.<flag>` の不正値フェイルクローズ（`flag not in (\"true\", \"false\")`）が無い"
                )
            if not re.search(
                r"""event_name\s*!=\s*['"]pull_request['"]\s+and\s+flag\s*!=\s*['"]true['"]""",
                gate_body,
            ):
                f.error(
                    f"`{GATE_JOB_ID}` に非 `pull_request` イベント時の全フラグ `'true'` 強制検証が無い"
                )

    if f.worst() == OK:
        f.ok(
            f"{len(job_ids) - 1} 件のジョブが `{GATE_JOB_ID}`（if: always()）の "
            "needs および conditional に網羅されている"
        )
    return f



# ---------------------------------------------------------------------------
# C-04 (extension-constants): 拡張・識別子定数の一致
# ---------------------------------------------------------------------------


def derive_extension_id(pubkey_b64: str) -> str:
    """Chrome 拡張 manifest.json の Base64 公開鍵 `key` から 32 文字の拡張 ID を導出する。"""
    digest = hashlib.sha256(base64.b64decode(pubkey_b64)).digest()[:16]
    return "".join(chr(ord("a") + (b >> 4)) + chr(ord("a") + (b & 0xF)) for b in digest)


def check_extension_constants(
    manifest_path: Path | None = None,
    native_host_path: Path | None = None,
    managed_mod_path: Path | None = None,
    paths_rs_path: Path | None = None,
) -> Findings:
    f = Findings([])
    managed_file = managed_mod_path or (SRC_YTB_CORE / "deps" / "managed" / "mod.rs")
    managed_rs = read_text(managed_file)
    m_id = re.search(
        r'\bpub\s+const\s+APP_IDENTIFIER\s*:\s*&str\s*=\s*"([^"]+)"', managed_rs
    )
    if not m_id:
        f.error("crates/ytb-core/src/deps/managed/mod.rs の APP_IDENTIFIER を読めない")
        return f
    identifier = m_id.group(1)

    gpui_paths_file = paths_rs_path or (SRC_YTB_GPUI / "platform" / "paths.rs")
    gpui_paths_rs = read_text(gpui_paths_file)
    if re.search(r'\bconst\s+APP_IDENTIFIER\s*:\s*&str\s*=', gpui_paths_rs):
        f.error(
            "crates/ytb-gpui/src/platform/paths.rs に APP_IDENTIFIER の重複定義がある"
            "（ytb_core::deps::managed::APP_IDENTIFIER を pub use すること）"
        )
    elif not re.search(
        r'\bpub\s+use\s+ytb_core::deps::managed::APP_IDENTIFIER\b',
        gpui_paths_rs,
    ):
        f.error(
            "crates/ytb-gpui/src/platform/paths.rs に "
            "`pub use ytb_core::deps::managed::APP_IDENTIFIER;` が無い"
        )
    host_name_expected = identifier.replace("-", "_")

    nh_file = native_host_path or (SRC_YTB_CORE / "native_host.rs")
    mf_file = manifest_path or (EXTENSION_DIR / "manifest.json")
    native_host = read_text(nh_file)
    background = read_text(EXTENSION_DIR / "background.js")
    core_deep_link = read_text(SRC_YTB_CORE / "deep_link.rs")
    gpui_deep_link = read_text(SRC_YTB_GPUI / "platform" / "deep_link.rs")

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

    m_scheme = re.search(r'URL_SCHEME\s*:\s*&str\s*=\s*"([^"]+)"', gpui_deep_link)
    if not m_scheme:
        f.error("crates/ytb-gpui/src/platform/deep_link.rs の URL_SCHEME を読めない")
    else:
        scheme = m_scheme.group(1)
        if f"{scheme}://" not in background:
            f.error(f"スキーム `{scheme}://` が background.js に無い")
        if f"{scheme}:" not in core_deep_link:
            f.error(f"スキーム `{scheme}` が crates/ytb-core/src/deep_link.rs に無い")

    # バージョン全箇所の一致は bump_version.py の current_versions() を借用
    sys.path.insert(0, str(ROOT / "scripts"))
    try:
        from bump_version import current_versions

        versions = current_versions()
        distinct = {v for v in versions.values()}
        if len(distinct) != 1 or None in distinct:
            f.error(f"バージョンが全箇所で不一致: {versions}")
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

