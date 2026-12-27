use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::db::export::{ENCRYPTED_LOCAL_SETTINGS, LOCAL_PROTECTED_SETTINGS};
use crate::db::*;
use crate::model::ExportSetting;
use crate::util::dpapi::{SecretProtectError, SecretProtector, DPAPI_PREFIX};

/// テスト用の疑似 `SecretProtector`（全 OS で暗号化・復号・失敗経路を検証する）。
struct FakeProtector {
    tag: &'static str,
    fail_seal: AtomicBool,
    fail_unseal: AtomicBool,
    seal_calls: AtomicUsize,
}

impl FakeProtector {
    fn new(tag: &'static str) -> Arc<Self> {
        Arc::new(Self {
            tag,
            fail_seal: AtomicBool::new(false),
            fail_unseal: AtomicBool::new(false),
            seal_calls: AtomicUsize::new(0),
        })
    }

    fn set_fail_seal(&self, fail: bool) {
        self.fail_seal.store(fail, Ordering::SeqCst);
    }

    fn set_fail_unseal(&self, fail: bool) {
        self.fail_unseal.store(fail, Ordering::SeqCst);
    }

    fn seal_calls(&self) -> usize {
        self.seal_calls.load(Ordering::SeqCst)
    }
}

impl SecretProtector for FakeProtector {
    fn seal(&self, plaintext: &str) -> Result<String, SecretProtectError> {
        self.seal_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_seal.load(Ordering::SeqCst) {
            return Err(SecretProtectError::Provider);
        }
        // 疑似暗号文に平文を含めないよう 16 進バイト表現へ反転変換する。
        let hex: String = plaintext
            .as_bytes()
            .iter()
            .map(|b| format!("{:02x}", b ^ 0x5a))
            .collect();
        Ok(format!("{DPAPI_PREFIX}{}:{hex}", self.tag))
    }

    fn unseal(&self, sealed: &str) -> Result<String, SecretProtectError> {
        if self.fail_unseal.load(Ordering::SeqCst) {
            return Err(SecretProtectError::Provider);
        }
        let expected_prefix = format!("{DPAPI_PREFIX}{}:", self.tag);
        let hex = sealed
            .strip_prefix(&expected_prefix)
            .ok_or(SecretProtectError::InvalidFormat)?;
        if hex.is_empty() || hex.len() % 2 != 0 {
            return Err(SecretProtectError::InvalidFormat);
        }
        let mut out = Vec::with_capacity(hex.len() / 2);
        let (pairs, _) = hex.as_bytes().as_chunks::<2>();
        for pair in pairs {
            let s = std::str::from_utf8(pair).map_err(|_| SecretProtectError::InvalidFormat)?;
            let val = u8::from_str_radix(s, 16).map_err(|_| SecretProtectError::InvalidFormat)?;
            out.push(val ^ 0x5a);
        }
        String::from_utf8(out).map_err(|_| SecretProtectError::InvalidUtf8)
    }
}

/// 入力をそのまま返すパススループロテクタ（非 Windows 互換動作・不要 UPDATE 抑止の検証用）。
struct PassthroughProtector {
    seal_calls: AtomicUsize,
}

impl SecretProtector for PassthroughProtector {
    fn seal(&self, plaintext: &str) -> Result<String, SecretProtectError> {
        self.seal_calls.fetch_add(1, Ordering::SeqCst);
        Ok(plaintext.to_string())
    }

    fn unseal(&self, _sealed: &str) -> Result<String, SecretProtectError> {
        Err(SecretProtectError::UnsupportedPlatform)
    }
}

fn read_raw_setting(db_path: &std::path::Path, key: &str) -> Option<String> {
    let conn = Connection::open(db_path).unwrap();
    conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
        r.get(0)
    })
    .ok()
}

#[test]
fn settings_roundtrip() {
    let db = Db::connect_in_memory().unwrap();
    assert_eq!(db.setting_get("missing").unwrap(), None);
    db.setting_set("k", "v1").unwrap();
    assert_eq!(db.setting_get("k").unwrap().as_deref(), Some("v1"));
    db.setting_set("k", "v2").unwrap();
    assert_eq!(db.setting_get("k").unwrap().as_deref(), Some("v2"));
}

