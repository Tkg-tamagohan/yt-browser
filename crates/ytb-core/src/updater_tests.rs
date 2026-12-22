use super::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

/// RFC 4648 標準 Base64 エンコーダ（テストデータ生成専用）。
fn encode_base64_standard(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// `minisign-verify` 公式テストベクタ（prehashed 署名、対象バイト列 `b"test"`）。
const TEST_PUBKEY_TEXT: &str = "untrusted comment: minisign public key: F91A0653B962E41F\n\
RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3\n";

const TEST_SIG_TEXT: &str = "untrusted comment: signature from minisign secret key\n\
RUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=\n\
trusted comment: timestamp:1633700835\tfile:test\tprehashed\n\
wLMDjy9FLAuxZ3q4NlEvkgtyhrr0gtTu6KC4KBJdITbbOeAi1zBIYo0v4iTgt8jJpIidRJnp94ABQkJAgAooBQ==\n";

const TEST_PAYLOAD: &[u8] = b"test";

fn test_pubkey_b64() -> String {
    encode_base64_standard(TEST_PUBKEY_TEXT.as_bytes())
}

fn test_sig_b64() -> String {
    encode_base64_standard(TEST_SIG_TEXT.as_bytes())
}

/// A-8 検証用 minisign 公開鍵および署名ベクタ（対象バイト列 `b"test"`）。
const A8_TEST_PUB_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEE4MDAwMDAwMDAwMDAwMTUKUlVTb0FBQUFBQUFBRmIxLzhnZzdCdG1KK0lqSC9XQWI4aER4RnM1b01JeFB6S2daODhwZEdCM20K";
const A8_SIG_015_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIG1pbmlzaWduIHNlY3JldCBrZXkKUlVTb0FBQUFBQUFBRldTQjM5bGJ4ejdDNEViV0puUFp3bm5JdTVvZWpkZDlleFJSQk5Mc2l6OEJQTHFORm1UTEduNnpYcWk5K3dnWGJDUEtTL0huYmdZSG9la0tRZDhKRmdZPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk2NzQyMzAwCWZpbGU6eXQtYnJvd3Nlcl8wLjE1LjBfeDY0LXNldHVwLmV4ZQloYXNoZWQKZkJhMXdFMHNCeGxwSlBWUlVSN3pWb0svSU9rMlJjdlgrWXhPRnoxV2FRU3ZZZVE5WTlEVlV4RnBnZ3hmUWEyWjF6NUtiTWU3d1JUeUxCbzUxQmJRQ3c9PQo=";
const A8_SIG_014_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIG1pbmlzaWduIHNlY3JldCBrZXkKUlVTb0FBQUFBQUFBRldTQjM5bGJ4ejdDNEViV0puUFp3bm5JdTVvZWpkZDlleFJSQk5Mc2l6OEJQTHFORm1UTEduNnpYcWk5K3dnWGJDUEtTL0huYmdZSG9la0tRZDhKRmdZPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk2NzQyMzAxCWZpbGU6eXQtYnJvd3Nlcl8wLjE0LjBfeDY0LXNldHVwLmV4ZQloYXNoZWQKeGdUU2svSXJvY1plVmZrSU1yZnoxY1Uzdkp4c29SSVVGZWFINlJHWjF2RUkvYmVuWDFmNXFIRGlzZTVEZk1GQ0lFVlU5NXlnaTRsdDBSSDQ0SkZDRGc9PQo=";
const A8_SIG_NO_FILE_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIG1pbmlzaWduIHNlY3JldCBrZXkKUlVTb0FBQUFBQUFBRldTQjM5bGJ4ejdDNEViV0puUFp3bm5JdTVvZWpkZDlleFJSQk5Mc2l6OEJQTHFORm1UTEduNnpYcWk5K3dnWGJDUEtTL0huYmdZSG9la0tRZDhKRmdZPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk2NzQyMzAyCWhhc2hlZApTRFVNcE9QMnVOVFZJQktnOVdxdjV1YnAyZWZ5NjJaQm9PSGs3ZFo3dXZnN0VHaGw5VGhqajgxanI2b0luVU9MR1A3TklUSkxya2ZkQmNWbnpxWE1CQT09Cg==";

/// 順番に指定レスポンスを返す簡易ローカル HTTP テストサーバーを起動する。
fn spawn_mock_http_server(responses: Vec<Vec<u8>>) -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let handle = thread::spawn(move || {
        for raw_resp in responses {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(&raw_resp);
                let _ = stream.flush();
            }
        }
    });
    (port, handle)
}

