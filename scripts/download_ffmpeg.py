#!/usr/bin/env python3
"""FFmpeg 9.1 系 LGPL shared ビルドを固定 URL と SHA-256 で取得して検査する。"""

from __future__ import annotations

import argparse
import calendar
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from pathlib import Path
from typing import Mapping, Sequence

ROOT = Path(__file__).resolve().parent.parent
TAG = "autobuild-2026-11-30-12-45"
DEFAULT_BASE_ROOT = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download"
BASE = f"{DEFAULT_BASE_ROOT}/{TAG}"
ALLOWED_GITHUB_REDIRECT_HOSTS = frozenset(
    {
        "github.com",
        "objects.githubusercontent.com",
        "release-assets.githubusercontent.com",
    }
)
MAX_DOWNLOAD_REDIRECTS = 10
MAX_DOWNLOAD_BYTES = 512 * 1024 * 1024
DOWNLOAD_CHUNK_BYTES = 1024 * 1024
AUTOBUILD_TAG_RE = re.compile(r"^autobuild-(\d{4})-(\d{2})-(\d{2})-(\d{2})-(\d{2})$")
ASSETS = {
    "windows": {
        "name": "ffmpeg-n9.1-7-gb19b76de55-win64-lgpl-shared-9.1.zip",
        "sha256": "6a8af335105d39a89a4314b03d913e5e2d37a54301ba3c88e9d4a02b04fdced7",
    },
    "linux": {
        "name": "ffmpeg-n9.1-7-gb19b76de55-linux64-lgpl-shared-9.1.tar.xz",
        "sha256": "aa4a7da5ba80ffa819dd4eed785a40a5b3e28b513d72e48670208ec8f2afbbfc",
    },
}


def validate_release_tag_retention(tag: str) -> None:
    """FFmpeg-Builds の 2 年保持ポリシー（月末最終ビルドのみ）に適合するタグか検証する。"""
    if tag == "latest":
        raise ValueError(
            "floating FFmpeg release tag 'latest' is not allowed; "
            "pin a month-end autobuild-YYYY-MM-DD-HH-MM tag (2-year retention)"
        )
    match = AUTOBUILD_TAG_RE.fullmatch(tag)
    if match is None:
        raise ValueError(
            f"FFmpeg release tag must match month-end autobuild-YYYY-MM-DD-HH-MM format: {tag!r}"
        )
    year, month, day, hour, minute = (int(group) for group in match.groups())
    if not 1 <= month <= 12:
        raise ValueError(f"invalid month in FFmpeg release tag: {tag!r}")
    if not (0 <= hour <= 23 and 0 <= minute <= 59):
        raise ValueError(f"invalid time in FFmpeg release tag: {tag!r}")
    last_day = calendar.monthrange(year, month)[1]
    if not 1 <= day <= last_day:
        raise ValueError(f"invalid day in FFmpeg release tag: {tag!r}")
    if day != last_day:
        raise ValueError(
            f"non-month-end FFmpeg autobuild tag is rejected (deleted after 14 days); "
            f"expected day {last_day:02d}, got {day:02d}: {tag!r}"
        )


def resolve_base_url(tag: str | None = None) -> str:
    """既定のリリース URL または YTB_FFMPEG_BASE_URL（https:// のみ）を正規化して返す。"""
    raw = os.environ.get("YTB_FFMPEG_BASE_URL", "").strip()
    if not raw:
        resolved_tag = TAG if tag is None else tag
        return f"{DEFAULT_BASE_ROOT}/{resolved_tag}"
    normalized = raw.rstrip("/")
    if _has_disallowed_url_chars(normalized):
        raise ValueError(
            "YTB_FFMPEG_BASE_URL must be an https:// URL without userinfo/params/query/fragment: "
            f"{_safe_url_for_log(raw)!r}"
        )
    try:
        parsed = urllib.parse.urlparse(normalized)
    except ValueError:
        raise ValueError(
            "YTB_FFMPEG_BASE_URL must be an https:// URL without userinfo/params/query/fragment: "
            f"{_safe_url_for_log(raw)!r}"
        ) from None
    if (
        parsed.scheme != "https"
        or not parsed.netloc
        or parsed.username is not None
        or parsed.password is not None
        or "?" in normalized
        or "#" in normalized
        or parsed.params
        or parsed.query
        or parsed.fragment
    ):
        raise ValueError(
            "YTB_FFMPEG_BASE_URL must be an https:// URL without userinfo/params/query/fragment: "
            f"{_safe_url_for_log(raw)!r}"
        )
    _allowed_endpoints_for_url(normalized)
    return normalized