#[test]
fn encrypted_local_settings_is_strict_subset_of_local_protected_settings() {
    assert!(!ENCRYPTED_LOCAL_SETTINGS.is_empty());
    assert!(ENCRYPTED_LOCAL_SETTINGS.len() < LOCAL_PROTECTED_SETTINGS.len());
    for key in ENCRYPTED_LOCAL_SETTINGS {
        assert!(
            LOCAL_PROTECTED_SETTINGS.contains(key),
            "{key} must be included in LOCAL_PROTECTED_SETTINGS"
        );
    }
    assert!(ENCRYPTED_LOCAL_SETTINGS.contains(&"ytdlp.po_token"));
    assert!(ENCRYPTED_LOCAL_SETTINGS.contains(&"youtube.api_key"));
    assert!(ENCRYPTED_LOCAL_SETTINGS.contains(&"twitch.access_token"));
    assert!(ENCRYPTED_LOCAL_SETTINGS.contains(&"twitch.refresh_token"));
}

#[test]
fn pseudo_protector_encrypts_secrets_keeps_empty_and_preserves_raw_settings_list() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pseudo_secret.db");
    let protector = FakeProtector::new("k1");
    let api_plain = "dummy-api-key-1";
    let po_plain = "web.gvs+FAKE_PO_TOKEN";

    {
        let db = Db::connect_with_protector(&db_path, protector.clone()).unwrap();
        db.setting_set("youtube.api_key", api_plain).unwrap();
        db.setting_set("ytdlp.po_token", po_plain).unwrap();
        db.setting_set("ytdlp.path", "C:\\tools\\yt-dlp.exe")
            .unwrap();
        db.setting_set("ui.theme", "dark").unwrap();

        // キャッシュ経由は平文を返す。
        assert_eq!(
            db.setting_get("youtube.api_key").unwrap().as_deref(),
            Some(api_plain)
        );
        assert_eq!(
            db.setting_state("youtube.api_key").unwrap(),
            SecretSettingState::Present(api_plain.to_string())
        );
        assert_eq!(
            db.setting_get("ytdlp.po_token").unwrap().as_deref(),
            Some(po_plain)
        );
        assert!(db.unreadable_secret_settings().unwrap().is_empty());

        // RC-10: settings_list は SQLite 直接読込かつ復号しない。
        let listed = db.settings_list().unwrap();
        let raw_api = listed
            .iter()
            .find(|(k, _)| k == "youtube.api_key")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert!(raw_api.starts_with(DPAPI_PREFIX));
        assert!(!raw_api.contains(api_plain));
    }

    // 生 SQLite には暗号文のみ保存され、非対象キーは平文のまま残る。
    let raw_api = read_raw_setting(&db_path, "youtube.api_key").unwrap();
    let raw_po = read_raw_setting(&db_path, "ytdlp.po_token").unwrap();
    assert!(raw_api.starts_with(DPAPI_PREFIX));
    assert!(!raw_api.contains(api_plain));
    assert!(raw_po.starts_with(DPAPI_PREFIX));
    assert!(!raw_po.contains(po_plain));
    assert_eq!(
        read_raw_setting(&db_path, "ytdlp.path").as_deref(),
        Some("C:\\tools\\yt-dlp.exe")
    );
    assert_eq!(
        read_raw_setting(&db_path, "ui.theme").as_deref(),
        Some("dark")
    );

    // 再接続で復号されてキャッシュへ載る。
    let db = Db::connect_with_protector(&db_path, protector.clone()).unwrap();
    assert_eq!(
        db.setting_get("youtube.api_key").unwrap().as_deref(),
        Some(api_plain)
    );
    assert_eq!(
        db.setting_get("ytdlp.po_token").unwrap().as_deref(),
        Some(po_plain)
    );

    // 空文字 "" は暗号化せずそのまま保存し、setting_get は Some("")、setting_state は Unset を返す（SYS-04 互換）。
    let calls_before_empty = protector.seal_calls();
    db.setting_set("youtube.api_key", "").unwrap();
    assert_eq!(protector.seal_calls(), calls_before_empty);
    assert_eq!(
        read_raw_setting(&db_path, "youtube.api_key").as_deref(),
        Some("")
    );
    assert_eq!(
        db.setting_get("youtube.api_key").unwrap().as_deref(),
        Some("")
    );
    assert_eq!(
        db.setting_state("youtube.api_key").unwrap(),
        SecretSettingState::Unset
    );
}

