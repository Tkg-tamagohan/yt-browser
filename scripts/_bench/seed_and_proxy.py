"""テスト DB シード・バイナリ解決・バックエンド環境構築・ローカル通信量計測プロキシ。"""

from __future__ import annotations

import os
import select
import shutil
import socket
import socketserver
import sqlite3
import threading
import urllib.request
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

SCRIPTS_DIR = Path(__file__).resolve().parent.parent
ROOT = SCRIPTS_DIR.parent


QUALITY_PRESET_FORMATS: dict[str, str] = {
    "720p": "bv*[height<=720]+ba/b[height<=720]",
    "1080": "bv*[height<=1080]+ba/b[height<=1080]",
    "1080p": "bv*[height<=1080]+ba/b[height<=1080]",
    "1080p60": "bv*[height<=1080][fps>30]+ba/bv*[height<=1080]+ba/b[height<=1080]",
    "av1": "bv*[vcodec^=av01][height<=1080]+ba/bv*[vcodec^=vp9][height<=1080]+ba/b[height<=1080]",
    "1440p": "bv*[height<=1440]+ba/b[height<=1440]",
    "2160p": "bv*[height<=2160]+ba/b[height<=2160]",
    "4k": "bv*[height<=2160]+ba/b[height<=2160]",
    "best": "bv*+ba/b",
}


def seed_player_settings_db(
    db_path: Path,
    backend: str,
    hwdec: str | None = None,
    quality_preset: str | None = None,
) -> None:
    """移行済み分離 DB の `settings` テーブルへバックエンド・デコード・画質設定を書き込む。"""
    if backend not in ("mpv", "ytb-player"):
        raise ValueError(f"不正な player.backend 指定: {backend}")
    conn = sqlite3.connect(str(db_path))
    try:
        cur = conn.cursor()
        cur.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('setup.deps_shown', '1')"
        )
        cur.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('player.backend', ?)",
            (backend,),
        )
        if hwdec and hwdec.strip():
            cur.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES ('mpv.hwdec', ?)",
                (hwdec.strip(),),
            )
        if quality_preset and quality_preset.strip():
            qp = quality_preset.strip()
            cur.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES ('quality.preset', ?)",
                (qp,),
            )
            qfmt = QUALITY_PRESET_FORMATS.get(qp.lower(), qp)
            cur.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES ('quality.format', ?)",
                (qfmt,),
            )
        conn.commit()
        try:
            cur.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        except sqlite3.OperationalError:
            pass
    finally:
        conn.close()


def resolve_ytb_player_binary(
    override: str | None = None,
    app_binary: Path | None = None,
    repo_root: Path = ROOT,
    env: dict[str, str] | None = None,
) -> Path | None:
    """`ytb-player` 実行ファイルを明示指定 → 環境変数 → release → 同階層 → PATH 順で解決する。"""
    exe = "ytb-player.exe" if os.name == "nt" else "ytb-player"
    if override:
        p = Path(override)
        return p if p.exists() else None
    env_map = os.environ if env is None else env
    env_val = (env_map.get("YTB_PLAYER_PATH") or "").strip()
    if env_val:
        p = Path(env_val)
        if p.exists():
            return p
    rel = repo_root / "target" / "release" / exe
    if rel.exists():
        return rel
    if app_binary is not None:
        sibling = app_binary.parent / exe
        if sibling.exists():
            return sibling
    found = shutil.which("ytb-player")
    return Path(found) if found else None


def resolve_ffmpeg_bin_dir(
    override: str | None = None,
    repo_root: Path = ROOT,
) -> Path | None:
    """`ytb-player` 用の FFmpeg 共有 DLL 配置ディレクトリ（`bin/`）を解決する。"""
    if override:
        p = Path(override)
        return p if p.is_dir() else None
    host = "windows" if os.name == "nt" else "linux"
    candidate = repo_root / ".ffmpeg-cache" / host / "ffmpeg" / "bin"
    return candidate if candidate.is_dir() else None


def check_backend_available(
    backend: str,
    ytb_player_path: Path | None = None,
) -> tuple[bool, str | None]:
    """指定バックエンドのワーカーバイナリ存在を検査する。"""
    if backend == "mpv":
        if shutil.which("mpv") is None:
            return False, "mpv が PATH に見つからない"
        return True, None
    if backend == "ytb-player":
        if ytb_player_path is None or not ytb_player_path.exists():
            return (
                False,
                "ytb-player 実行ファイルが見つからない（--ytb-player-path または cargo build --release -p ytb-player が必要）",
            )
        return True, None
    return False, f"未知のバックエンド指定: {backend}"