fn http_200(body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

fn http_redirect(status: u16, location: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

/// UPD-01: SemVer 厳密昇順・同一版・ダウングレード・不正 SemVer・`v` 接頭辞。
#[test]
fn upd_01_semver_parsing_and_strict_ascending() {
    let cur = parse_semver("0.14.0").unwrap();
    let next = parse_semver("0.14.1").unwrap();
    let next_v = parse_semver("v0.15.0").unwrap();
    let same_v = parse_semver("v0.14.0").unwrap();
    let older = parse_semver("0.13.9").unwrap();

    assert!(next > cur);
    assert!(next_v > cur);
    assert!(same_v <= cur);
    assert!(older <= cur);

    assert!(parse_semver("").is_err());
    assert!(parse_semver("vv0.15.0").is_err());
    assert!(parse_semver("0.14").is_err());
    assert!(parse_semver("not-a-semver").is_err());
}

/// UPD-02: 埋め込み公開鍵リングの正当性および空・破損鍵のフェイルクローズ。
#[test]
fn upd_02_pubkey_ring_decode_and_fail_closed() {
    let embedded = decode_pubkey_ring(EMBEDDED_PUBKEYS).expect("embedded pubkey must decode");
    assert_eq!(embedded.len(), 1);

    assert!(matches!(
        decode_pubkey_ring(&[]),
        Err(UpdaterError::EmptyPublicKeyRing)
    ));
    assert!(matches!(
        decode_pubkey_ring(&["not-valid-base64!!!"]),
        Err(UpdaterError::InvalidPublicKey(_))
    ));
    let bogus_b64 = encode_base64_standard(b"untrusted comment: bad\ninvalid-key\n");
    assert!(matches!(
        decode_pubkey_ring(&[&bogus_b64]),
        Err(UpdaterError::InvalidPublicKey(_))
    ));
    // 1 件でも破損鍵が混入していれば全体をフェイルクローズ
    assert!(matches!(
        decode_pubkey_ring(&[EMBEDDED_PUBKEYS[0], &bogus_b64]),
        Err(UpdaterError::InvalidPublicKey(_))
    ));
}

/// UPD-03: 本番 URL 検証（HTTPS・認証情報・ポート・許可ホスト・パス・`.exe` 終端）。
#[test]
fn upd_03_url_validation_rejects_disallowed_schemes_hosts_ports_and_creds() {
    // 許可される URL
    assert!(validate_url(DEFAULT_UPDATE_ENDPOINT, UrlPolicy::Production).is_ok());
    assert!(validate_installer_url(
        "https://github.com/Tkg-tamagohan/yt-browser/releases/download/v0.15.0/yt-browser_0.15.0_x64-setup.exe",
        UrlPolicy::Production
    )
    .is_ok());
    assert!(validate_url(
        "https://objects.githubusercontent.com/github-production-release-asset-123/456?sig=abc",
        UrlPolicy::Production
    )
    .is_ok());
    assert!(validate_url(
        "https://release-assets.githubusercontent.com/asset/789",
        UrlPolicy::Production
    )
    .is_ok());

    // http 拒否
    assert!(validate_url(
        "http://github.com/Tkg-tamagohan/yt-browser/releases/latest/download/latest.json",
        UrlPolicy::Production
    )
    .is_err());

    // 認証情報付き拒否
    assert!(validate_url(
        "https://user:pass@github.com/Tkg-tamagohan/yt-browser/releases/latest/download/latest.json",
        UrlPolicy::Production
    )
    .is_err());
    assert!(validate_url(
        "https://token@objects.githubusercontent.com/asset",
        UrlPolicy::Production
    )
    .is_err());

    // 明示ポート付き拒否（非標準ポートおよび明示 443 双方）
    assert!(validate_url(
        "https://github.com:8443/Tkg-tamagohan/yt-browser/releases/latest/download/latest.json",
        UrlPolicy::Production
    )
    .is_err());
    assert!(validate_url(
        "https://github.com:443/Tkg-tamagohan/yt-browser/releases/latest/download/latest.json",
        UrlPolicy::Production
    )
    .is_err());

    // 非許可ホスト・他リポジトリパス・トラバーサル・非 .exe 拒否
    assert!(validate_url(
        "https://evil.example.com/latest.json",
        UrlPolicy::Production
    )
    .is_err());
    assert!(validate_url(
        "https://github.com/other/repo/releases/latest/download/latest.json",
        UrlPolicy::Production
    )
    .is_err());
    assert!(validate_url(
        "https://github.com/Tkg-tamagohan/yt-browser/releases/../../other/latest.json",
        UrlPolicy::Production
    )
    .is_err());
    assert!(validate_installer_url(
        "https://github.com/Tkg-tamagohan/yt-browser/releases/download/v0.15.0/yt-browser.zip",
        UrlPolicy::Production
    )
    .is_err());
}

/// UPD-04: 手動リダイレクト正常追跡・許可外リダイレクト先拒否・回数超過拒否。
#[tokio::test]
async fn upd_04_manual_redirect_validation_and_hop_limit() {
    let http = HttpClients::new().expect("HttpClients::new");

    // (a) 許可外ホストへのリダイレクトを拒否
    let (port, srv) = spawn_mock_http_server(vec![http_redirect(
        302,
        "https://evil.example.com/payload.exe",
    )]);
    let err = fetch_with_manual_redirects(
        &http,
        &format!("http://127.0.0.1:{port}/latest.json"),
        UrlPolicy::LoopbackTestOnly { allowed_port: port },
        MAX_REDIRECTS,
        Duration::from_secs(5),
        MAX_MANIFEST_BYTES,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, UpdaterError::DisallowedUrl(_)));
    let _ = srv.join();

    // (b) 最大リダイレクト回数超過（上限 2 で 3 回リダイレクト）を拒否
    let (port, srv) = spawn_mock_http_server(vec![
        http_redirect(302, "/hop1"),
        http_redirect(302, "/hop2"),
        http_redirect(302, "/hop3"),
    ]);
    let err = fetch_with_manual_redirects(
        &http,
        &format!("http://127.0.0.1:{port}/start"),
        UrlPolicy::LoopbackTestOnly { allowed_port: port },
        2,
        Duration::from_secs(5),
        MAX_MANIFEST_BYTES,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, UpdaterError::TooManyRedirects(2)));
    let _ = srv.join();
}