#[test]
fn pseudo_protector_migrates_plaintext_and_continues_on_migration_failure() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("migrate_secret.db");
    let plain_api = "LEGACY_PLAIN_API_KEY";
    let plain_po = "LEGACY_PLAIN_PO_TOKEN";

    // 旧平文 DB を作成する。
    {
        let db = Db::connect_with_protector(&db_path, FakeProtector::new("init")).unwrap();
        drop(db);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('youtube.api_key', ?1)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [plain_api],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('ytdlp.po_token', ?1)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [plain_po],
        )
        .unwrap();
    }

    // 1. seal 失敗時は DB オープンを止めず平文を Present 保持し、DB レコードも変更しない。
    let failing = FakeProtector::new("m1");
    failing.set_fail_seal(true);
    {
        let db = Db::connect_with_protector(&db_path, failing).unwrap();
        assert_eq!(
            db.setting_get("youtube.api_key").unwrap().as_deref(),
            Some(plain_api)
        );
        assert_eq!(
            db.setting_state("youtube.api_key").unwrap(),
            SecretSettingState::Present(plain_api.to_string())
        );
        assert!(db.unreadable_secret_settings().unwrap().is_empty());
    }
    assert_eq!(
        read_raw_setting(&db_path, "youtube.api_key").as_deref(),
        Some(plain_api)
    );

    // 2. パススルー実装（出力が入力と同一）では不要な UPDATE を行わない。
    let passthrough = Arc::new(PassthroughProtector {
        seal_calls: AtomicUsize::new(0),
    });
    {
        let db = Db::connect_with_protector(&db_path, passthrough.clone()).unwrap();
        assert_eq!(passthrough.seal_calls.load(Ordering::SeqCst), 2);
        let changes: i64 = db
            .lock()
            .unwrap()
            .query_row("SELECT total_changes()", [], |r| r.get(0))
            .unwrap();
        assert_eq!(changes, 0);
        assert_eq!(
            db.setting_get("youtube.api_key").unwrap().as_deref(),
            Some(plain_api)
        );
    }

    // 3. 正常なプロテクタで開くと透過的に暗号化形式へ UPDATE される。
    let protector = FakeProtector::new("m1");
    {
        let db = Db::connect_with_protector(&db_path, protector.clone()).unwrap();
        assert_eq!(
            db.setting_get("youtube.api_key").unwrap().as_deref(),
            Some(plain_api)
        );
        assert_eq!(
            db.setting_get("ytdlp.po_token").unwrap().as_deref(),
            Some(plain_po)
        );
    }
    let raw_api = read_raw_setting(&db_path, "youtube.api_key").unwrap();
    let raw_po = read_raw_setting(&db_path, "ytdlp.po_token").unwrap();
    assert!(raw_api.starts_with(DPAPI_PREFIX));
    assert!(!raw_api.contains(plain_api));
    assert!(raw_po.starts_with(DPAPI_PREFIX));
    assert!(!raw_po.contains(plain_po));
}