def resolve_player_ffmpeg_dir(
    repo_root: Path,
    key: str,
    base_env: Mapping[str, str] | None = None,
    *,
    reuse_env_ffmpeg_dir: bool = True,
) -> tuple[Path, bool]:
    """FFmpeg 参照ディレクトリとローカル FFMPEG_DIR 再利用可否を単一の優先順位で返す。

    優先順位:
    1. `.ffmpeg-cache/<key>/ffmpeg/.ytb-ffmpeg-sha256` が固定 SHA-256 と一致する固定キャッシュ
    2. ローカル限定（GITHUB_ACTIONS != "true"）かつ実在する環境変数 FFMPEG_DIR
    3. 未整備時の固定キャッシュ予定先
    """
    target = repo_root / ".ffmpeg-cache" / key / "ffmpeg"
    marker = target / ".ytb-ffmpeg-sha256"
    if (
        marker.is_file()
        and marker.read_text(encoding="utf-8").strip() == ASSETS[key]["sha256"]
    ):
        return target, False
    current = os.environ if base_env is None else base_env
    env_ffmpeg_dir = current.get("FFMPEG_DIR", "").strip()
    if (
        reuse_env_ffmpeg_dir
        and current.get("GITHUB_ACTIONS") != "true"
        and env_ffmpeg_dir
        and Path(env_ffmpeg_dir).is_dir()
    ):
        return Path(env_ffmpeg_dir), True
    return target, False


def find_common_worktree_cache(
    repo_root: Path,
    key: str,
    expected_sha256: str,
) -> Path | None:
    """同一 git リポジトリの親 worktree にある SHA-256 一致キャッシュディレクトリを返す。"""
    try:
        result = subprocess.run(
            [
                "git",
                "-C",
                str(repo_root),
                "rev-parse",
                "--path-format=absolute",
                "--git-common-dir",
            ],
            check=False,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if result.returncode != 0:
        return None
    raw_common_dir = result.stdout.strip()
    if not raw_common_dir:
        return None
    common_root = Path(raw_common_dir).parent
    try:
        if common_root.resolve() == repo_root.resolve():
            return None
    except OSError:
        return None
    candidate = common_root / ".ffmpeg-cache" / key / "ffmpeg"
    marker = candidate / ".ytb-ffmpeg-sha256"
    try:
        if marker.is_file() and marker.read_text(encoding="utf-8").strip() == expected_sha256:
            return candidate
    except OSError:
        return None
    return None


def host_key() -> str:
    system = platform.system().lower()
    if system.startswith("windows"):
        return "windows"
    if system == "linux":
        return "linux"
    raise SystemExit(f"unsupported host: {platform.system()}")


def cache_key(key: str | None = None) -> str:
    """CI キャッシュ用の決定論的キー（OS + リリース識別子 + SHA-256）を返す。"""
    validate_release_tag_retention(TAG)
    resolved = key or host_key()
    if resolved not in ASSETS:
        raise ValueError(f"unsupported host key: {resolved}")
    return f"ffmpeg-{resolved}-{TAG}-{ASSETS[resolved]['sha256'][:16]}"


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for chunk in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _safe_url_for_log(url: str) -> str:
    """エラーメッセージ向けに userinfo・query・fragment・制御文字を除去した URL を返す。"""
    if not isinstance(url, str) or any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in url):
        return "<invalid-url>"
    try:
        parsed = urllib.parse.urlparse(url)
        host = (parsed.hostname or "").lower()
        port = parsed.port
    except ValueError:
        return "<invalid-url>"
    if not parsed.scheme or not host:
        return "<invalid-url>"
    host_display = f"[{host}]" if ":" in host else host
    default_port = 443 if parsed.scheme == "https" else 80 if parsed.scheme == "http" else None
    netloc = host_display if port is None or port == default_port else f"{host_display}:{port}"
    return urllib.parse.urlunsplit((parsed.scheme, netloc, parsed.path, "", ""))


def _has_disallowed_url_chars(value: str) -> bool:
    return any(ord(ch) < 0x20 or ord(ch) == 0x7F or ch.isspace() for ch in value)


