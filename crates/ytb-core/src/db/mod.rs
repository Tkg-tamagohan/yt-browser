//! SQLite 接続とバージョン管理されたマイグレーション（技術方針 K）。
//!
//! rusqlite は同期 API のため、書き込み接続 `conn: Mutex<Connection>` と
//! 純粋読み取り用の読み取り専用接続 `read_conn: Mutex<Option<Connection>>` の
//! 2 本を保持する（Phase 3B / Issue #242）。
//! 書き込みは短いトランザクションに収め、排他操作（`VACUUM`・`import_dump`）では
//! `conn` → `read_conn` の固定ロック順序で `read_conn` を一時クローズ・再接続する。

mod bookmark;
mod channels;
pub mod export;
mod feed;
mod feed_meta;
mod feed_sql;
mod filters;
mod history;
mod library;
mod livewait;
mod maintenance;
mod migrations;
mod queue;
mod settings;

#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::{Connection, OpenFlags};
use thiserror::Error;

pub use channels::PollTarget;
pub use library::PlaylistImportItem;
// IngestOutcome と BroadcastRefreshTarget は戻り値型としてのみ使われ外部から名前参照されないが、
// 公開面（crate::db::IngestOutcome 等）を維持するため re-export する。
#[allow(unused_imports)]
pub use feed::{IngestOutcome, NewVideo, SubscribeArgs, FEED_LIST_LIMIT};
#[allow(unused_imports)]
pub use feed_meta::{BroadcastRefreshTarget, MetaResolveTarget, ResolveMetaParams};

#[derive(Debug, Error)]
pub enum DbError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("接続ミューテックスがポイズンされた")]
    Poisoned,
    #[error("マイグレーション v{version} ({name}) の適用に失敗: {source}")]
    Migration {
        version: u32,
        name: &'static str,
        source: rusqlite::Error,
    },
    #[error("対象が存在しない")]
    NotFound,
    #[error("並べ替え対象の項目集合が現在の内容と一致しない")]
    MismatchedItems,
    /// インポートしたダンプの内容が受理できない（FR-62、仕様決定 CM）。
    #[error("インポートデータの検証に失敗: {0}")]
    Import(String),
    /// インポート復元または同期元変更によりプレイリスト同期を中止した（FR-101）。
    #[error("同期中にプレイリスト構成が変更または復元されたため同期を中止しました")]
    StaleSync,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// アプリ全体で共有する DB 接続。`Clone` は同一接続を共有する。
/// 書き込み・Read-Your-Own-Writes 経路は `conn`、純粋読み取り経路は `read_conn` を使う。
#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    /// 純粋読み取り用の読み取り専用接続（Phase 3B / Issue #242）。
    /// インメモリ接続（テスト用）および再オープン失敗時は `None` となり `conn` へフォールバックする。
    /// ロック順序は必ず `conn` → `read_conn` の一方向とし、デッドロックを防止する。
    read_conn: Arc<Mutex<Option<Connection>>>,
    /// `read_conn` 再オープン用の DB ファイルパス（インメモリ接続時は `None`）。
    path: Arc<Option<PathBuf>>,
    /// 履歴を手動削除された動画の保存抑止（セッション内のみ有効）。
    /// `history_remove` で登録し、明示的な再生開始（`history_upsert`）で解除する。
    /// 再生中プレイヤーの定期・終了保存が削除済み履歴を復活させないためのもの。
    history_suppressed: Arc<Mutex<HashSet<String>>>,
    /// `import_dump` 完了ごとに加算される復元世代（FR-101）。
    /// 非同期同期（`playlist_sync`）の通信中に別バックアップへ復元された場合、
    /// 同一 ID・同一 `source_list_id` であっても古い同期結果を適用しないために照合する。
    import_epoch: Arc<AtomicU64>,
}