#[test]
fn pseudo_protector_handles_unreadable_preserves_ciphertext_and_recovers_on_resave() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("unreadable_secret.db");
    let writer = FakeProtector::new("profile_a");
    let original_api = "PROFILE_A_API_KEY";
    let original_po = "PROFILE_A_PO_TOKEN";

    let raw_api_before;
    let raw_po_before;
    {
        let db = Db::connect_with_protector(&db_path, writer.clone()).unwrap();
        db.setting_set("youtube.api_key", original_api).unwrap();
        db.setting_set("ytdlp.po_token", original_po).unwrap();
        raw_api_before = read_raw_setting(&db_path, "youtube.api_key").unwrap();
        raw_po_before = read_raw_setting(&db_path, "ytdlp.po_token").unwrap();
    }

    // 同一タグでもプロバイダ自体が復号失敗する場合は DB オープンを継続し Unreadable とする。
    {
        let failing = FakeProtector::new("profile_a");
        failing.set_fail_unseal(true);
        let db = Db::connect_with_protector(&db_path, failing).unwrap();
        assert_eq!(
            db.setting_state("youtube.api_key").unwrap(),
            SecretSettingState::Unreadable
        );
        assert_eq!(db.setting_get("youtube.api_key").unwrap(), None);
    }

    // 別プロファイル鍵を想定し復号失敗するプロテクタで再オープンする。
    let other_profile = FakeProtector::new("profile_b");
    let db = Db::connect_with_protector(&db_path, other_profile.clone()).unwrap();
    assert_eq!(db.setting_get("youtube.api_key").unwrap(), None);
    assert_eq!(
        db.setting_state("youtube.api_key").unwrap(),
        SecretSettingState::Unreadable
    );
    assert_eq!(db.setting_get("ytdlp.po_token").unwrap(), None);
    assert_eq!(
        db.setting_state("ytdlp.po_token").unwrap(),
        SecretSettingState::Unreadable
    );
    assert_eq!(
        db.unreadable_secret_settings().unwrap(),
        vec!["youtube.api_key".to_string(), "ytdlp.po_token".to_string()]
    );
    // 暗号文レコードは削除されず温存される。
    assert_eq!(
        read_raw_setting(&db_path, "youtube.api_key").as_deref(),
        Some(raw_api_before.as_str())
    );
    assert_eq!(
        read_raw_setting(&db_path, "ytdlp.po_token").as_deref(),
        Some(raw_po_before.as_str())
    );

    // 再保存すると暗号化して Unreadable から回復する。
    db.setting_set("youtube.api_key", "RECOVERED_KEY").unwrap();
    assert_eq!(
        db.setting_get("youtube.api_key").unwrap().as_deref(),
        Some("RECOVERED_KEY")
    );
    assert_eq!(
        db.setting_state("youtube.api_key").unwrap(),
        SecretSettingState::Present("RECOVERED_KEY".to_string())
    );
    assert_eq!(
        db.unreadable_secret_settings().unwrap(),
        vec!["ytdlp.po_token".to_string()]
    );

    // 空文字保存でも Unreadable を解除し Unset へ遷移する（setting_get は Some("")）。
    db.setting_set("ytdlp.po_token", "").unwrap();
    assert_eq!(
        db.setting_get("ytdlp.po_token").unwrap().as_deref(),
        Some("")
    );
    assert_eq!(
        db.setting_state("ytdlp.po_token").unwrap(),
        SecretSettingState::Unset
    );
    assert!(db.unreadable_secret_settings().unwrap().is_empty());
}

#[test]
fn import_dump_preserves_decrypted_and_unreadable_cache_states() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("import_preserve.db");
    let protector = FakeProtector::new("imp");
    let api_plain = "LOCAL_API_SECRET";
    let corrupt_po = format!("{DPAPI_PREFIX}CORRUPTED_PO_BLOB");

    {
        let db = Db::connect_with_protector(&db_path, protector.clone()).unwrap();
        db.setting_set("youtube.api_key", api_plain).unwrap();
        db.setting_set("ui.theme", "dark").unwrap();
        db.lock()
            .unwrap()
            .execute(
                "INSERT INTO settings (key, value) VALUES ('ytdlp.po_token', ?1)",
                [&corrupt_po],
            )
            .unwrap();
    }

    let db = Db::connect_with_protector(&db_path, protector.clone()).unwrap();
    let raw_api_before = read_raw_setting(&db_path, "youtube.api_key").unwrap();
    assert_eq!(
        db.setting_state("youtube.api_key").unwrap(),
        SecretSettingState::Present(api_plain.to_string())
    );
    assert_eq!(
        db.setting_state("ytdlp.po_token").unwrap(),
        SecretSettingState::Unreadable
    );

    let mut dump = db.export_dump().unwrap();
    assert!(!dump
        .settings
        .iter()
        .any(|s| s.key == "youtube.api_key" || s.key == "ytdlp.po_token"));
    dump.settings.push(ExportSetting {
        key: "youtube.api_key".to_string(),
        value: "FORGED_KEY".to_string(),
    });
    dump.settings.push(ExportSetting {
        key: "ytdlp.po_token".to_string(),
        value: "FORGED_PO".to_string(),
    });
    for s in &mut dump.settings {
        if s.key == "ui.theme" {
            s.value = "light".to_string();
        }
    }

    let changed = db.import_dump(&dump).unwrap();
    assert_eq!(
        changed,
        vec![("ui.theme".to_string(), Some("light".to_string()))]
    );
    // 復号済みキャッシュが生の暗号文で上書きされていないこと。
    assert_eq!(
        db.setting_get("youtube.api_key").unwrap().as_deref(),
        Some(api_plain)
    );
    assert_eq!(
        db.setting_state("youtube.api_key").unwrap(),
        SecretSettingState::Present(api_plain.to_string())
    );
    // 復号不能状態も維持され、SQLite 上の暗号文もそのまま保持されること。
    assert_eq!(db.setting_get("ytdlp.po_token").unwrap(), None);
    assert_eq!(
        db.setting_state("ytdlp.po_token").unwrap(),
        SecretSettingState::Unreadable
    );
    assert_eq!(
        db.unreadable_secret_settings().unwrap(),
        vec!["ytdlp.po_token".to_string()]
    );
    assert_eq!(
        read_raw_setting(&db_path, "youtube.api_key").as_deref(),
        Some(raw_api_before.as_str())
    );
    assert_eq!(
        read_raw_setting(&db_path, "ytdlp.po_token").as_deref(),
        Some(corrupt_po.as_str())
    );
}