def build_backend_extra_env(
    backend: str,
    ytb_player_path: Path | None = None,
    ffmpeg_bin: Path | None = None,
    base_env: dict[str, str] | None = None,
) -> dict[str, str]:
    """指定バックエンドの起動に必要な子プロセス追加環境変数を組み立てる。"""
    if backend != "ytb-player":
        return {}
    env_map = os.environ if base_env is None else base_env
    extra: dict[str, str] = {}
    if ytb_player_path is not None:
        extra["YTB_PLAYER_PATH"] = str(ytb_player_path)
    if ffmpeg_bin is not None:
        sep = ";" if os.name == "nt" else ":"
        existing_path = env_map.get("PATH", "")
        bin_str = str(ffmpeg_bin)
        if bin_str not in existing_path.split(sep):
            extra["PATH"] = f"{bin_str}{sep}{existing_path}" if existing_path else bin_str
        if os.name != "nt":
            lib_dir = ffmpeg_bin.parent / "lib"
            if lib_dir.is_dir():
                existing_ld = env_map.get("LD_LIBRARY_PATH", "")
                lib_str = str(lib_dir)
                if lib_str not in existing_ld.split(sep):
                    extra["LD_LIBRARY_PATH"] = f"{lib_str}{sep}{existing_ld}" if existing_ld else lib_str
    return extra


def seed_channels_db(db_path: Path, channel_ids: list[str]) -> None:
    """M2 用に既存の移行済み `yt-browser.db` へ購読チャンネル群を投入する。"""
    conn = sqlite3.connect(str(db_path))
    try:
        cur = conn.cursor()
        cur.execute("DELETE FROM videos")
        cur.execute("DELETE FROM channels")
        cur.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('setup.deps_shown', '1')"
        )
        base_time = datetime(2026, 1, 1, 0, 0, 0, tzinfo=timezone.utc).isoformat()
        for idx, ch_id in enumerate(channel_ids):
            cur.execute(
                """
                INSERT INTO channels (
                    channel_id, title, thumbnail_url, subscribed_at,
                    last_polled_at, rss_etag, rss_last_modified
                ) VALUES (?, ?, NULL, ?, NULL, NULL, NULL)
                """,
                (ch_id, f"M2 Channel {idx + 1:02d}", base_time),
            )
        conn.commit()
    finally:
        conn.close()


def seed_feed_db(db_path: Path, count: int = 500, channel_count: int = 20) -> None:
    """既存の移行済み `yt-browser.db` へ固定の 500 件フィード行を投入する。

    `setup.deps_shown = 1` を設定してウィザードを抑止し、`ingested = 1`・
    `kind_state = 1`・`meta_checked = 1` で背景メタ解決を抑止する。
    """
    conn = sqlite3.connect(str(db_path))
    try:
        cur = conn.cursor()
        cur.execute("DELETE FROM videos")
        cur.execute("DELETE FROM channels")
        cur.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('setup.deps_shown', '1')"
        )
        base_time = datetime(2026, 1, 1, 0, 0, 0, tzinfo=timezone.utc)
        for ch_idx in range(channel_count):
            ch_id = f"UCBENCH{ch_idx:017d}"
            cur.execute(
                """
                INSERT INTO channels (channel_id, title, thumbnail_url, subscribed_at, last_polled_at)
                VALUES (?, ?, NULL, ?, ?)
                """,
                (
                    ch_id,
                    f"Benchmark Channel {ch_idx + 1:02d}",
                    base_time.isoformat(),
                    base_time.isoformat(),
                ),
            )
        for idx in range(count):
            ch_idx = idx % channel_count
            ch_id = f"UCBENCH{ch_idx:017d}"
            vid = f"BV{idx:09d}"
            pub = (base_time + timedelta(minutes=idx)).isoformat()
            cur.execute(
                """
                INSERT INTO videos (
                    video_id, channel_id, channel_title, title, thumbnail_url,
                    published_at, duration_sec, kind, is_read, first_seen_at,
                    ingested, kind_state, meta_checked
                ) VALUES (?, ?, ?, ?, ?, ?, ?, 'video', 0, ?, 1, 1, 1)
                """,
                (
                    vid,
                    ch_id,
                    f"Benchmark Channel {ch_idx + 1:02d}",
                    f"Benchmark Video #{idx + 1:03d} — Sample Title for 500-Row Render Measurement",
                    f"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='160' height='90'%3E%3Crect width='160' height='90' fill='%23334'/%3E%3C/svg%3E",
                    pub,
                    600 + (idx % 1200),
                    pub,
                ),
            )
        conn.commit()
    finally:
        conn.close()