impl Db {
    /// `path` のデータベースを開き、未適用マイグレーションをすべて適用する。
    pub fn connect(path: &Path) -> Result<Self, DbError> {
        let conn = Connection::open(path)?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
            read_conn: Arc::new(Mutex::new(None)),
            path: Arc::new(Some(path.to_path_buf())),
            history_suppressed: Arc::new(Mutex::new(HashSet::new())),
            import_epoch: Arc::new(AtomicU64::new(0)),
        };
        db.init_pragmas()?;
        db.migrate()?;
        // WAL モードとスキーマ初期化の完了後に読み取り専用接続を開く（Phase 3B / Issue #242）。
        let rconn = open_read_conn(path)?;
        *db.read_conn.lock().map_err(|_| DbError::Poisoned)? = Some(rconn);
        // 起動時の履歴剪定は setup() 末尾の spawn_blocking へ退避した（Phase 2A / Issue #239）。
        Ok(db)
    }

    /// テスト用のインメモリ接続。
    /// `:memory:` は別接続を開くと空 DB になるため、`read_conn = None` で `conn` へフォールバックする。
    #[cfg(any(test, feature = "test-support"))]
    pub fn connect_in_memory() -> Result<Self, DbError> {
        let conn = Connection::open_in_memory()?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
            read_conn: Arc::new(Mutex::new(None)),
            path: Arc::new(None),
            history_suppressed: Arc::new(Mutex::new(HashSet::new())),
            import_epoch: Arc::new(AtomicU64::new(0)),
        };
        db.init_pragmas()?;
        db.migrate()?;
        Ok(db)
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>, DbError> {
        self.conn.lock().map_err(|_| DbError::Poisoned)
    }

    /// 純粋な読み取りクエリを `read_conn` 上で実行する。
    /// `read_conn` が `None`（インメモリ接続または再オープン失敗時）は `read_conn` のロックを
    /// 解放してから `conn` を取得し、`conn` → `read_conn` のロック順序不変条件を維持する。
    pub(crate) fn with_read_conn<T, F>(&self, f: F) -> Result<T, DbError>
    where
        F: FnOnce(&Connection) -> Result<T, DbError>,
    {
        {
            let guard = self.read_conn.lock().map_err(|_| DbError::Poisoned)?;
            if let Some(ref conn) = *guard {
                return f(conn);
            }
        }
        let conn = self.lock()?;
        f(&conn)
    }

    /// 複数 `SELECT` を単一の WAL 読み取りスナップショット（`BEGIN DEFERRED`）上で実行する。
    /// `read_conn` が `None`（インメモリ接続または再オープン失敗時）は `read_conn` のロックを
    /// 解放してから `conn` 上でトランザクションを開始し、`conn` → `read_conn` のロック順序不変条件を維持する。
    pub(crate) fn with_read_tx<T, F>(&self, f: F) -> Result<T, DbError>
    where
        F: FnOnce(&rusqlite::Transaction<'_>) -> Result<T, DbError>,
    {
        {
            let mut guard = self.read_conn.lock().map_err(|_| DbError::Poisoned)?;
            if let Some(ref mut conn) = *guard {
                let tx = conn.transaction()?;
                let res = f(&tx)?;
                tx.finish()?;
                return Ok(res);
            }
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let res = f(&tx)?;
        tx.finish()?;
        Ok(res)
    }

    /// `VACUUM` や `import_dump` など、`read_conn` とのロック競合・WAL チェックポイント阻害を
    /// 避けるべき排他操作を実行する。
    ///
    /// 必ず `conn` → `read_conn` の固定順序で両ロックを取得し、`read_conn` を一時クローズしてから
    /// `f` を実行する。完了後（エラー・パニック巻き戻し時を含む）にファイル接続であれば
    /// `read_conn` を再オープンする。再オープンに失敗した場合は `None` のまま残し、以降の読み取りは
    /// `with_read_conn` が `conn` へフォールバックする。
    pub(crate) fn with_exclusive_conn<T, F>(&self, f: F) -> Result<T, DbError>
    where
        F: FnOnce(&mut Connection) -> Result<T, DbError>,
    {
        struct ReopenGuard<'a> {
            read_guard: MutexGuard<'a, Option<Connection>>,
            path: Option<&'a Path>,
        }

        impl Drop for ReopenGuard<'_> {
            fn drop(&mut self) {
                if let Some(path) = self.path {
                    match open_read_conn(path) {
                        Ok(conn) => *self.read_guard = Some(conn),
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                "排他 DB 操作後の read_conn 再オープンに失敗（conn フォールバックへ継続）"
                            );
                        }
                    }
                }
            }
        }

        let mut conn = self.lock()?;
        let mut read_guard = self.read_conn.lock().map_err(|_| DbError::Poisoned)?;
        // 既存の読み取り専用接続を明示的に閉じ、WAL スナップショット保持とファイルハンドルを解放する。
        *read_guard = None;
        let _reopen = ReopenGuard {
            read_guard,
            path: self.path.as_deref(),
        };
        f(&mut conn)
    }

    fn init_pragmas(&self) -> Result<(), DbError> {
        let conn = self.lock()?;
        // 並行接続（Native Messaging 読み取りやバックグラウンドワーカー）との競合時に
        // 即座に SQLITE_BUSY で失敗しないよう待機時間を設ける
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // WAL モード下で同期負荷を低減する（決定 A: アプリクラッシュ時の ACID は維持し、
        // OS 電源断時の直近数秒コミット巻き戻り可能性を許容する）。
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        // ソートや集計の一時領域をメモリ上に置く。
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        // ページキャッシュ上限を約 8 MiB に固定する（負数は KiB 指定）。
        conn.pragma_update(None, "cache_size", -8000)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(())
    }

    /// アプリ終了時の軽量クエリプランナ最適化（決定 A / Phase 1A）。
    /// `try_lock()` で即時ロック取得できた場合のみ `PRAGMA analysis_limit = 400; PRAGMA optimize;`
    /// を実行し、ロック競合時は終了をブロックせずスキップする。
    pub fn try_optimize_on_exit(&self) -> bool {
        let Ok(conn) = self.conn.try_lock() else {
            tracing::debug!("DB ロック競合のため終了時 PRAGMA optimize をスキップ");
            return false;
        };
        if let Err(e) = conn.execute_batch("PRAGMA analysis_limit = 400; PRAGMA optimize;") {
            tracing::warn!(error = %e, "終了時 PRAGMA optimize の実行に失敗");
            return false;
        }
        true
    }

    /// プロセス終了前にバックグラウンド SQLite 書き込みの完了を短時間だけ待つ（Phase 2A / Issue #239）。
    /// `max_wait` 以内に接続ロックが解放されれば `true`、タイムアウト時は終了を阻害せず `false` を返す。
    pub fn wait_lock_release_briefly(&self, max_wait: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + max_wait;
        loop {
            if let Ok(_guard) = self.conn.try_lock() {
                return true;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                tracing::debug!("終了前の DB ロック解放待機がタイムアウト");
                return false;
            }
            let rem = deadline.saturating_duration_since(now);
            std::thread::sleep(rem.min(std::time::Duration::from_millis(5)));
        }
    }

    fn migrate(&self) -> Result<(), DbError> {
        let mut conn = self.lock()?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
               version INTEGER PRIMARY KEY,
               applied_at TEXT NOT NULL DEFAULT (datetime('now'))
             );",
        )?;
        let current: u32 = conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )?;
        for m in migrations::MIGRATIONS
            .iter()
            .filter(|m| m.version > current)
        {
            let tx = conn.transaction()?;
            tx.execute_batch(m.sql)
                .map_err(|source| DbError::Migration {
                    version: m.version,
                    name: m.name,
                    source,
                })?;
            tx.execute(
                "INSERT INTO schema_migrations (version) VALUES (?1)",
                [m.version],
            )
            .map_err(|source| DbError::Migration {
                version: m.version,
                name: m.name,
                source,
            })?;
            tx.commit()?;
            tracing::info!(version = m.version, name = m.name, "マイグレーション適用");
        }
        Ok(())
    }

    /// スクリーンショット名などファイル名向けのタイムスタンプ
    /// （`yyyymmddHHMMSS`、FR-38・仕様決定 BN）。ローカル時刻で返す。
    /// 日時整形ライブラリを持たないため SQLite の `localtime` 修飾子で生成する。
    pub fn local_timestamp(&self) -> Result<String, DbError> {
        self.with_read_conn(|conn| {
            let ts: String = conn.query_row(
                "SELECT strftime('%Y%m%d%H%M%S', 'now', 'localtime')",
                [],
                |row| row.get(0),
            )?;
            Ok(ts)
        })
    }

    /// UTC からローカル時刻へのオフセット（分）。例: JST は `+540`。
    pub fn local_tz_offset_minutes(&self) -> Result<i32, DbError> {
        self.with_read_conn(|conn| {
            let mins: i64 = conn.query_row(
                "SELECT CAST((strftime('%s', datetime('now', 'localtime')) - strftime('%s', datetime('now'))) / 60 AS INTEGER)",
                [],
                |row| row.get(0),
            )?;
            Ok(mins as i32)
        })
    }

    /// 現在のスキーマバージョン（適用済みの最大 version）。
    pub fn schema_version(&self) -> Result<u32, DbError> {
        self.with_read_conn(|conn| {
            let v = conn.query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                [],
                |row| row.get(0),
            )?;
            Ok(v)
        })
    }
}

/// 読み取り専用接続を開き、読み取り向け PRAGMA を適用する（Phase 3B / Issue #242）。
fn open_read_conn(path: &Path) -> Result<Connection, DbError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))?;
    conn.pragma_update(None, "query_only", "ON")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    // 読み取り接続のページキャッシュ上限を約 4 MiB に設定する（負数は KiB 指定）。
    conn.pragma_update(None, "cache_size", -4000)?;
    Ok(conn)
}

/// 検索語を `%...%` の部分一致 LIKE パターンにする（FR-60・FR-61、
/// 仕様決定 CK・CL）。`%`・`_`・`\` を `\` で退避し、SQL 側の
/// `ESCAPE '\'` 句と対にする（利用者入力のワイルドカードを無力化する）。
pub(crate) fn like_pattern(raw: &str) -> String {
    let mut p = String::with_capacity(raw.len() + 2);
    p.push('%');
    for c in raw.chars() {
        if matches!(c, '\\' | '%' | '_') {
            p.push('\\');
        }
        p.push(c);
    }
    p.push('%');
    p
}