#[test]
fn import_dump_does_not_leak_raw_sql_inserted_encrypted_setting_into_cache() {
    let db = Db::connect_in_memory_with_protector(FakeProtector::new("raw")).unwrap();
    let raw_cipher = format!("{DPAPI_PREFIX}RAW_SQL_INSERTED");
    db.lock()
        .unwrap()
        .execute(
            "INSERT INTO settings (key, value) VALUES ('youtube.api_key', ?1)",
            [&raw_cipher],
        )
        .unwrap();

    let dump = db.export_dump().unwrap();
    db.import_dump(&dump).unwrap();

    assert_eq!(db.setting_get("youtube.api_key").unwrap(), None);
    assert_eq!(
        db.setting_state("youtube.api_key").unwrap(),
        SecretSettingState::Unreadable
    );
    assert_eq!(
        db.unreadable_secret_settings().unwrap(),
        vec!["youtube.api_key".to_string()]
    );
}

#[cfg(windows)]
#[test]
fn windows_dpapi_db_roundtrip_migration_and_corrupt_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("win_dpapi.db");
    let api_plain = "dummy-api-key-win";
    let po_plain = "web.gvs+WIN_REAL_DPAPI_PO_TOKEN";

    // 1. 実 DPAPI 暗号化保存と再接続復号。
    {
        let db = Db::connect(&db_path).unwrap();
        db.setting_set("youtube.api_key", api_plain).unwrap();
        db.setting_set("ytdlp.po_token", po_plain).unwrap();
    }
    let raw_api = read_raw_setting(&db_path, "youtube.api_key").unwrap();
    let raw_po = read_raw_setting(&db_path, "ytdlp.po_token").unwrap();
    assert!(raw_api.starts_with(DPAPI_PREFIX));
    assert!(!raw_api.contains(api_plain));
    assert!(raw_po.starts_with(DPAPI_PREFIX));
    assert!(!raw_po.contains(po_plain));

    {
        let db = Db::connect(&db_path).unwrap();
        assert_eq!(
            db.setting_get("youtube.api_key").unwrap().as_deref(),
            Some(api_plain)
        );
        assert_eq!(
            db.setting_get("ytdlp.po_token").unwrap().as_deref(),
            Some(po_plain)
        );
        assert!(db.unreadable_secret_settings().unwrap().is_empty());
    }

    // 2. 平文直接投入からの透過マイグレーション。
    let legacy_plain = "dummy-api-key-legacy";
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE settings SET value = ?1 WHERE key = 'youtube.api_key'",
            [legacy_plain],
        )
        .unwrap();
    }
    {
        let db = Db::connect(&db_path).unwrap();
        assert_eq!(
            db.setting_get("youtube.api_key").unwrap().as_deref(),
            Some(legacy_plain)
        );
    }
    let migrated_raw = read_raw_setting(&db_path, "youtube.api_key").unwrap();
    assert!(migrated_raw.starts_with(DPAPI_PREFIX));
    assert!(!migrated_raw.contains(legacy_plain));

    // 3. 破損 dpapi:v1: 値でも DB オープンが成功し Unreadable 退避・暗号文温存・再保存回復できる。
    let corrupt_blob = format!("{DPAPI_PREFIX}Zm9vYmFy");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE settings SET value = ?1 WHERE key = 'youtube.api_key'",
            [&corrupt_blob],
        )
        .unwrap();
    }
    {
        let db = Db::connect(&db_path).unwrap();
        assert_eq!(db.setting_get("youtube.api_key").unwrap(), None);
        assert_eq!(
            db.setting_state("youtube.api_key").unwrap(),
            SecretSettingState::Unreadable
        );
        assert_eq!(
            db.unreadable_secret_settings().unwrap(),
            vec!["youtube.api_key".to_string()]
        );
        assert_eq!(
            read_raw_setting(&db_path, "youtube.api_key").as_deref(),
            Some(corrupt_blob.as_str())
        );

        db.setting_set("youtube.api_key", "dummy-api-key-recovered")
            .unwrap();
        assert_eq!(
            db.setting_state("youtube.api_key").unwrap(),
            SecretSettingState::Present("dummy-api-key-recovered".to_string())
        );
        assert!(db.unreadable_secret_settings().unwrap().is_empty());
    }
    let recovered_raw = read_raw_setting(&db_path, "youtube.api_key").unwrap();
    assert!(recovered_raw.starts_with(DPAPI_PREFIX));
    assert!(!recovered_raw.contains("dummy-api-key-recovered"));
}

