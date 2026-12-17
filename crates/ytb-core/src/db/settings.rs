//! settings テーブルの読み書き（Write-Through `settings_cache` 対応、CORE-OPT-02）。

use super::*;

impl Db {
    /// 設定値を Write-Through インメモリキャッシュから O(1) で取得する（CORE-OPT-02）。
    pub fn setting_get(&self, key: &str) -> Result<Option<String>, DbError> {
        let cache = self.settings_cache.read().map_err(|_| DbError::Poisoned)?;
        Ok(cache.get(key).cloned())
    }

    /// 設定値を SQLite へ書き込み、`conn` ロック保持のまま `settings_cache` を更新する。
    /// ロック順序 `conn` → `settings_cache` を固定することで並行書き込みの順序逆転を防ぐ。
    pub fn setting_set(&self, key: &str, value: &str) -> Result<(), DbError> {
        let conn = self.lock()?;
        {
            let mut stmt = conn.prepare_cached(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            )?;
            stmt.execute(rusqlite::params![key, value])?;
        }
        let mut cache = self.settings_cache.write().map_err(|_| DbError::Poisoned)?;
        cache.insert(key.to_string(), value.to_string());
        Ok(())
    }

    /// 全設定をキー順で返す（診断エクスポート用、FR-82・仕様決定 DG）。
    /// 値のマスクは呼び出し側が行う。
    /// RC-10（SQL 直接書換検証）保護のため `with_read_tx` による SQLite 直接読込を維持する。
    pub fn settings_list(&self) -> Result<Vec<(String, String)>, DbError> {
        self.with_read_tx(|conn| {
            let mut stmt = conn.prepare_cached("SELECT key, value FROM settings ORDER BY key")?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push((row.get(0)?, row.get(1)?));
            }
            Ok(out)
        })
    }
}
