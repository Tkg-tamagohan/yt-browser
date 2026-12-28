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

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use rusqlite::{Connection, OpenFlags};
use thiserror::Error;

use crate::util::dpapi::{
    default_secret_protector, SecretProtectError, SecretProtector, DPAPI_PREFIX,
};

/// SQLite 接続ごとの Prepared Statement キャッシュ容量（CORE-OPT-03 / CORE-NEW-02）。
/// フィード分岐（最大 48）と `bookmark`・`queue`・`livewait`・`filters`・`history_list`・
/// `library_search` を含めた `prepare_cached`（計 95 箇所・read 側も 64 超）を追い出しなく収容するため
/// 96 に拡張する。
const DB_STMT_CACHE_CAPACITY: usize = 96;

/// 起動時に単一クエリ・単一 `read_conn` 獲得で取得する DB メタ情報（CORE-OPT-02）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupMeta {
    pub schema_version: u32,
    pub local_tz_offset_minutes: i32,
}

pub use channels::{PollTarget, TwitchPollTarget};
pub use library::PlaylistImportItem;
pub use maintenance::{WalCheckpointMode, WalCheckpointResult};
pub use settings::SecretSettingState;
// IngestOutcome と BroadcastRefreshTarget は戻り値型としてのみ使われ外部から名前参照されないが、
// 公開面（crate::db::IngestOutcome 等）を維持するため re-export する。
#[allow(unused_imports)]
pub use feed::{
    FeedEnterSnapshot, IngestOutcome, NewVideo, SubscribeArgs, TwitchLiveEntry,
    TwitchStreamSyncOutcome, FEED_LIST_LIMIT,
};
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
    #[error("機微設定の保護に失敗: {0}")]
    SecretProtect(#[from] SecretProtectError),
}

/// `settings_cache` に保持する 1 キー分の状態。
///
/// 空文字 `""` は `Present("")` として保持することで、`setting_get` の
/// 既存互換（`Some("")` 返却、SYS-04）と `setting_state` の `Unset` 判定を両立する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CachedSetting {
    Present(String),
    Unreadable,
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
    /// `settings` テーブルの Write-Through インメモリキャッシュ（CORE-OPT-02）。
    /// `Db::connect` / `Db::connect_in_memory` の `migrate()` 直後に即時ロードし、
    /// `Option` 不使用とロック順序 `conn` → `read_conn` → `settings_cache` 固定により
    /// ABA レースとデッドロックを構造的に排除する。
    settings_cache: Arc<RwLock<HashMap<String, CachedSetting>>>,
    /// 機微設定キー（`ENCRYPTED_LOCAL_SETTINGS`）の暗号化・復号プロバイダ（Issue #515）。
    secret_protector: Arc<dyn SecretProtector>,
}

impl Db {
    /// `path` のデータベースを開き、未適用マイグレーションをすべて適用する。
    pub fn connect(path: &Path) -> Result<Self, DbError> {
        Self::connect_with_protector(path, default_secret_protector())
    }