/// UPD-05: `latest.json` サイズ上限超過拒否（Content-Length および chunked 双方）。
#[tokio::test]
async fn upd_05_manifest_size_limit_enforced() {
    let http = HttpClients::new().expect("HttpClients::new");
    let pubkey_b64 = test_pubkey_b64();

    // Content-Length 超過
    let oversized = vec![b' '; 256];
    let (port, srv) = spawn_mock_http_server(vec![http_200(&oversized)]);
    let err = check_update_with_config(
        &http,
        &format!("http://127.0.0.1:{port}/latest.json"),
        "0.14.0",
        &[&pubkey_b64],
        UrlPolicy::LoopbackTestOnly { allowed_port: port },
        MAX_REDIRECTS,
        128,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, UpdaterError::ResponseTooLarge { limit: 128 }));
    let _ = srv.join();

    // Content-Length なしの chunked 超過
    let chunked =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n80\r\n"
            .iter()
            .copied()
            .chain(std::iter::repeat_n(b'a', 128))
            .chain(b"\r\n10\r\n".iter().copied())
            .chain(std::iter::repeat_n(b'b', 16))
            .chain(b"\r\n0\r\n\r\n".iter().copied())
            .collect::<Vec<u8>>();
    let (port, srv) = spawn_mock_http_server(vec![chunked]);
    let err = check_update_with_config(
        &http,
        &format!("http://127.0.0.1:{port}/latest.json"),
        "0.14.0",
        &[&pubkey_b64],
        UrlPolicy::LoopbackTestOnly { allowed_port: port },
        MAX_REDIRECTS,
        128,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, UpdaterError::ResponseTooLarge { limit: 128 }));
    let _ = srv.join();
}