def _raw_header_values(headers: object, name: str) -> list[object]:
    if headers is None:
        return []
    get_all = getattr(headers, "get_all", None)
    if callable(get_all):
        values = get_all(name)
        return list(values) if values else []
    items = getattr(headers, "items", None)
    if callable(items):
        target = name.lower()
        return [v for k, v in items() if isinstance(k, str) and k.lower() == target]
    return []


def _parse_https_endpoint(url: str) -> tuple[str, int]:
    if not isinstance(url, str) or _has_disallowed_url_chars(url):
        raise ValueError(f"invalid download URL: {_safe_url_for_log(url)!r}")
    try:
        parsed = urllib.parse.urlparse(url)
        host = (parsed.hostname or "").lower()
    except ValueError:
        raise ValueError(f"invalid download URL: {_safe_url_for_log(url)!r}") from None
    try:
        port = parsed.port
    except ValueError:
        raise ValueError(f"invalid port in download URL: {_safe_url_for_log(url)!r}") from None
    if (
        parsed.scheme != "https"
        or not host
        or parsed.username is not None
        or parsed.password is not None
    ):
        raise ValueError(
            f"download URL must be https:// without userinfo: {_safe_url_for_log(url)!r}"
        )
    effective_port = 443 if port is None else port
    if not 1 <= effective_port <= 65535:
        raise ValueError(f"invalid port in download URL: {_safe_url_for_log(url)!r}")
    return host, effective_port


def _allowed_endpoints_for_url(initial_url: str) -> frozenset[tuple[str, int]]:
    host, port = _parse_https_endpoint(initial_url)
    if host == "github.com":
        if port != 443:
            raise ValueError(
                f"GitHub download URL must use port 443: {_safe_url_for_log(initial_url)!r}"
            )
        return frozenset((allowed_host, 443) for allowed_host in ALLOWED_GITHUB_REDIRECT_HOSTS)
    return frozenset({(host, port)})


def _validate_target_url(url: str, allowed_endpoints: frozenset[tuple[str, int]]) -> None:
    try:
        host, port = _parse_https_endpoint(url)
    except ValueError as exc:
        raise urllib.error.URLError(
            f"disallowed redirect/final URL: {_safe_url_for_log(url)}"
        ) from exc
    if (host, port) not in allowed_endpoints:
        raise urllib.error.URLError(
            f"disallowed redirect/final endpoint {host!r}:{port}: {_safe_url_for_log(url)}"
        )


class _SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    def __init__(
        self,
        allowed_endpoints: frozenset[tuple[str, int]],
        max_redirects: int = MAX_DOWNLOAD_REDIRECTS,
    ) -> None:
        self._allowed_endpoints = allowed_endpoints
        self._max_redirects = max_redirects
        self._redirects = 0

    def redirect_request(self, req, fp, code, msg, headers, newurl):  # type: ignore[no-untyped-def]
        try:
            self._redirects += 1
            if self._redirects > self._max_redirects:
                raise urllib.error.URLError(
                    f"too many redirects (>{self._max_redirects}): {_safe_url_for_log(newurl)}"
                )
            # HTTPRedirectHandler.http_error_302 は redirect_request 呼び出し前に
            # \t/\r/\n 除去や空白・制御文字の %XX エンコードを行うため生ヘッダも検証する
            for hdr_name in ("location", "uri"):
                raw_values = _raw_header_values(headers, hdr_name)
                if len(raw_values) > 1:
                    raise urllib.error.URLError(
                        f"disallowed multiple {hdr_name} redirect headers"
                    )
                for raw_val in raw_values:
                    if not isinstance(raw_val, str) or _has_disallowed_url_chars(raw_val):
                        raise urllib.error.URLError(
                            f"disallowed redirect URL characters: {_safe_url_for_log(raw_val) if isinstance(raw_val, str) else '<invalid-url>'}"
                        )
            # urllib.parse.urljoin は CR/LF 等を黙って除去するため結合前に生文字列を検査する
            if not isinstance(newurl, str) or _has_disallowed_url_chars(newurl):
                raise urllib.error.URLError(
                    f"disallowed redirect URL characters: {_safe_url_for_log(newurl)}"
                )
            resolved = urllib.parse.urljoin(req.full_url, newurl)
            _validate_target_url(resolved, self._allowed_endpoints)
            return super().redirect_request(req, fp, code, msg, headers, resolved)
        except Exception:
            if fp is not None and hasattr(fp, "close"):
                try:
                    fp.close()
                except OSError:
                    pass
            raise