    pub(crate) fn connect_with_protector(
        path: &Path,
        secret_protector: Arc<dyn SecretProtector>,
    ) -> Result<Self, DbError> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.set_prepared_statement_cache_capacity(DB_STMT_CACHE_CAPACITY);
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
            read_conn: Arc::new(Mutex::new(None)),
            path: Arc::new(Some(path.to_path_buf())),
            history_suppressed: Arc::new(Mutex::new(HashSet::new())),
            import_epoch: Arc::new(AtomicU64::new(0)),
            settings_cache: Arc::new(RwLock::new(HashMap::new())),
            secret_protector,
        };
        db.init_pragmas()?;
        db.migrate()?;
        db.load_settings_cache()?;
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
        Self::connect_in_memory_with_protector(default_secret_protector())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn connect_in_memory_with_protector(
        secret_protector: Arc<dyn SecretProtector>,
    ) -> Result<Self, DbError> {
        let conn = Connection::open_in_memory_with_flags(
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.set_prepared_statement_cache_capacity(DB_STMT_CACHE_CAPACITY);
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
            read_conn: Arc::new(Mutex::new(None)),
            path: Arc::new(None),
            history_suppressed: Arc::new(Mutex::new(HashSet::new())),
            import_epoch: Arc::new(AtomicU64::new(0)),
            settings_cache: Arc::new(RwLock::new(HashMap::new())),
            secret_protector,
        };
        db.init_pragmas()?;
        db.migrate()?;
        db.load_settings_cache()?;
        Ok(db)
    }

    /// `migrate()` 完了直後に `conn` から全設定を即時ロードして `settings_cache` を初期化する。
    ///
    /// 暗号化対象キーかつ非空値について:
    /// - `DPAPI_PREFIX` なしの既存平文は透過的に `seal` し、出力が入力と変わる場合のみ `UPDATE` する。
    ///   移行失敗時は警告ログを出して平文のまま `Present` 保持し、DB オープンを継続する。
    /// - `DPAPI_PREFIX` 付きの暗号文は復号を試み、失敗時は SQLite のレコードを温存したまま
    ///   `Unreadable` としてキャッシュ登録し、キー名とエラー分類のみを警告ログへ記録する。
    fn load_settings_cache(&self) -> Result<(), DbError> {
        let conn = self.lock()?;
        let raw_rows: Vec<(String, String)> = {
            let mut stmt = conn.prepare_cached("SELECT key, value FROM settings")?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
            }
            out
        };

        let mut map = HashMap::with_capacity(raw_rows.len());
        let mut migrations: Vec<(String, String)> = Vec::new();
        for (key, value) in raw_rows {
            if export::is_encrypted_local_setting(&key) && !value.is_empty() {
                if value.starts_with(DPAPI_PREFIX) {
                    match self.secret_protector.unseal(&value) {
                        Ok(plain) => {
                            map.insert(key, CachedSetting::Present(plain));
                        }
                        Err(err) => {
                            tracing::warn!(
                                key = %key,
                                reason = err.kind(),
                                "機微設定キーの復号に失敗したため未設定（復号不能）として扱います。DB 上の暗号文レコードは温存されます"
                            );
                            map.insert(key, CachedSetting::Unreadable);
                        }
                    }
                } else {
                    match self.secret_protector.seal(&value) {
                        Ok(sealed) => {
                            if sealed != value {
                                migrations.push((key.clone(), sealed));
                            }
                            map.insert(key, CachedSetting::Present(value));
                        }
                        Err(err) => {
                            tracing::warn!(
                                key = %key,
                                reason = err.kind(),
                                "機微設定キーの暗号化移行に失敗したため平文のまま継続します"
                            );
                            map.insert(key, CachedSetting::Present(value));
                        }
                    }
                }
            } else {
                map.insert(key, CachedSetting::Present(value));
            }
        }

        if !migrations.is_empty() {
            match conn.prepare_cached("UPDATE settings SET value = ?2 WHERE key = ?1") {
                Ok(mut stmt) => {
                    for (key, sealed) in &migrations {
                        if stmt.execute(rusqlite::params![key, sealed]).is_err() {
                            tracing::warn!(
                                key = %key,
                                reason = "sqlite_update_failed",
                                "機微設定キーの暗号化移行保存に失敗したため平文のまま継続します"
                            );
                        }
                    }
                }
                Err(_) => {
                    for (key, _) in &migrations {
                        tracing::warn!(
                            key = %key,
                            reason = "sqlite_prepare_failed",
                            "機微設定キーの暗号化移行保存に失敗したため平文のまま継続します"
                        );
                    }
                }
            }
        }

        *self.settings_cache.write().map_err(|_| DbError::Poisoned)? = map;
        Ok(())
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
        // 即座に SQLITE_BUSY で失敗しないよう待機時間を設ける（rusqlite API 維持）。
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        // 残りの PRAGMA は 1 回の execute_batch に統合して接続初期化コストを削減する（CORE-OPT-03）。
        // - journal_mode = WAL / synchronous = NORMAL（決定 A: アプリクラッシュ時の ACID 維持）
        // - temp_store = MEMORY（ソート・集計一時領域をメモリ配置）
        // - cache_size = -8000（ページキャッシュ上限約 8 MiB）
        // - foreign_keys = ON
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -8000;
             PRAGMA foreign_keys = ON;",
        )?;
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
            let mut stmt =
                conn.prepare_cached("SELECT strftime('%Y%m%d%H%M%S', 'now', 'localtime')")?;
            let ts: String = stmt.query_row([], |row| row.get(0))?;
            Ok(ts)
        })
    }

    /// UTC からローカル時刻へのオフセット（分）。例: JST は `+540`。
    pub fn local_tz_offset_minutes(&self) -> Result<i32, DbError> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT CAST((strftime('%s', datetime('now', 'localtime')) - strftime('%s', datetime('now'))) / 60 AS INTEGER)",
            )?;
            let mins: i64 = stmt.query_row([], |row| row.get(0))?;
            Ok(mins as i32)
        })
    }

    /// 現在のスキーマバージョン（適用済みの最大 version）。
    pub fn schema_version(&self) -> Result<u32, DbError> {
        self.with_read_conn(|conn| {
            let mut stmt =
                conn.prepare_cached("SELECT COALESCE(MAX(version), 0) FROM schema_migrations")?;
            let v = stmt.query_row([], |row| row.get(0))?;
            Ok(v)
        })
    }

    /// 起動時メタ情報（`schema_version` と `local_tz_offset_minutes`）を単一 `read_conn` 獲得・
    /// 単一クエリで返す（CORE-OPT-02）。
    pub fn startup_meta(&self) -> Result<StartupMeta, DbError> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT (SELECT COALESCE(MAX(version), 0) FROM schema_migrations),
                        CAST((strftime('%s', datetime('now', 'localtime')) - strftime('%s', datetime('now'))) / 60 AS INTEGER)",
            )?;
            let meta = stmt.query_row([], |row| {
                let schema_version: u32 = row.get(0)?;
                let tz_offset: i64 = row.get(1)?;
                Ok(StartupMeta {
                    schema_version,
                    local_tz_offset_minutes: tz_offset as i32,
                })
            })?;
            Ok(meta)
        })
    }
}

