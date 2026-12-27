//! データダンプのエクスポート/インポート（FR-62、仕様決定 CM）。
//!
//! `channels` / `categories` / `settings` / `playlists`（＋項目）を
//! 1 つの JSON (`ExportDump`) に固めて書き出し、同じ形式を読み戻す。
//! インポートは「ダンプした時点の状態へ戻す」リストア扱いとし、
//! 対象 4 テーブルをダンプ内容で置き換える（暫定解釈）。
//! 置き換えは 1 トランザクションで行い、途中失敗では何も変えない。

use super::library::MAX_PLAYLIST_ITEM_POSITION;
use super::*;
use crate::model::{
    is_playlist_source_id, is_valid_channel_key, is_valid_media_id, Category, ChannelKey,
    ExportChannel, ExportDump, ExportPlaylist, ExportPlaylistItem, ExportSetting,
    EXPORT_FORMAT_VERSION, MAX_PLAYLIST_NAME_LEN, MAX_SETTING_KEY_LEN, MAX_SETTING_VALUE_LEN,
    MAX_TWITCH_LOGIN_LEN,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// ローカル環境依存または秘密情報を含むため、ダンプ出力から除外し
/// インポート時もローカル既存値を保持する設定キー（FR-94・FR-97、仕様決定 DX・EC）。
pub const LOCAL_PROTECTED_SETTINGS: &[&str] = &[
    "ytdlp.po_token",
    "ytdlp.path",
    "deno.path",
    "mpv.extra_args",
    "setup.deps_shown",
    "youtube.api_key",
    "twitch.client_id",
    "twitch.access_token",
    "twitch.refresh_token",
    "twitch.token_expires_at",
    "twitch.user_id",
    "twitch.user_login",
];

/// 指定キーがローカル保護対象の設定か判定する（FR-94、仕様決定 DX）。
pub(crate) fn is_local_protected_setting(key: &str) -> bool {
    LOCAL_PROTECTED_SETTINGS.contains(&key)
}

/// ローカル保護設定のうち、SQLite 保管時に DPAPI 暗号化する機微キー（Issue #515・#674）。
/// 必ず [`LOCAL_PROTECTED_SETTINGS`] の真部分集合とする。
pub const ENCRYPTED_LOCAL_SETTINGS: &[&str] = &[
    "ytdlp.po_token",
    "youtube.api_key",
    "twitch.access_token",
    "twitch.refresh_token",
];

/// 指定キーが暗号化保管対象のローカル機微設定か判定する（Issue #515）。
pub(crate) fn is_encrypted_local_setting(key: &str) -> bool {
    ENCRYPTED_LOCAL_SETTINGS.contains(&key)
}

/// プレイリスト項目の `channel_id` を正規化する（FR-94、仕様決定 DX）。
/// 有効なチャンネルキー（YouTube `UC...` / Twitch `tw:u:...`・`tw:l:...`）のみ通し、不正値は `None` に倒す。
fn normalize_playlist_item_channel_id(channel_id: Option<&str>) -> Option<&str> {
    channel_id.filter(|s| is_valid_channel_key(s))
}

/// インポート検証エラー。形式版の不一致や参照先の欠落など、
/// ダンプが受理できない内容のとき `DbError::Import` として返す。
fn import_error(message: impl Into<String>) -> DbError {
    DbError::Import(message.into())
}

impl Db {
    /// `ExportDump` 全体を組み立てる（FR-62）。取得は 1 つの WAL 読み取りトランザクション
    /// （`with_read_tx`）内で行い、テーブル間の時点ずれ（片方だけ新しい状態）と
    /// 書き込みロック競合を避ける。
    pub fn export_dump(&self) -> Result<ExportDump, DbError> {
        self.with_read_tx(|conn| {
            let channels = {
                let mut stmt = conn.prepare(
                    "SELECT channel_id, title, thumbnail_url, category_id,
                            subscribed_at, last_polled_at, rss_etag, rss_last_modified,
                            backfill_videos_pos, backfill_streams_pos, backfill_shorts_pos,
                            service, handle
                     FROM channels ORDER BY channel_id",
                )?;
                let mut rows = stmt.query([])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push(ExportChannel {
                        channel_id: row.get(0)?,
                        title: row.get(1)?,
                        thumbnail_url: row.get(2)?,
                        category_id: row.get(3)?,
                        subscribed_at: row.get(4)?,
                        last_polled_at: row.get(5)?,
                        rss_etag: row.get(6)?,
                        rss_last_modified: row.get(7)?,
                        backfill_videos_pos: row.get(8)?,
                        backfill_streams_pos: row.get(9)?,
                        backfill_shorts_pos: row.get(10)?,
                        service: Some(row.get(11)?),
                        handle: row.get(12)?,
                    });
                }
                out
            };
            let categories = {
                let mut stmt = conn.prepare(
                    "SELECT id, name, sort_order FROM categories ORDER BY sort_order, id",
                )?;
                let mut rows = stmt.query([])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push(Category {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        sort_order: row.get(2)?,
                    });
                }
                out
            };
            let settings = {
                let mut stmt = conn.prepare("SELECT key, value FROM settings ORDER BY key")?;
                let mut rows = stmt.query([])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    let key: String = row.get(0)?;
                    if is_local_protected_setting(&key) {
                        continue;
                    }
                    out.push(ExportSetting {
                        key,
                        value: row.get(1)?,
                    });
                }
                out
            };
            let playlists = {
                let mut stmt = conn.prepare(
                    "SELECT id, name, sort_order, source_list_id, synced_at
                     FROM playlists ORDER BY sort_order, id",
                )?;
                let mut rows = stmt.query([])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ));
                }
                let mut items_by_playlist: HashMap<i64, Vec<ExportPlaylistItem>> = if out.is_empty()
                {
                    HashMap::new()
                } else {
                    let mut map: HashMap<i64, Vec<ExportPlaylistItem>> =
                        HashMap::with_capacity(out.len());
                    let mut item_stmt = conn.prepare(
                        "SELECT i.playlist_id, i.video_id, i.position, v.title,
                                    NULLIF(v.channel_id, ''), v.channel_title, v.thumbnail_url
                             FROM playlist_items i LEFT JOIN videos v ON v.video_id = i.video_id
                             ORDER BY i.playlist_id, i.position, i.rowid",
                    )?;
                    let mut item_rows = item_stmt.query([])?;
                    while let Some(row) = item_rows.next()? {
                        let playlist_id: i64 = row.get(0)?;
                        map.entry(playlist_id)
                            .or_default()
                            .push(ExportPlaylistItem {
                                video_id: row.get(1)?,
                                position: row.get(2)?,
                                title: row.get(3)?,
                                channel_id: row.get(4)?,
                                channel_title: row.get(5)?,
                                thumbnail_url: row.get(6)?,
                            });
                    }
                    map
                };
                let mut playlists = Vec::with_capacity(out.len());
                for (id, name, sort_order, source_list_id, synced_at) in out {
                    let mut items = items_by_playlist.remove(&id).unwrap_or_default();
                    // 旧版 DB 由来の範囲外 position を含むプレイリストのみ、
                    // ORDER BY i.position, i.rowid の並びを保って 0.. へ正規化して出力する。
                    if items
                        .iter()
                        .any(|it| !(0..=MAX_PLAYLIST_ITEM_POSITION).contains(&it.position))
                    {
                        for (idx, it) in items.iter_mut().enumerate() {
                            it.position = idx as i64;
                        }
                    }
                    playlists.push(ExportPlaylist {
                        id,
                        name,
                        sort_order,
                        items,
                        source_list_id,
                        synced_at,
                    });
                }
                playlists
            };
            let exported_at: String =
                conn.query_row("SELECT datetime('now')", [], |row| row.get(0))?;
            Ok(ExportDump {
                version: EXPORT_FORMAT_VERSION,
                exported_at,
                channels,
                categories,
                settings,
                playlists,
            })
        })
    }

    /// `ExportDump` の内容で対象テーブルを置き換え、変化した非保護設定キーの
    /// `(key, インポート後の Option<String>)` 一覧を返す（FR-62・FR-94、仕様決定 CM・DX）。
    /// 先に内容の検証（形式版・ID 形式・長さ上限・ID 集合・外部キー参照）を行い、
    /// 受理できたダンプだけを 1 トランザクションで書き込む。
    ///
    /// 置き換えの規則:
    /// - `channels`/`categories`/`settings`/`playlists`/`playlist_items` は
    ///   ダンプの内容に一致する状態へ戻す（ダンプに無い行は消える）。
    /// - `LOCAL_PROTECTED_SETTINGS` の 12 キーは削除前にローカル既存値を退避し、
    ///   ダンプ側の同 12 キーを読み飛ばした上で退避値を復元する（FR-94・FR-97、仕様決定 DX・EC、Issue #674）。
    /// - `videos` 台帳は触らず、プレイリスト項目の表示メタだけ
    ///   `video_upsert` と同じ規則で補完する（既存メタは壊さない）。
    ///   `ExportPlaylistItem.channel_id` の非 UC 値は `None` へ正規化する。
    /// - `watch_history` など対象外のデータは保持する。
    /// - `DELETE FROM playlists` に伴い `queue_state` のプレイリストキュー行は
    ///   外部キー `ON DELETE CASCADE` で削除される。
    /// - ダンプ内で `categories.id` / `playlists.id` はエクスポート時の値を
    ///   そのまま使う（別環境で ID が衝突しても参照だけ合えばよい。
    ///   AUTOINCREMENT 採番は最大 ID 以降へ進む）。
    pub fn import_dump(&self, dump: &ExportDump) -> Result<Vec<(String, Option<String>)>, DbError> {
        validate_dump(dump)?;
        // `conn` → `read_conn` の固定順序で排他区間を取り、`read_conn` を一時クローズして
        // WAL チェックポイント阻害と復元中の古いスナップショット参照を防ぐ。
        self.with_exclusive_conn(|conn| {
            let tx = conn.transaction()?;
            // `DELETE FROM settings` の直前に既存設定を全件読み取り、
            // (1) 保護 12 キーの退避・復元 と (2) 非保護キーの前後差分算出 に使う。
            let before_settings: BTreeMap<String, String> = {
                let mut stmt = tx.prepare("SELECT key, value FROM settings ORDER BY key")?;
                let mut rows = stmt.query([])?;
                let mut map = BTreeMap::new();
                while let Some(row) = rows.next()? {
                    map.insert(row.get::<_, String>(0)?, row.get::<_, String>(1)?);
                }
                map
            };
            let preserved_protected: Vec<(&String, &String)> = before_settings
                .iter()
                .filter(|(k, _)| is_local_protected_setting(k))
                .collect();
            // 参照順の都合で項目→本体の順に消し、本体→項目の順に戻す。
            // channels.category_id は ON DELETE SET NULL のため、先に
            // channels を消してから categories を消すと NULL 化 UPDATE が
            // 走る。順序を逆にしても結果は同じだが、無駄な更新を避けて
            // channels → categories の順にする
            tx.execute("DELETE FROM playlist_items", [])?;
            tx.execute("DELETE FROM playlists", [])?;
            tx.execute("DELETE FROM channels", [])?;
            tx.execute("DELETE FROM categories", [])?;
            tx.execute("DELETE FROM settings", [])?;
            {
                let mut cat_stmt = tx.prepare_cached(
                    "INSERT INTO categories (id, name, sort_order) VALUES (?1, ?2, ?3)",
                )?;
                for c in &dump.categories {
                    cat_stmt.execute(rusqlite::params![c.id, c.name, c.sort_order])?;
                }
            }
            {
                let mut ch_stmt = tx.prepare_cached(
                    "INSERT INTO channels
                   (channel_id, title, thumbnail_url, category_id, subscribed_at,
                    last_polled_at, rss_etag, rss_last_modified,
                    backfill_videos_pos, backfill_streams_pos, backfill_shorts_pos,
                    service, handle)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                )?;
                for ch in &dump.channels {
                    let derived_service = ChannelKey::parse(&ch.channel_id)
                        .map(|k| k.service().as_str())
                        .unwrap_or("youtube");
                    let handle = ch
                        .handle
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    ch_stmt.execute(rusqlite::params![
                        ch.channel_id,
                        ch.title,
                        ch.thumbnail_url,
                        ch.category_id,
                        ch.subscribed_at,
                        ch.last_polled_at,
                        ch.rss_etag,
                        ch.rss_last_modified,
                        ch.backfill_videos_pos,
                        ch.backfill_streams_pos,
                        ch.backfill_shorts_pos,
                        derived_service,
                        handle,
                    ])?;
                }
            }
            let mut after_settings: BTreeMap<String, String> = BTreeMap::new();
            {
                let mut set_stmt =
                    tx.prepare_cached("INSERT INTO settings (key, value) VALUES (?1, ?2)")?;
                for s in &dump.settings {
                    if is_local_protected_setting(&s.key) {
                        continue;
                    }
                    set_stmt.execute(rusqlite::params![s.key, s.value])?;
                    after_settings.insert(s.key.clone(), s.value.clone());
                }
                for &(k, v) in &preserved_protected {
                    set_stmt.execute(rusqlite::params![k, v])?;
                }
            }
            {
                let mut pl_stmt = tx.prepare_cached(
                    "INSERT INTO playlists (id, name, sort_order, source_list_id, synced_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                )?;
                let mut item_stmt = tx.prepare_cached(
                    "INSERT INTO playlist_items (playlist_id, video_id, position)
                 VALUES (?1, ?2, ?3)",
                )?;
                for p in &dump.playlists {
                    pl_stmt.execute(rusqlite::params![
                        p.id,
                        p.name.trim(),
                        p.sort_order,
                        p.source_list_id,
                        p.synced_at
                    ])?;
                    let mut insert_item =
                        |it: &ExportPlaylistItem, pos: i64| -> Result<(), DbError> {
                            // 表示メタの補完登録（台帳の既存メタは非空の値だけで補強する）。
                            // channel_id の非 UC 値のみ None へ正規化する（FR-94、仕様決定 DX）。
                            Self::video_upsert_borrowed(
                                &tx,
                                &it.video_id,
                                it.title.as_deref().unwrap_or(""),
                                normalize_playlist_item_channel_id(it.channel_id.as_deref()),
                                it.channel_title.as_deref(),
                                it.thumbnail_url.as_deref(),
                            )?;
                            item_stmt.execute(rusqlite::params![p.id, it.video_id, pos])?;
                            Ok(())
                        };
                    // 上限値に達したプレイリストのみ position 昇順（同値は元の並び維持）で
                    // 0.. へ正規化して保存し、通常の非連番（1, 3, 5 等）はそのまま保持する。
                    if p.items
                        .iter()
                        .any(|it| it.position >= MAX_PLAYLIST_ITEM_POSITION)
                    {
                        let mut sorted: Vec<&ExportPlaylistItem> = p.items.iter().collect();
                        sorted.sort_by_key(|it| it.position);
                        for (idx, it) in sorted.into_iter().enumerate() {
                            insert_item(it, idx as i64)?;
                        }
                    } else {
                        for it in &p.items {
                            insert_item(it, it.position)?;
                        }
                    }
                }
            }
            tx.commit()?;
            // 復元コミットと同じ排他区間（ロック順序: conn → read_conn → settings_cache）内で
            // settings_cache を直接置換し、ABA レースを構造的に防止する（CORE-OPT-02）。
            // 暗号化対象キーは SQLite から読んだ生の暗号文で上書きせず、既存キャッシュの
            // 復号済み状態（Present / Unreadable）を保持する（Issue #515）。
            {
                let mut cache = self.settings_cache.write().map_err(|_| DbError::Poisoned)?;
                let mut next_cache =
                    HashMap::with_capacity(after_settings.len() + preserved_protected.len());
                for (k, v) in &after_settings {
                    next_cache.insert(k.clone(), CachedSetting::Present(v.clone()));
                }
                for &(k, v) in &preserved_protected {
                    let entry = if is_encrypted_local_setting(k) {
                        // キャッシュ未登録（SQL 直接書換等）の場合、暗号文は復号せず
                        // Unreadable とし、接頭辞なしの値のみ平文として扱う。
                        match cache.get(k.as_str()) {
                            Some(cached) => cached.clone(),
                            None if v.starts_with(DPAPI_PREFIX) => CachedSetting::Unreadable,
                            None => CachedSetting::Present(v.clone()),
                        }
                    } else {
                        CachedSetting::Present(v.clone())
                    };
                    next_cache.insert(k.clone(), entry);
                }
                *cache = next_cache;
            }
            // 復元コミットと同じ conn ロック区間内で世代を更新し、進行中の非同期同期を抑止する
            self.import_epoch.fetch_add(1, Ordering::Release);
            let mut all_keys = BTreeSet::new();
            for k in before_settings.keys() {
                if !is_local_protected_setting(k) {
                    all_keys.insert(k.as_str());
                }
            }
            for k in after_settings.keys() {
                if !is_local_protected_setting(k) {
                    all_keys.insert(k.as_str());
                }
            }
            let mut changed = Vec::new();
            for k in all_keys {
                let before = before_settings.get(k);
                let after = after_settings.get(k);
                if before != after {
                    changed.push((k.to_string(), after.cloned()));
                }
            }
            Ok(changed)
        })
    }
}