/// DB-SET-BATCH-01: `settings_set_batch_if` が事前 `seal` 失敗および CAS 不一致時に
/// DB・キャッシュを一切更新しない原子性と、一致時の一括暗号化更新を検証する（Issue #674）。
#[test]
fn db_set_batch_01_atomic_seal_failure_and_cas_guard() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("batch_cas.db");
    let protector = FakeProtector::new("kbatch");
    let db = Db::connect_with_protector(&db_path, protector.clone()).unwrap();

    let init_at = ["bat_", "init_at"].concat();
    let next_at = ["bat_", "next_at"].concat();
    let next_rt = ["bat_", "next_rt"].concat();
    db.settings_set_batch(&[
        ("twitch.access_token", &init_at),
        ("twitch.user_login", "before"),
    ])
    .unwrap();
    assert_eq!(
        db.setting_get("twitch.access_token").unwrap().as_deref(),
        Some(init_at.as_str())
    );
    assert!(read_raw_setting(&db_path, "twitch.access_token")
        .unwrap()
        .starts_with(DPAPI_PREFIX));

    // 1. seal 失敗時は非暗号キー含め一切変更されない
    protector.set_fail_seal(true);
    let err = db.settings_set_batch(&[
        ("twitch.user_login", "should_not_commit"),
        ("twitch.access_token", &next_at),
    ]);
    assert!(err.is_err());
    assert_eq!(
        db.setting_get("twitch.user_login").unwrap().as_deref(),
        Some("before")
    );
    assert_eq!(
        db.setting_get("twitch.access_token").unwrap().as_deref(),
        Some(init_at.as_str())
    );
    protector.set_fail_seal(false);

    // 2. CAS 不一致時は Ok(false) を返し一切変更されない
    let ok = db
        .settings_set_batch_if(
            &[
                ("twitch.access_token", &next_at),
                ("twitch.refresh_token", &next_rt),
                ("twitch.user_login", "after"),
            ],
            |get_state| {
                matches!(
                    get_state("twitch.access_token"),
                    SecretSettingState::Present(v) if v == "wrong"
                )
            },
        )
        .unwrap();
    assert!(!ok);
    assert_eq!(
        db.setting_get("twitch.user_login").unwrap().as_deref(),
        Some("before")
    );
    assert_eq!(db.setting_get("twitch.refresh_token").unwrap(), None);

    // 3. CAS 一致時は全キーが一括反映され暗号化される
    let ok2 = db
        .settings_set_batch_if(
            &[
                ("twitch.access_token", &next_at),
                ("twitch.refresh_token", &next_rt),
                ("twitch.user_login", "after"),
            ],
            |get_state| {
                matches!(
                    get_state("twitch.access_token"),
                    SecretSettingState::Present(v) if v == init_at
                )
            },
        )
        .unwrap();
    assert!(ok2);
    assert_eq!(
        db.setting_get("twitch.access_token").unwrap().as_deref(),
        Some(next_at.as_str())
    );
    assert_eq!(
        db.setting_get("twitch.refresh_token").unwrap().as_deref(),
        Some(next_rt.as_str())
    );
    assert_eq!(
        db.setting_get("twitch.user_login").unwrap().as_deref(),
        Some("after")
    );
    assert!(read_raw_setting(&db_path, "twitch.refresh_token")
        .unwrap()
        .starts_with(DPAPI_PREFIX));
}