/// UPD-06: `check_update` E2E（更新あり・同一版・ダウングレード・欠如プラットフォーム）。
#[tokio::test]
async fn upd_06_check_update_versions_and_manifest_validation() {
    let http = HttpClients::new().expect("HttpClients::new");
    let pubkey_b64 = A8_TEST_PUB_B64;
    let sig_b64 = A8_SIG_015_B64;

    // 昇順（v0.15.0 > 0.14.0）→ 更新あり
    let (port, srv) = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let manifest = serde_json::json!({
                "version": "v0.15.0",
                "notes": "release notes",
                "platforms": {
                    "windows-x86_64": {
                        "url": format!("http://127.0.0.1:{port}/yt-browser_0.15.0_x64-setup.exe"),
                        "signature": sig_b64
                    }
                }
            })
            .to_string();
            let resp = http_200(manifest.as_bytes());
            // 3 回分応答（昇順・同一・ダウングレード）
            for _ in 0..3 {
                if let Ok((mut s, _)) = listener.accept() {
                    let mut b = [0u8; 2048];
                    let _ = s.read(&mut b);
                    let _ = s.write_all(&resp);
                }
            }
        });
        (port, handle)
    };
    let ep = format!("http://127.0.0.1:{port}/latest.json");
    let policy = UrlPolicy::LoopbackTestOnly { allowed_port: port };

    let found = check_update_with_config(
        &http,
        &ep,
        "0.14.0",
        &[pubkey_b64],
        policy,
        MAX_REDIRECTS,
        MAX_MANIFEST_BYTES,
        Duration::from_secs(5),
    )
    .await
    .expect("check_update should succeed")
    .expect("update should be available");
    assert_eq!(found.version, "0.15.0");
    assert_eq!(found.notes, "release notes");

    // 同一版（0.15.0 == 0.15.0）→ None
    let same = check_update_with_config(
        &http,
        &ep,
        "0.15.0",
        &[pubkey_b64],
        policy,
        MAX_REDIRECTS,
        MAX_MANIFEST_BYTES,
        Duration::from_secs(5),
    )
    .await
    .expect("same version should return Ok(None)");
    assert!(same.is_none());

    // ダウングレード（0.15.0 < 0.16.0）→ None
    let downgrade = check_update_with_config(
        &http,
        &ep,
        "0.16.0",
        &[pubkey_b64],
        policy,
        MAX_REDIRECTS,
        MAX_MANIFEST_BYTES,
        Duration::from_secs(5),
    )
    .await
    .expect("downgrade should return Ok(None)");
    assert!(downgrade.is_none());
    let _ = srv.join();

    // windows-x86_64 欠如 → MissingPlatform
    let manifest_no_win = serde_json::json!({
        "version": "0.15.0",
        "platforms": {
            "linux-x86_64": {
                "url": "https://github.com/Tkg-tamagohan/yt-browser/releases/download/v0.15.0/app.AppImage",
                "signature": sig_b64
            }
        }
    })
    .to_string();
    let (port, srv) = spawn_mock_http_server(vec![http_200(manifest_no_win.as_bytes())]);
    let err = check_update_with_config(
        &http,
        &format!("http://127.0.0.1:{port}/latest.json"),
        "0.14.0",
        &[pubkey_b64],
        UrlPolicy::LoopbackTestOnly { allowed_port: port },
        MAX_REDIRECTS,
        MAX_MANIFEST_BYTES,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        UpdaterError::MissingPlatform(PLATFORM_WINDOWS_X86_64)
    ));
    let _ = srv.join();
}

/// UPD-07: 実 minisign テスト鍵ペアと署名ベクタを用いた正常検証通過（リダイレクト経由＋2 鍵リング＋`trusted_comment` 照合）。
#[tokio::test]
async fn upd_07_download_and_verify_installer_succeeds_with_real_minisign_vector() {
    let http = HttpClients::new().expect("HttpClients::new");
    let tmp_dir = tempfile::tempdir().expect("tempdir");

    // リダイレクト先（末尾が .exe でない CDN 形式パス）を経てインストーラ本体を返す
    let (port, srv) = spawn_mock_http_server(vec![
        http_redirect(302, "/cdn/object-12345?sig=ok"),
        http_200(TEST_PAYLOAD),
    ]);
    let update = AvailableUpdate {
        version: "0.15.0".to_string(),
        url: format!("http://127.0.0.1:{port}/yt-browser_0.15.0_x64-setup.exe"),
        signature: A8_SIG_015_B64.to_string(),
        notes: String::new(),
    };

    // 2 段階鍵ローテーションを模擬（本番埋め込み鍵 + テスト鍵の 2 鍵リングで検証通過）
    let path = download_and_verify_installer_with_config(
        &http,
        &update,
        &[EMBEDDED_PUBKEYS[0], A8_TEST_PUB_B64],
        UrlPolicy::LoopbackTestOnly { allowed_port: port },
        tmp_dir.path(),
        MAX_REDIRECTS,
        MAX_INSTALLER_BYTES,
        Duration::from_secs(5),
    )
    .await
    .expect("valid signature must succeed");

    assert!(path.is_file());
    assert_eq!(path.parent(), Some(tmp_dir.path()));
    let fname = path.file_name().unwrap().to_str().unwrap();
    assert!(fname.starts_with("yt-browser-update-") && fname.ends_with(".exe"));
    assert_eq!(std::fs::read(&path).unwrap(), TEST_PAYLOAD);
    let _ = srv.join();
}