def download(url: str, target: Path, *, max_bytes: int = MAX_DOWNLOAD_BYTES) -> None:
    if max_bytes <= 0:
        raise ValueError(f"max_bytes must be positive: {max_bytes!r}")
    safe_url = _safe_url_for_log(url)
    allowed_endpoints = _allowed_endpoints_for_url(url)
    opener = urllib.request.build_opener(_SafeRedirectHandler(allowed_endpoints))
    try:
        with opener.open(url, timeout=120) as response:
            final_url = response.geturl() if hasattr(response, "geturl") else url
            if isinstance(final_url, str) and final_url:
                _validate_target_url(final_url, allowed_endpoints)
            headers = getattr(response, "headers", None)
            content_length = headers.get("Content-Length") if headers is not None else None
            if isinstance(content_length, str):
                raw_cl = content_length.strip()
                if raw_cl.startswith("-"):
                    raise RuntimeError(
                        f"FFmpeg download returned negative Content-Length ({raw_cl!r}): {safe_url}"
                    )
                if re.fullmatch(r"[0-9]+", raw_cl) and int(raw_cl) > max_bytes:
                    raise RuntimeError(
                        f"FFmpeg download exceeds maximum allowed size ({max_bytes} bytes): {safe_url}"
                    )
            total = 0
            try:
                with target.open("wb") as file:
                    while True:
                        chunk = response.read(DOWNLOAD_CHUNK_BYTES)
                        if not chunk:
                            break
                        total += len(chunk)
                        if total > max_bytes:
                            raise RuntimeError(
                                f"FFmpeg download exceeds maximum allowed size ({max_bytes} bytes): {safe_url}"
                            )
                        file.write(chunk)
            except Exception:
                target.unlink(missing_ok=True)
                raise
    except urllib.error.HTTPError as exc:
        status = exc.code
        exc.close()
        raise RuntimeError(
            f"FFmpeg download failed (HTTP {status}): {safe_url}. "
            "The pinned release asset may have expired or been removed. "
            "Verify the month-end retention tag, set https:// YTB_FFMPEG_BASE_URL for a mirror, "
            "or set FFMPEG_DIR to an existing LGPL shared FFmpeg directory for local verification."
        ) from exc
    except urllib.error.URLError as exc:
        raise RuntimeError(
            f"FFmpeg download failed ({exc.reason}): {safe_url}. "
            "Check network connectivity, set https:// YTB_FFMPEG_BASE_URL for a mirror, "
            "or set FFMPEG_DIR to an existing LGPL shared FFmpeg directory for local verification."
        ) from exc


def extract_archive(archive: Path, destination: Path) -> None:
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive) as zf:
            for member in zf.infolist():
                member_path = destination / member.filename
                if not member_path.resolve().is_relative_to(destination.resolve()):
                    raise RuntimeError(f"unsafe zip member: {member.filename}")
            zf.extractall(destination)
        return
    with tarfile.open(archive) as tf:
        tf.extractall(destination, filter="data")


def find_install_root(extract_dir: Path) -> Path:
    exe_name = "ffmpeg.exe" if host_key() == "windows" else "ffmpeg"
    for child in extract_dir.iterdir():
        if child.is_dir() and (child / "bin" / exe_name).exists():
            return child
    raise RuntimeError("extracted FFmpeg install root was not found")


