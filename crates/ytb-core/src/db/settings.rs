//! settings テーブルの読み書き（Write-Through `settings_cache` 対応、CORE-OPT-02・Issue #515）。

use super::*;

/// 機微設定キーの保持・復号状態を表す三状態型（Issue #515）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretSettingState {
    /// 非空の値が保持（または復号済み）されている状態。
    Present(String),
    /// 未設定、または空文字 `""` が保存されている状態。
    Unset,
    /// SQLite 上に暗号文レコードは存在するが復号に失敗した状態。
    Unreadable,
}

impl Db {
    /// 設定値を Write-Through インメモリキャッシュから O(1) で取得する（CORE-OPT-02）。
    ///
    /// 復号不能（[`SecretSettingState::Unreadable`]）な機微設定は `Ok(None)` を返す。
    pub fn setting_get(&self, key: &str) -> Result<Option<String>, DbError> {
        let cache = self.settings_cache.read().map_err(|_| DbError::Poisoned)?;
        Ok(match cache.get(key) {
            Some(CachedSetting::Present(v)) => Some(v.clone()),
            Some(CachedSetting::Unreadable) | None => None,
        })
    }

    /// 設定値の三状態（`Present` / `Unset` / `Unreadable`）を O(1) で取得する（Issue #515）。
    ///
    /// 空文字 `""` は [`SecretSettingState::Unset`] として返す。
    pub fn setting_state(&self, key: &str) -> Result<SecretSettingState, DbError> {
        let cache = self.settings_cache.read().map_err(|_| DbError::Poisoned)?;
        Ok(match cache.get(key) {
            Some(CachedSetting::Present(v)) if !v.is_empty() => {
                SecretSettingState::Present(v.clone())
            }
            Some(CachedSetting::Present(_)) | None => SecretSettingState::Unset,
            Some(CachedSetting::Unreadable) => SecretSettingState::Unreadable,
        })
    }

    /// 復号不能な設定キー名の一覧を昇順で返す（Issue #515）。
    ///
    /// 値や暗号文断片は返さず、キー名のみを返す。
    pub fn unreadable_secret_settings(&self) -> Result<Vec<String>, DbError> {
        let cache = self.settings_cache.read().map_err(|_| DbError::Poisoned)?;
        let mut keys: Vec<String> = cache
            .iter()
            .filter_map(|(k, v)| match v {
                CachedSetting::Unreadable => Some(k.clone()),
                CachedSetting::Present(_) => None,
            })
            .collect();
        keys.sort();
        Ok(keys)
    }

    /// 設定値を SQLite へ書き込み、`conn` ロック保持のまま `settings_cache` を更新する。
    /// ロック順序 `conn` → `settings_cache` を固定することで並行書き込みの順序逆転を防ぐ。
    ///
    /// `ENCRYPTED_LOCAL_SETTINGS` 対象キーかつ非空値は永続化前に `seal` し、
    /// キャッシュには平文の `Present` を格納して `Unreadable` 状態を上書き回復する。
    /// 空文字 `""` は暗号化せずそのまま保存する。
    pub fn setting_set(&self, key: &str, value: &str) -> Result<(), DbError> {
        let stored_value = if export::is_encrypted_local_setting(key) && !value.is_empty() {
            Some(self.secret_protector.seal(value)?)
        } else {
            None
        };
        let to_store = stored_value.as_deref().unwrap_or(value);
        let conn = self.lock()?;
        {
            let mut stmt = conn.prepare_cached(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            )?;
            stmt.execute(rusqlite::params![key, to_store])?;
        }
        let mut cache = self.settings_cache.write().map_err(|_| DbError::Poisoned)?;
        cache.insert(key.to_string(), CachedSetting::Present(value.to_string()));
        Ok(())
    }

    /// 複数設定を事前条件確認付きで単一 SQLite トランザクションとして一括更新する（Issue #674）。
    ///
    /// 1. `ENCRYPTED_LOCAL_SETTINGS` 対象かつ非空の値はロック取得前にすべて `seal` する。
    ///    いずれかの暗号化に失敗した場合、DB とキャッシュには一切触れない。
    /// 2. ロック順序 `conn` → `settings_cache` を維持したまま `check` へ現在の三状態取得クロージャを渡し、
    ///    `false` が返れば書込・キャッシュ更新を行わず `Ok(false)` を返す。
    /// 3. 全エントリを単一トランザクションでコミット後、キャッシュを一括更新して `Ok(true)` を返す。
    pub fn settings_set_batch_if<F>(
        &self,
        entries: &[(&str, &str)],
        check: F,
    ) -> Result<bool, DbError>
    where
        F: FnOnce(&dyn Fn(&str) -> SecretSettingState) -> bool,
    {
        let mut sealed: Vec<Option<String>> = Vec::with_capacity(entries.len());
        for &(key, value) in entries {
            if export::is_encrypted_local_setting(key) && !value.is_empty() {
                sealed.push(Some(self.secret_protector.seal(value)?));
            } else {
                sealed.push(None);
            }
        }
        let mut conn = self.lock()?;
        {
            let cache_read = self.settings_cache.read().map_err(|_| DbError::Poisoned)?;
            let get_state = |key: &str| match cache_read.get(key) {
                Some(CachedSetting::Present(v)) if !v.is_empty() => {
                    SecretSettingState::Present(v.clone())
                }
                Some(CachedSetting::Present(_)) | None => SecretSettingState::Unset,
                Some(CachedSetting::Unreadable) => SecretSettingState::Unreadable,
            };
            if !check(&get_state) {
                return Ok(false);
            }
        }
        {
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO settings (key, value) VALUES (?1, ?2)
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                )?;
                for (&(key, value), sealed_val) in entries.iter().zip(sealed.iter()) {
                    let to_store = sealed_val.as_deref().unwrap_or(value);
                    stmt.execute(rusqlite::params![key, to_store])?;
                }
            }
            tx.commit()?;
        }
        let mut cache = self.settings_cache.write().map_err(|_| DbError::Poisoned)?;
        for &(key, value) in entries {
            cache.insert(key.to_string(), CachedSetting::Present(value.to_string()));
        }
        Ok(true)
    }

    /// 複数設定を単一 SQLite トランザクションで一括更新する（Issue #674）。
    pub fn settings_set_batch(&self, entries: &[(&str, &str)]) -> Result<(), DbError> {
        let _ = self.settings_set_batch_if(entries, |_| true)?;
        Ok(())
    }

    /// 全設定をキー順で返す（診断エクスポート用、FR-82・仕様決定 DG）。
    /// 値のマスクは呼び出し側が行う。復号は行わない。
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