/// UPD-08: 1 バイト改ざん失敗および失敗時一時ファイル自動削除の検証。
#[tokio::test]
async fn upd_08_tampered_payload_fails_and_deletes_temp_file() {
    let http = HttpClients::new().expect("HttpClients::new");
    let tmp_dir = tempfile::tempdir().expect("tempdir");

    let mut tampered = TEST_PAYLOAD.to_vec();
    tampered[0] ^= 0x01; // 1 バイト改ざん

    let (port, srv) = spawn_mock_http_server(vec![http_200(&tampered)]);
    let update = AvailableUpdate {
        version: "0.15.0".to_string(),
        url: format!("http://127.0.0.1:{port}/yt-browser_0.15.0_x64-setup.exe"),
        signature: A8_SIG_015_B64.to_string(),
        notes: String::new(),
    };

    let err = download_and_verify_installer_with_config(
        &http,
        &update,
        &[A8_TEST_PUB_B64],
        UrlPolicy::LoopbackTestOnly { allowed_port: port },
        tmp_dir.path(),
        MAX_REDIRECTS,
        MAX_INSTALLER_BYTES,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, UpdaterError::SignatureVerificationFailed(_)));

    // 一時ディレクトリにファイルが 1 つも残っていないこと（完全フェイルクローズ）
    let remaining: Vec<_> = std::fs::read_dir(tmp_dir.path()).unwrap().collect();
    assert!(
        remaining.is_empty(),
        "署名失敗時に一時ファイルが残留してはならない: {remaining:?}"
    );
    let _ = srv.join();
}

/// UPD-09: インストーラサイズ上限超過拒否および失敗時一時ファイル自動削除の検証。
#[tokio::test]
async fn upd_09_oversized_installer_fails_and_deletes_temp_file() {
    let http = HttpClients::new().expect("HttpClients::new");
    let tmp_dir = tempfile::tempdir().expect("tempdir");

    // Content-Length なしの chunked で上限 3 バイトを超える 4 バイトを送出
    let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\nte\r\n2\r\nst\r\n0\r\n\r\n".to_vec();
    let (port, srv) = spawn_mock_http_server(vec![chunked]);
    let update = AvailableUpdate {
        version: "0.15.0".to_string(),
        url: format!("http://127.0.0.1:{port}/yt-browser_0.15.0_x64-setup.exe"),
        signature: A8_SIG_015_B64.to_string(),
        notes: String::new(),
    };

    let err = download_and_verify_installer_with_config(
        &http,
        &update,
        &[A8_TEST_PUB_B64],
        UrlPolicy::LoopbackTestOnly { allowed_port: port },
        tmp_dir.path(),
        MAX_REDIRECTS,
        3, // 上限 3 バイト
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, UpdaterError::ResponseTooLarge { limit: 3 }));

    let remaining: Vec<_> = std::fs::read_dir(tmp_dir.path()).unwrap().collect();
    assert!(
        remaining.is_empty(),
        "サイズ超過時に一時ファイルが残留してはならない: {remaining:?}"
    );
    let _ = srv.join();
}