class _WireStats:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self.rx_bytes = 0
        self.tx_bytes = 0
        self.connections = 0

    def add(self, rx: int = 0, tx: int = 0, conn: int = 0) -> None:
        with self._lock:
            self.rx_bytes += rx
            self.tx_bytes += tx
            self.connections += conn

    def reset(self) -> dict[str, int]:
        with self._lock:
            snap = {
                "rx_bytes": self.rx_bytes,
                "tx_bytes": self.tx_bytes,
                "connections": self.connections,
            }
            self.rx_bytes = 0
            self.tx_bytes = 0
            self.connections = 0
            return snap


class _ProxyServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(self, server_address: tuple[str, int], stats: _WireStats) -> None:
        self.stats = stats
        super().__init__(server_address, _ProxyHandler)


class _ProxyHandler(socketserver.BaseRequestHandler):
    def handle(self) -> None:
        server: _ProxyServer = self.server  # type: ignore[assignment]
        client: socket.socket = self.request
        client.settimeout(30.0)
        buf = bytearray()
        while b"\r\n\r\n" not in buf:
            try:
                chunk = client.recv(8192)
            except OSError:
                return
            if not chunk:
                return
            buf += chunk
            if len(buf) > 65536:
                return
        head, _, rest = bytes(buf).partition(b"\r\n\r\n")
        first_line = head.split(b"\r\n", 1)[0].decode("latin-1", errors="replace")
        parts = first_line.split()
        if len(parts) < 3:
            return
        method, target, _proto = parts[0], parts[1], parts[2]
        server.stats.add(conn=1)

        if method.upper() == "CONNECT":
            host, _, port_str = target.partition(":")
            port = int(port_str) if port_str.isdigit() else 443
            try:
                upstream = socket.create_connection((host, port), timeout=15.0)
            except OSError:
                try:
                    client.sendall(b"HTTP/1.1 502 Bad Gateway\r\n\r\n")
                except OSError:
                    pass
                return
            try:
                client.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                if rest:
                    server.stats.add(tx=len(rest))
                    upstream.sendall(rest)
                self._relay(client, upstream, server.stats)
            except OSError:
                return
            finally:
                upstream.close()
        else:
            parsed = urllib.request.urlparse(target)
            host = parsed.hostname
            port = parsed.port or 80
            if not host:
                return
            path = parsed.path or "/"
            if parsed.query:
                path += "?" + parsed.query
            lines = head.split(b"\r\n")
            lines[0] = f"{method} {path} HTTP/1.1".encode("ascii")
            rebuilt = b"\r\n".join(lines) + b"\r\n\r\n" + rest
            try:
                upstream = socket.create_connection((host, port), timeout=15.0)
            except OSError:
                try:
                    client.sendall(b"HTTP/1.1 502 Bad Gateway\r\n\r\n")
                except OSError:
                    pass
                return
            try:
                server.stats.add(tx=len(rebuilt))
                upstream.sendall(rebuilt)
                self._relay(client, upstream, server.stats)
            except OSError:
                return
            finally:
                upstream.close()

    @staticmethod
    def _relay(client: socket.socket, upstream: socket.socket, stats: _WireStats) -> None:
        # ブロッキングタイムアウトを維持したまま select で読み取りを多重化し、
        # 大容量応答時の sendall で BlockingIOError による途中切断を防ぐ。
        client.settimeout(15.0)
        upstream.settimeout(15.0)
        sockets = [client, upstream]
        while True:
            try:
                readable, _, exceptional = select.select(sockets, [], sockets, 15.0)
            except OSError:
                break
            if exceptional or not readable:
                break
            for s in readable:
                try:
                    data = s.recv(65536)
                except OSError:
                    return
                if not data:
                    return
                try:
                    if s is client:
                        stats.add(tx=len(data))
                        upstream.sendall(data)
                    else:
                        # upstream から受信完了したバイト数をクライアント送出前に加算し、
                        # クライアントの read 完了を happens-before 境界として rx_bytes 欠落を防ぐ。
                        stats.add(rx=len(data))
                        client.sendall(data)
                except OSError:
                    return


class WireCountingProxy:
    """バックグラウンドスレッドで動くローカル Wire バイト計測プロキシ。"""

    def __init__(self) -> None:
        self.stats = _WireStats()
        self._server = _ProxyServer(("127.0.0.1", 0), self.stats)
        self.port: int = self._server.server_address[1]
        self.url: str = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    def __enter__(self) -> "WireCountingProxy":
        self._thread.start()
        return self

    def __exit__(self, *_exc: Any) -> None:
        self._server.shutdown()
        self._server.server_close()


def release_binary_path(override: str | None = None, target: str = "gpui") -> Path:
    del target
    if override:
        return Path(override).resolve()
    name = "yt-browser.exe" if os.name == "nt" else "yt-browser"
    return ROOT / "target" / "release" / name