/// ダンプの受理可否を検証する（書き込み前の全文検査、FR-62・FR-94）。
/// 形式版の一致に加えて、ID 形式・長さ上限・ID の一意性と外部キー参照の有効性を確認する。
fn validate_dump(dump: &ExportDump) -> Result<(), DbError> {
    if dump.version != EXPORT_FORMAT_VERSION {
        return Err(import_error(format!(
            "未対応のダンプ形式です（version {}、対応は {}）",
            dump.version, EXPORT_FORMAT_VERSION
        )));
    }
    let mut category_ids = std::collections::HashSet::new();
    for c in &dump.categories {
        if c.name.trim().is_empty() {
            return Err(import_error("カテゴリ名が空の行があります"));
        }
        if !category_ids.insert(c.id) {
            return Err(import_error(format!(
                "カテゴリ ID {} が重複しています",
                c.id
            )));
        }
    }
    let mut channel_ids = std::collections::HashSet::new();
    for ch in &dump.channels {
        if ch.channel_id.trim().is_empty() || ch.title.trim().is_empty() {
            return Err(import_error(
                "チャンネル ID またはタイトルが空の行があります",
            ));
        }
        let Some(parsed_key) = ChannelKey::parse(&ch.channel_id) else {
            return Err(import_error(format!(
                "チャンネル ID {} の形式が不正です",
                ch.channel_id
            )));
        };
        if let Some(ref svc) = ch.service {
            if svc != parsed_key.service().as_str() {
                return Err(import_error(format!(
                    "チャンネル {} の service ({svc}) が ID 種別と一致しません",
                    ch.channel_id
                )));
            }
        }
        if let Some(ref h) = ch.handle {
            if h.len() > MAX_TWITCH_LOGIN_LEN * 2 || h.chars().any(char::is_control) {
                return Err(import_error(format!(
                    "チャンネル {} の handle 形式が不正です",
                    ch.channel_id
                )));
            }
        }
        if !channel_ids.insert(ch.channel_id.as_str()) {
            return Err(import_error(format!(
                "チャンネル {} が重複しています",
                ch.channel_id
            )));
        }
        if let Some(cid) = ch.category_id {
            if !category_ids.contains(&cid) {
                return Err(import_error(format!(
                    "チャンネル {} のカテゴリ ID {} はダンプ内にありません",
                    ch.channel_id, cid
                )));
            }
        }
        let max_pos = i64::from(u32::MAX);
        if !(0..=max_pos).contains(&ch.backfill_videos_pos)
            || !(0..=max_pos).contains(&ch.backfill_streams_pos)
            || !(0..=max_pos).contains(&ch.backfill_shorts_pos)
        {
            return Err(import_error(format!(
                "チャンネル {} のバックフィル位置が許容範囲外です（0..={max_pos}）",
                ch.channel_id
            )));
        }
    }
    let mut setting_keys = std::collections::HashSet::new();
    for s in &dump.settings {
        if is_local_protected_setting(&s.key) {
            continue;
        }
        if s.key.is_empty() {
            return Err(import_error("設定キーが空の行があります"));
        }
        if s.key.len() > MAX_SETTING_KEY_LEN {
            return Err(import_error(format!(
                "設定キーが長すぎます（{MAX_SETTING_KEY_LEN} バイト上限）"
            )));
        }
        if s.value.len() > MAX_SETTING_VALUE_LEN {
            return Err(import_error(format!(
                "設定キー {} の値が長すぎます（{MAX_SETTING_VALUE_LEN} バイト上限）",
                s.key
            )));
        }
        if !setting_keys.insert(s.key.as_str()) {
            return Err(import_error(format!("設定キー {} が重複しています", s.key)));
        }
    }
    let mut playlist_ids = std::collections::HashSet::new();
    for p in &dump.playlists {
        let trimmed_name = p.name.trim();
        if trimmed_name.is_empty() {
            return Err(import_error("プレイリスト名が空の行があります"));
        }
        if trimmed_name.chars().count() > MAX_PLAYLIST_NAME_LEN {
            return Err(import_error(format!(
                "プレイリスト名が長すぎます（{MAX_PLAYLIST_NAME_LEN} 文字上限）"
            )));
        }
        if !playlist_ids.insert(p.id) {
            return Err(import_error(format!(
                "プレイリスト ID {} が重複しています",
                p.id
            )));
        }
        if let Some(ref src_id) = p.source_list_id {
            if !is_playlist_source_id(src_id) {
                return Err(import_error(format!(
                    "プレイリスト {} の source_list_id 形式が不正です",
                    p.id
                )));
            }
        }
        if let Some(ref ts) = p.synced_at {
            if ts.is_empty() || ts.len() > 64 || crate::util::iso8601_ms(ts).is_none() {
                return Err(import_error(format!(
                    "プレイリスト {} の synced_at 形式が不正です",
                    p.id
                )));
            }
        }
        let mut item_ids = std::collections::HashSet::new();
        for it in &p.items {
            if it.video_id.trim().is_empty() {
                return Err(import_error("動画 ID が空のプレイリスト項目があります"));
            }
            if !is_valid_media_id(&it.video_id) {
                return Err(import_error(format!(
                    "プレイリスト {} の動画 ID {} の形式が不正です",
                    p.id, it.video_id
                )));
            }
            if !(0..=MAX_PLAYLIST_ITEM_POSITION).contains(&it.position) {
                return Err(import_error(format!(
                    "プレイリスト {} の項目 position が許容範囲外です（0..={MAX_PLAYLIST_ITEM_POSITION}）",
                    p.id
                )));
            }
            if !item_ids.insert(it.video_id.as_str()) {
                return Err(import_error(format!(
                    "プレイリスト {} 内で動画 {} が重複しています",
                    p.id, it.video_id
                )));
            }
        }
    }
    Ok(())
}