/// UPD-10: 鍵 ID 不一致・非 200 応答・Base64 不正パディング拒否。
#[tokio::test]
async fn upd_10_key_id_mismatch_http_error_and_base64_strictness() {
    let http = HttpClients::new().expect("HttpClients::new");
    let sig_b64 = test_sig_b64();
    let tmp_dir = tempfile::tempdir().expect("tempdir");

    // 本番公開鍵リングに対してテスト鍵の署名 → ダウンロード前に即フェイルクローズ
    let update = AvailableUpdate {
        version: "0.15.0".to_string(),
        url: "http://127.0.0.1:9/yt-browser_0.15.0_x64-setup.exe".to_string(),
        signature: sig_b64.clone(),
        notes: String::new(),
    };
    let err = download_and_verify_installer_with_config(
        &http,
        &update,
        EMBEDDED_PUBKEYS,
        UrlPolicy::LoopbackTestOnly { allowed_port: 9 },
        tmp_dir.path(),
        MAX_REDIRECTS,
        MAX_INSTALLER_BYTES,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, UpdaterError::SignatureVerificationFailed(_)));
    assert!(std::fs::read_dir(tmp_dir.path()).unwrap().next().is_none());

    // HTTP 404 → HttpStatus(404) かつ一時ファイル未作成
    let (port, srv) = spawn_mock_http_server(vec![
        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
    ]);
    let update_404 = AvailableUpdate {
        version: "0.15.0".to_string(),
        url: format!("http://127.0.0.1:{port}/yt-browser_0.15.0_x64-setup.exe"),
        signature: A8_SIG_015_B64.to_string(),
        notes: String::new(),
    };
    let err = download_and_verify_installer_with_config(
        &http,
        &update_404,
        &[A8_TEST_PUB_B64],
        UrlPolicy::LoopbackTestOnly { allowed_port: port },
        tmp_dir.path(),
        MAX_REDIRECTS,
        MAX_INSTALLER_BYTES,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, UpdaterError::HttpStatus(404)));
    assert!(std::fs::read_dir(tmp_dir.path()).unwrap().next().is_none());
    let _ = srv.join();

    // Base64 の厳格デコード検証（非ゼロ余りビット・不正文字・不正長を拒否）
    assert_eq!(decode_base64_standard("dGVzdA==").unwrap(), b"test");
    assert!(decode_base64_standard("dGVzdB==").is_err()); // 余りビット非ゼロ
    assert!(decode_base64_standard("abc").is_err()); // 4 の倍数でない
    assert!(decode_base64_standard("====").is_err()); // 先頭パディング
}