/// 読み取り専用接続を開き、読み取り向け PRAGMA を適用する（Phase 3B / Issue #242）。
fn open_read_conn(path: &Path) -> Result<Connection, DbError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.set_prepared_statement_cache_capacity(DB_STMT_CACHE_CAPACITY);
    conn.busy_timeout(std::time::Duration::from_millis(5000))?;
    // 読み取り接続のページキャッシュ上限を約 4 MiB に設定する（負数は KiB 指定）。
    conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -4000;",
    )?;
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

#[cfg(test)]
mod opt_unit_tests {
    use super::*;
    use crate::model::FeedFilter;

    #[test]
    fn startup_meta_matches_individual_queries_for_memory_and_file_db() {
        let mem = Db::connect_in_memory().unwrap();
        let meta = mem.startup_meta().unwrap();
        assert_eq!(meta.schema_version, mem.schema_version().unwrap());
        assert_eq!(
            meta.local_tz_offset_minutes,
            mem.local_tz_offset_minutes().unwrap()
        );

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("startup_meta.db");
        let file_db = Db::connect(&db_path).unwrap();
        let file_meta = file_db.startup_meta().unwrap();
        assert_eq!(file_meta.schema_version, file_db.schema_version().unwrap());
        assert_eq!(
            file_meta.local_tz_offset_minutes,
            file_db.local_tz_offset_minutes().unwrap()
        );
    }

    #[test]
    fn settings_cache_eager_load_write_through_and_direct_settings_list() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("settings_cache.db");
        {
            let db = Db::connect(&db_path).unwrap();
            db.setting_set("ui.theme", "dark").unwrap();
            db.setting_set("ytdlp.path", "C:\\custom\\yt-dlp.exe")
                .unwrap();
        }
        // 再接続直後に migrate() 後即時ロードでキャッシュから O(1) 取得できること
        let db = Db::connect(&db_path).unwrap();
        assert_eq!(db.setting_get("ui.theme").unwrap().as_deref(), Some("dark"));
        assert_eq!(
            db.setting_get("ytdlp.path").unwrap().as_deref(),
            Some("C:\\custom\\yt-dlp.exe")
        );

        // 直接 SQL 書き換え時は settings_list が SQLite 直接読込を維持すること（RC-10 保護）
        {
            let conn = db.lock().unwrap();
            conn.execute(
                "INSERT INTO settings (key, value) VALUES ('direct.sql', 'visible')",
                [],
            )
            .unwrap();
        }
        let all = db.settings_list().unwrap();
        assert!(all.iter().any(|(k, v)| k == "direct.sql" && v == "visible"));
    }

    #[test]
    fn feed_list_filtered_for_ui_respects_need_desc_and_clamps_capacity() {
        let db = Db::connect_in_memory().unwrap();
        let ch = "UCUiFeedTest000000000001";
        db.feed_subscribe(&SubscribeArgs {
            channel_id: ch,
            title: "UIテストCH",
            thumbnail_url: None,
            category_id: None,
            entries: &[NewVideo {
                video_id: "uiVid000001",
                channel_id: ch,
                channel_title: "UIテストCH",
                title: "動画A",
                thumbnail_url: None,
                published_at: Some("2025-05-01T00:00:00Z"),
                kind: "video",
            }],
            etag: None,
            last_modified: None,
        })
        .unwrap();
        db.videos_set_description("uiVid000001", "秘密の説明")
            .unwrap();

        // need_desc == false: keep には None が渡り、limit=usize::MAX でもクランプされてパニックしない
        let seen_desc = std::cell::RefCell::new(None);
        let items_no_desc = db
            .feed_list_filtered_for_ui(&FeedFilter::default(), true, usize::MAX, false, |_, d| {
                *seen_desc.borrow_mut() = d.map(str::to_string);
                true
            })
            .unwrap();
        assert_eq!(*seen_desc.borrow(), None);
        assert_eq!(items_no_desc.len(), 1);
        assert_eq!(items_no_desc[0].description, None);

        // need_desc == true: keep に借用 &str が渡るが返却 FeedItem.description は None のまま
        let items_with_desc = db
            .feed_list_filtered_for_ui(&FeedFilter::default(), true, 10, true, |_, d| {
                *seen_desc.borrow_mut() = d.map(str::to_string);
                d != Some("秘密の説明")
            })
            .unwrap();
        assert_eq!(seen_desc.borrow().as_deref(), Some("秘密の説明"));
        assert!(items_with_desc.is_empty());

        // 既存互換 feed_list_filtered は description を保持して返す
        let compat = db
            .feed_list_filtered(&FeedFilter::default(), true, FEED_LIST_LIMIT, |_| true)
            .unwrap();
        assert_eq!(compat.len(), 1);
        assert_eq!(compat[0].description.as_deref(), Some("秘密の説明"));
    }
}