def inspect_ffmpeg(install_root: Path) -> dict[str, object]:
    exe_name = "ffmpeg.exe" if host_key() == "windows" else "ffmpeg"
    binary = install_root / "bin" / exe_name
    env = os.environ.copy()
    if host_key() == "windows":
        env["PATH"] = str(install_root / "bin") + os.pathsep + env.get("PATH", "")
    else:
        env["LD_LIBRARY_PATH"] = str(install_root / "lib") + os.pathsep + env.get("LD_LIBRARY_PATH", "")
    result = subprocess.run(
        [str(binary), "-hide_banner", "-version"],
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
    )
    output = result.stdout + result.stderr
    configuration = next((line for line in output.splitlines() if line.startswith("configuration:")), "")
    if not configuration:
        raise RuntimeError("ffmpeg -version did not include a configuration line")
    if "--enable-gpl" in configuration:
        raise RuntimeError("GPL-enabled FFmpeg build is not allowed")
    if "--enable-nonfree" in configuration:
        raise RuntimeError("nonfree FFmpeg build is not allowed")
    if "--enable-shared" not in configuration:
        raise RuntimeError("FFmpeg build is not a shared-library build")
    if host_key() == "windows":
        dlls = sorted((install_root / "bin").glob("av*.dll")) + sorted((install_root / "bin").glob("sw*.dll"))
        if not dlls:
            raise RuntimeError("shared FFmpeg DLLs were not found")
    else:
        shared_libs = sorted((install_root / "lib").glob("libav*.so*")) + sorted((install_root / "lib").glob("libsw*.so*"))
        if not shared_libs:
            raise RuntimeError("shared FFmpeg libraries were not found")
    lgpl_version = "LGPLv3" if "--enable-version3" in configuration else "LGPLv2.1+"
    return {
        "lgpl_version": lgpl_version,
        "configuration": configuration.removeprefix("configuration:").strip(),
        "version_line": output.splitlines()[0] if output.splitlines() else "",
    }


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="FFmpeg 9.1 LGPL shared ビルドの取得・SHA-256 検証・configure 検査"
    )
    parser.add_argument(
        "--print-cache-key",
        action="store_true",
        help="CI キャッシュキーを標準出力へ表示して終了する",
    )
    parser.add_argument(
        "--host",
        choices=("windows", "linux"),
        default=None,
        help="--print-cache-key 時の対象ホスト明示指定",
    )
    parser.add_argument(
        "--reuse-env-ffmpeg-dir",
        action="store_true",
        help="ローカル限定で既存 FFMPEG_DIR を LGPL 検査のみ実施して再利用する（GITHUB_ACTIONS=true では無効）",
    )
    args = parser.parse_args(list(argv) if argv is not None else None)

    validate_release_tag_retention(TAG)
    if args.print_cache_key:
        print(cache_key(args.host))
        return 0

    key = host_key()
    asset = ASSETS[key]
    url = f"{resolve_base_url()}/{asset['name']}"
    target = ROOT / ".ffmpeg-cache" / key / "ffmpeg"
    marker = target / ".ytb-ffmpeg-sha256"
    resolved_root, use_env = resolve_player_ffmpeg_dir(
        ROOT,
        key,
        reuse_env_ffmpeg_dir=args.reuse_env_ffmpeg_dir,
    )
    if use_env:
        inspection = inspect_ffmpeg(resolved_root)
        print(
            f"[OK] FFmpeg {inspection['lgpl_version']} shared verified from FFMPEG_DIR "
            f"(manifest skipped): {resolved_root}"
        )
        return 0
    if marker.is_file() and marker.read_text(encoding="utf-8").strip() == asset["sha256"]:
        inspection = inspect_ffmpeg(target)
    else:
        shared_cache = find_common_worktree_cache(ROOT, key, asset["sha256"])
        if shared_cache is not None and shared_cache.resolve() != target.resolve():
            print(f"[INFO] reusing SHA-256 matched worktree cache: {shared_cache}")
            if target.exists():
                shutil.rmtree(target)
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copytree(shared_cache, target, symlinks=True)
            try:
                inspection = inspect_ffmpeg(target)
            except Exception:
                shutil.rmtree(target, ignore_errors=True)
                raise
            marker.write_text(asset["sha256"] + "\n", encoding="utf-8")
        else:
            with tempfile.TemporaryDirectory(prefix="ytb-ffmpeg-") as temp:
                temp_dir = Path(temp)
                archive = temp_dir / asset["name"]
                print(f"[INFO] downloading {_safe_url_for_log(url)}")
                download(url, archive)
                actual = sha256_file(archive)
                if actual != asset["sha256"]:
                    raise RuntimeError(f"SHA-256 mismatch: expected {asset['sha256']}, got {actual}")
                extract_dir = temp_dir / "extract"
                extract_dir.mkdir()
                extract_archive(archive, extract_dir)
                install_root = find_install_root(extract_dir)
                inspection = inspect_ffmpeg(install_root)
                if target.exists():
                    shutil.rmtree(target)
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.move(str(install_root), target)
                marker.write_text(asset["sha256"] + "\n", encoding="utf-8")
    manifest = {
        "ffmpeg_series": "9.1",
        "release_tag": TAG,
        "asset_url": _safe_url_for_log(url),
        "sha256": asset["sha256"],
        "install_root": str(target),
        **inspection,
    }
    manifest_path = target / "ytb-ffmpeg-manifest.json"
    manifest_path.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"[OK] FFmpeg {inspection['lgpl_version']} shared verified: {target}")
    print(f"[OK] sha256: {asset['sha256']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