/// UPD-11: `scripts/sign_minisign.ps1`（minisign 0.12）が生成したパスワードあり・なし双方の
/// Base64 `.sig` 出力の暗号検証互換性と、`trusted_comment` ファイル名一致時の通過・不一致時の拒否を検証する。
#[tokio::test]
async fn upd_11_sign_minisign_ps1_vectors_passworded_and_passwordless_verify() {
    let http = HttpClients::new().expect("HttpClients::new");
    let payload = b"hello";

    // 1. パスワード保護付き minisign 鍵ペア（Base64 秘密鍵経由、file:hello.bin）で生成した .sig
    const PW_PUB_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXkgOTQ5RjYwOTVBNThFMDYzOQ0KUldRNUJvNmxsV0NmbEFvSHdZbUZObHRnWVNsTE5rTVVLZ2xqQ2YrK1duclBGTHNWeXlJdXdNR1ENCg==";
    const PW_SIG_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIG1pbmlzaWduIHNlY3JldCBrZXkKUlVRNUJvNmxsV0NmbE01SVlpaU9SeVFCazdXdU4vRHZPa3crQnlzSzNrUTZuTFY1L0VFMmFBWVV4WFYrWTdGak5wMVBWQTJJRXhoUjl3ajhJVW5KeitmNXRGbkE0Qjg4YUFrPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk2NzQyMjM0CWZpbGU6aGVsbG8uYmluCWhhc2hlZApSS3ZwR0E5dVAxZW82TWRYNHMzTUE3MDNKTGhUeXRvUHB6U1A5bGhTU29EWGMwRlQ1UTRoWWVmekdGQ1ptZUJrdXEyalZCNCtldytVMzR0V3BRU2dCZz09Cg==";

    // 2. パスワードなし minisign 鍵ペア（-W、Base64 秘密鍵経由、file:hello.bin）で生成した .sig
    const NOPW_PUB_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXkgNTNBNDYxQjVFNkI5MDNDNA0KUldURUE3bm10V0drVStiSjVqVjAvTjkrV2hhR25zZmJZUGtYa0laZm9mdThmYU1aV1ExUDl5UWENCg==";
    const NOPW_SIG_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIG1pbmlzaWduIHNlY3JldCBrZXkKUlVURUE3bm10V0drVTlZcnd3SWE1QkZJZGhnWWZlRnY0VHZIYU5SQm9GUG1hOGdJYS9zSG1wQTM2K1p0REhQcGxCNndGWDlZN2RJQ2pUNFZuYThzUVRCdy9weXNPNEVpemdvPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk2NzQyMjM1CWZpbGU6aGVsbG8uYmluCWhhc2hlZAp2UkNkUW9HOW1nWGx3OVNkblRFUENMOEp1dmkrTGlTbVZ1UjFoQTEzT0U1T3NGbTJnZnNSVVFpMFJkUjN1SUNiMVFETGJpcStRODcxWGZaamtGeXJDQT09Cg==";

    for (label, pub_b64, sig_b64) in [
        ("passworded", PW_PUB_B64, PW_SIG_B64),
        ("passwordless", NOPW_PUB_B64, NOPW_SIG_B64),
    ] {
        // minisign 0.12（-H）の暗号署名・file:<name> 抽出自体は通ることを確認
        let pks = decode_pubkey_ring(&[pub_b64]).unwrap();
        let sig = decode_signature(sig_b64).unwrap();
        let mut verifier = pks[0].verify_stream(&sig).unwrap();
        verifier.update(payload);
        verifier
            .finalize()
            .unwrap_or_else(|e| panic!("{label} ベクタの署名検証に失敗: {e}"));
        assert_eq!(
            extract_trusted_comment_filename(sig.trusted_comment()).unwrap(),
            "hello.bin"
        );

        // ただしインストーラ名が yt-browser_0.15.0_x64-setup.exe と不一致のためダウンロード通信前に A-8 で拒否される
        let tmp_dir = tempfile::tempdir().expect("tempdir");
        let update = AvailableUpdate {
            version: "0.15.0".to_string(),
            url: "http://127.0.0.1:9/yt-browser_0.15.0_x64-setup.exe".to_string(),
            signature: sig_b64.to_string(),
            notes: String::new(),
        };
        let err = download_and_verify_installer_with_config(
            &http,
            &update,
            &[EMBEDDED_PUBKEYS[0], pub_b64],
            UrlPolicy::LoopbackTestOnly { allowed_port: 9 },
            tmp_dir.path(),
            MAX_REDIRECTS,
            MAX_INSTALLER_BYTES,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, UpdaterError::SignatureVerificationFailed(_)),
            "{label} 不一致拒否エラーが想定外: {err}"
        );
        assert!(std::fs::read_dir(tmp_dir.path()).unwrap().next().is_none());
    }

    // `sign_minisign.ps1` 同一形式（\thashed）かつ期待ファイル名一致のベクタは通過する
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let (port, srv) = spawn_mock_http_server(vec![http_200(TEST_PAYLOAD)]);
    let update = AvailableUpdate {
        version: "0.15.0".to_string(),
        url: format!("http://127.0.0.1:{port}/yt-browser_0.15.0_x64-setup.exe"),
        signature: A8_SIG_015_B64.to_string(),
        notes: String::new(),
    };
    let verified_path = download_and_verify_installer_with_config(
        &http,
        &update,
        &[EMBEDDED_PUBKEYS[0], A8_TEST_PUB_B64],
        UrlPolicy::LoopbackTestOnly { allowed_port: port },
        tmp_dir.path(),
        MAX_REDIRECTS,
        MAX_INSTALLER_BYTES,
        Duration::from_secs(5),
    )
    .await
    .expect("aligned minisign vector must succeed");
    assert_eq!(std::fs::read(&verified_path).unwrap(), TEST_PAYLOAD);
    let _ = srv.join();
}

/// UPD-12 (A-8): `trusted_comment` の `file:<name>` 不一致（旧版ロールバック・任意ファイル名・欠如）
/// および `update.url` 末尾ファイル名不一致を `check_update_with_config` と
/// `download_and_verify_installer_with_config` 双方で通信前にフェイルクローズ拒否することを検証する。
#[tokio::test]
async fn upd_12_rejects_trusted_comment_and_url_filename_mismatch() {
    let http = HttpClients::new().expect("HttpClients::new");
    let pubkey_b64 = test_pubkey_b64();
    let sig_b64 = test_sig_b64();

    // 1. 署名内の file: が 0.14.0 なのに version=0.15.0（旧署名済みバイナリへのロールバック攻撃）
    // 2. 署名内の file: が "test"（別ファイル名）
    // 3. trusted_comment に file: トークン自体がない
    for (label, pk, sig) in [
        ("rollback-0.14.0", A8_TEST_PUB_B64, A8_SIG_014_B64),
        ("arbitrary-file-test", pubkey_b64.as_str(), sig_b64.as_str()),
        ("missing-file-token", A8_TEST_PUB_B64, A8_SIG_NO_FILE_B64),
    ] {
        // 1a. download_and_verify_installer_with_config: 接続先 127.0.0.1:9 へ通信する前に拒否
        let tmp_dir = tempfile::tempdir().expect("tempdir");
        let update = AvailableUpdate {
            version: "0.15.0".to_string(),
            url: "http://127.0.0.1:9/yt-browser_0.15.0_x64-setup.exe".to_string(),
            signature: sig.to_string(),
            notes: String::new(),
        };
        let err = download_and_verify_installer_with_config(
            &http,
            &update,
            &[pk],
            UrlPolicy::LoopbackTestOnly { allowed_port: 9 },
            tmp_dir.path(),
            MAX_REDIRECTS,
            MAX_INSTALLER_BYTES,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, UpdaterError::SignatureVerificationFailed(_)),
            "{label} (download): expected SignatureVerificationFailed, got {err}"
        );
        assert!(
            std::fs::read_dir(tmp_dir.path()).unwrap().next().is_none(),
            "{label}: 一時ファイルが削除されるべき"
        );

        // 1b. check_update_with_config: 不正・ロールバック候補の時点で更新通知を出さず拒否
        let (port, srv) = {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().unwrap().port();
            let sig_owned = sig.to_string();
            let handle = thread::spawn(move || {
                let manifest = serde_json::json!({
                    "version": "0.15.0",
                    "platforms": {
                        "windows-x86_64": {
                            "url": format!("http://127.0.0.1:{port}/yt-browser_0.15.0_x64-setup.exe"),
                            "signature": sig_owned
                        }
                    }
                })
                .to_string();
                if let Ok((mut s, _)) = listener.accept() {
                    let mut b = [0u8; 2048];
                    let _ = s.read(&mut b);
                    let _ = s.write_all(&http_200(manifest.as_bytes()));
                }
            });
            (port, handle)
        };
        let err = check_update_with_config(
            &http,
            &format!("http://127.0.0.1:{port}/latest.json"),
            "0.14.0",
            &[pk],
            UrlPolicy::LoopbackTestOnly { allowed_port: port },
            MAX_REDIRECTS,
            MAX_MANIFEST_BYTES,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, UpdaterError::SignatureVerificationFailed(_)),
            "{label} (check_update): expected SignatureVerificationFailed, got {err}"
        );
        let _ = srv.join();
    }

    // 4. update.url 末尾ファイル名が version と不一致ならダウンロード前・check_update 双方で拒否
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let update_bad_url = AvailableUpdate {
        version: "0.15.0".to_string(),
        url: "http://127.0.0.1:9/yt-browser_0.14.0_x64-setup.exe".to_string(),
        signature: A8_SIG_014_B64.to_string(),
        notes: String::new(),
    };
    let err = download_and_verify_installer_with_config(
        &http,
        &update_bad_url,
        &[A8_TEST_PUB_B64],
        UrlPolicy::LoopbackTestOnly { allowed_port: 9 },
        tmp_dir.path(),
        MAX_REDIRECTS,
        MAX_INSTALLER_BYTES,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, UpdaterError::DisallowedUrl(_)));
    assert!(std::fs::read_dir(tmp_dir.path()).unwrap().next().is_none());

    let (port, srv) = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let manifest = serde_json::json!({
                "version": "0.15.0",
                "platforms": {
                    "windows-x86_64": {
                        "url": format!("http://127.0.0.1:{port}/yt-browser_0.14.0_x64-setup.exe"),
                        "signature": A8_SIG_014_B64
                    }
                }
            })
            .to_string();
            if let Ok((mut s, _)) = listener.accept() {
                let mut b = [0u8; 2048];
                let _ = s.read(&mut b);
                let _ = s.write_all(&http_200(manifest.as_bytes()));
            }
        });
        (port, handle)
    };
    let err = check_update_with_config(
        &http,
        &format!("http://127.0.0.1:{port}/latest.json"),
        "0.14.0",
        &[A8_TEST_PUB_B64],
        UrlPolicy::LoopbackTestOnly { allowed_port: port },
        MAX_REDIRECTS,
        MAX_MANIFEST_BYTES,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, UpdaterError::DisallowedUrl(_)));
    let _ = srv.join();
}
