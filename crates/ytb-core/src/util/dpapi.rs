//! Windows DPAPI を用いたローカル機微設定キーの暗号化・復号ラッパ（Issue #515）。
//!
//! Windows 環境では `CryptProtectData` / `CryptUnprotectData`
//! （`CRYPTPROTECT_UI_FORBIDDEN`、現ログオンユーザープロファイル鍵）で暗号化し、
//! `dpapi:v1:<標準 Base64>` 形式で保存する。
//! 非 Windows 環境では既定実装を平文パススルー（接頭辞なし）とし、
//! `dpapi:v1:` 形式の復元試行は [`SecretProtectError::UnsupportedPlatform`] で拒否する。
//!
//! 秘密情報の一時バッファは [`ZeroizingVec`] および Windows 側の `LocalBlobGuard` で
//! ドロップ時に揮発的ゼロクリアし、ログやエラー文字列には平文・暗号文断片を含めない。

use std::sync::atomic::{compiler_fence, Ordering};
use std::sync::Arc;
use thiserror::Error;

/// DPAPI 暗号化形式の識別接頭辞（バージョン 1）。
pub const DPAPI_PREFIX: &str = "dpapi:v1:";

/// 機微設定保護・復号処理のエラー分類。
///
/// ログや診断出力への秘密情報漏えいを防ぐため、いずれのバリアントも
/// 平文・暗号文・部分文字列を保持しない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SecretProtectError {
    #[error("入力長が u32 の上限を超えています")]
    InputTooLarge,
    #[error("暗号文の形式が不正です")]
    InvalidFormat,
    #[error("暗号文の Base64 デコードに失敗しました")]
    InvalidBase64,
    #[error("復号結果が不正な UTF-8 です")]
    InvalidUtf8,
    #[error("DPAPI 操作に失敗しました (win32_error={0})")]
    Platform(u32),
    #[error("この OS では DPAPI 暗号文を復号できません")]
    UnsupportedPlatform,
    #[error("機微設定保護プロバイダの処理に失敗しました")]
    Provider,
}

impl SecretProtectError {
    /// 警告ログ出力用の安定したエラー分類文字列を返す。
    pub const fn kind(self) -> &'static str {
        match self {
            Self::InputTooLarge => "input_too_large",
            Self::InvalidFormat => "invalid_format",
            Self::InvalidBase64 => "invalid_base64",
            Self::InvalidUtf8 => "invalid_utf8",
            Self::Platform(_) => "platform",
            Self::UnsupportedPlatform => "unsupported_platform",
            Self::Provider => "provider",
        }
    }
}

/// 機微設定値を永続化形式へ保護・復元する差し替え可能なプロバイダ。
pub trait SecretProtector: Send + Sync {
    /// 平文を永続化形式へ変換する。
    ///
    /// Windows 既定実装は `dpapi:v1:<base64>` 形式を返す。
    /// 非 Windows 既定実装は接頭辞を付与せず平文をそのまま返す。
    fn seal(&self, plaintext: &str) -> Result<String, SecretProtectError>;

    /// [`DPAPI_PREFIX`] 付き永続化形式から平文へ復号する。
    fn unseal(&self, sealed: &str) -> Result<String, SecretProtectError>;
}

/// 実行環境の既定 [`SecretProtector`] 実装。
#[derive(Debug, Default, Clone, Copy)]
pub struct PlatformSecretProtector;

/// 実行環境の既定 [`SecretProtector`] を返す。
pub fn default_secret_protector() -> Arc<dyn SecretProtector> {
    Arc::new(PlatformSecretProtector)
}

#[cfg(windows)]
impl SecretProtector for PlatformSecretProtector {
    fn seal(&self, plaintext: &str) -> Result<String, SecretProtectError> {
        let mut input = ZeroizingVec(plaintext.as_bytes().to_vec());
        let out_guard = win_impl::crypt_protect(&mut input.0)?;
        let encoded = base64_encode(out_guard.as_slice());
        Ok(format!("{DPAPI_PREFIX}{encoded}"))
    }

    fn unseal(&self, sealed: &str) -> Result<String, SecretProtectError> {
        let encoded = sealed
            .strip_prefix(DPAPI_PREFIX)
            .ok_or(SecretProtectError::InvalidFormat)?;
        let mut cipher = ZeroizingVec(base64_decode_strict(encoded)?);
        if cipher.0.is_empty() {
            return Err(SecretProtectError::InvalidFormat);
        }
        let out_guard = win_impl::crypt_unprotect(&mut cipher.0)?;
        std::str::from_utf8(out_guard.as_slice())
            .map(str::to_owned)
            .map_err(|_| SecretProtectError::InvalidUtf8)
    }
}

#[cfg(not(windows))]
impl SecretProtector for PlatformSecretProtector {
    fn seal(&self, plaintext: &str) -> Result<String, SecretProtectError> {
        Ok(plaintext.to_string())
    }

    fn unseal(&self, sealed: &str) -> Result<String, SecretProtectError> {
        if !sealed.starts_with(DPAPI_PREFIX) {
            return Err(SecretProtectError::InvalidFormat);
        }
        Err(SecretProtectError::UnsupportedPlatform)
    }
}

/// 最適化除去を防ぎながら生バイト領域を 0 で上書きする。
///
/// # Safety
///
/// 呼び出し元は、`len == 0` でない限り、`ptr` が有効で排他的に書き込み可能な
/// 連続 `len` バイト領域を指していることを保証しなければならない。
unsafe fn zeroize_raw(ptr: *mut u8, len: usize) {
    if len == 0 {
        return;
    }
    // SAFETY: 呼び出し元が保証する有効な排他書き込み領域 `ptr..ptr+len` へ
    // 1 バイトずつ揮発書き込みし、コンパイラによる最適化除去を抑止する。
    unsafe {
        for i in 0..len {
            std::ptr::write_volatile(ptr.add(i), 0u8);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// スライスの内容を揮発的にゼロクリアする。
fn zeroize_slice(buf: &mut [u8]) {
    if buf.is_empty() {
        return;
    }
    let len = buf.len();
    let ptr = buf.as_mut_ptr();
    // SAFETY: `ptr` は `&mut [u8]` が排他借用する有効な `len` バイト領域の先頭を指す。
    unsafe {
        zeroize_raw(ptr, len);
    }
}

/// ドロップ時に保持バッファを揮発的ゼロクリアするラッパ。
struct ZeroizingVec(Vec<u8>);

impl Drop for ZeroizingVec {
    fn drop(&mut self) {
        zeroize_slice(&mut self.0);
    }
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// RFC 4648 標準 Base64 へエンコードする（`=` パディングあり）。
pub fn base64_encode(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let out_len = input.len().div_ceil(3) * 4;
    let mut out = Vec::with_capacity(out_len);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);

        out.push(B64_TABLE[(b0 >> 2) as usize]);
        out.push(B64_TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize]);
        if chunk.len() > 1 {
            out.push(B64_TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize]);
        } else {
            out.push(b'=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(b2 & 0x3f) as usize]);
        } else {
            out.push(b'=');
        }
    }
    String::from_utf8(out).expect("標準 Base64 出力は常に有効な ASCII")
}

fn decode_b64_value(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// RFC 4648 標準 Base64 を厳格デコードする。
///
/// 空白・不正文字・非正規パディング・途中パディング・長さ不正をすべて拒否し、
/// 失敗時は途中まで展開したバッファも揮発的ゼロクリアしてから戻る。
pub fn base64_decode_strict(input: &str) -> Result<Vec<u8>, SecretProtectError> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let bytes = input.as_bytes();
    let (chunks, rest) = bytes.as_chunks::<4>();
    if !rest.is_empty() {
        return Err(SecretProtectError::InvalidBase64);
    }
    let chunk_count = chunks.len();
    let mut out = ZeroizingVec(Vec::with_capacity(chunk_count * 3));
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == chunk_count;
        let v0 = decode_b64_value(chunk[0]).ok_or(SecretProtectError::InvalidBase64)?;
        let v1 = decode_b64_value(chunk[1]).ok_or(SecretProtectError::InvalidBase64)?;

        match (chunk[2], chunk[3]) {
            (b'=', b'=') => {
                if !is_last || (v1 & 0x0f) != 0 {
                    return Err(SecretProtectError::InvalidBase64);
                }
                out.0.push((v0 << 2) | (v1 >> 4));
            }
            (c2, b'=') => {
                if !is_last {
                    return Err(SecretProtectError::InvalidBase64);
                }
                let v2 = decode_b64_value(c2).ok_or(SecretProtectError::InvalidBase64)?;
                if (v2 & 0x03) != 0 {
                    return Err(SecretProtectError::InvalidBase64);
                }
                out.0.push((v0 << 2) | (v1 >> 4));
                out.0.push((v1 << 4) | (v2 >> 2));
            }
            (c2, c3) => {
                let v2 = decode_b64_value(c2).ok_or(SecretProtectError::InvalidBase64)?;
                let v3 = decode_b64_value(c3).ok_or(SecretProtectError::InvalidBase64)?;
                out.0.push((v0 << 2) | (v1 >> 4));
                out.0.push((v1 << 4) | (v2 >> 2));
                out.0.push((v2 << 6) | v3);
            }
        }
    }
    Ok(std::mem::take(&mut out.0))
}

#[cfg(windows)]
mod win_impl {
    use super::{zeroize_raw, SecretProtectError};
    use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    /// Win32 DPAPI が `LocalAlloc` で割り当てた `CRYPT_INTEGER_BLOB` の所有ガード。
    ///
    /// ドロップ時に中身を揮発的ゼロクリアしてから `LocalFree` を 1 回だけ呼ぶ。
    pub(super) struct LocalBlobGuard(CRYPT_INTEGER_BLOB);

    impl LocalBlobGuard {
        fn empty() -> Self {
            Self(CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: std::ptr::null_mut(),
            })
        }

        pub(super) fn as_slice(&self) -> &[u8] {
            if self.0.cbData == 0 || self.0.pbData.is_null() {
                return &[];
            }
            let len = self.0.cbData as usize;
            // SAFETY: DPAPI API が成功時に返した `pbData` から `cbData` バイトは有効な領域であり、
            // `&self` 借用中は `Drop` によるゼロクリアと解放が発生しない。
            unsafe { std::slice::from_raw_parts(self.0.pbData, len) }
        }
    }

    impl Drop for LocalBlobGuard {
        fn drop(&mut self) {
            if !self.0.pbData.is_null() {
                let len = self.0.cbData as usize;
                if len > 0 {
                    // SAFETY: DPAPI 出力バッファ `pbData` の先頭 `cbData` バイトは
                    // 本ガードが単独所有しており、解放直前に揮発的ゼロクリアできる。
                    unsafe {
                        zeroize_raw(self.0.pbData, len);
                    }
                }
                // SAFETY: `self.0.pbData` は `CryptProtectData` / `CryptUnprotectData` が
                // `LocalAlloc` で割り当てた非 NULL ポインタであり、ここで 1 回だけ `LocalFree` する。
                // 解放後に NULL クリアして二重解放を構造的に防ぐ。
                unsafe {
                    let _ = LocalFree(self.0.pbData.cast());
                }
                self.0.pbData = std::ptr::null_mut();
                self.0.cbData = 0;
            }
        }
    }

    fn make_input_blob(data: &mut [u8]) -> Result<CRYPT_INTEGER_BLOB, SecretProtectError> {
        let len = u32::try_from(data.len()).map_err(|_| SecretProtectError::InputTooLarge)?;
        // DPAPI は `pbData` が NULL だと長さ 0 でも ERROR_INVALID_PARAMETER を返すため、
        // 空スライスでも非 NULL（読み取り 0 バイト）の `as_mut_ptr()` を渡す。
        Ok(CRYPT_INTEGER_BLOB {
            cbData: len,
            pbData: data.as_mut_ptr(),
        })
    }

    pub(super) fn crypt_protect(input: &mut [u8]) -> Result<LocalBlobGuard, SecretProtectError> {
        let blob_in = make_input_blob(input)?;
        let mut out_guard = LocalBlobGuard::empty();
        // SAFETY: `blob_in` は `input` スライスの生存期間中有効な入力記述子であり、
        // `out_guard.0` は書き込み可能な出力 `CRYPT_INTEGER_BLOB`。
        // `CRYPTPROTECT_UI_FORBIDDEN` 指定により UI プロンプトを出さず現ログオンユーザー鍵で保護する。
        // 成功時に割り当てられた出力バッファの所有権は `out_guard` が受け取り、`Drop` で解放される。
        let ok = unsafe {
            CryptProtectData(
                &blob_in,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_guard.0,
            )
        };
        if ok == 0 {
            // SAFETY: 直前の `CryptProtectData` 失敗時の Win32 エラーコード取得のみで副作用はない。
            let err = unsafe { GetLastError() };
            return Err(SecretProtectError::Platform(err));
        }
        Ok(out_guard)
    }

    pub(super) fn crypt_unprotect(input: &mut [u8]) -> Result<LocalBlobGuard, SecretProtectError> {
        let blob_in = make_input_blob(input)?;
        let mut out_guard = LocalBlobGuard::empty();
        // SAFETY: `blob_in` は `input` スライスの生存期間中有効な入力記述子であり、
        // `out_guard.0` は書き込み可能な出力 `CRYPT_INTEGER_BLOB`。
        // `ppszdatadescr` を NULL として説明文字列の不要な割り当てを避け、
        // `CRYPTPROTECT_UI_FORBIDDEN` で UI 抑止する。
        // 成功時の出力バッファ所有権は `out_guard` が受け取り、`Drop` でゼロクリア・解放される。
        let ok = unsafe {
            CryptUnprotectData(
                &blob_in,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_guard.0,
            )
        };
        if ok == 0 {
            // SAFETY: 直前の `CryptUnprotectData` 失敗時の Win32 エラーコード取得のみで副作用はない。
            let err = unsafe { GetLastError() };
            return Err(SecretProtectError::Platform(err));
        }
        Ok(out_guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_rfc4648_vectors_and_roundtrip() {
        let vectors: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
            (&[0xfb, 0xff, 0xfe], "+//+"),
        ];
        for (plain, expected) in vectors {
            let enc = base64_encode(plain);
            assert_eq!(enc, *expected);
            let dec = base64_decode_strict(&enc).expect("valid base64 must decode");
            assert_eq!(dec.as_slice(), *plain);
        }
    }

    #[test]
    fn base64_decode_strict_rejects_invalid_inputs() {
        for bad in [
            "f",
            "fo",
            "foo",
            "Zg=",
            "Zg=A",
            "=AAA",
            "A=AA",
            "====",
            "Zg==Zm9v",
            "Zm8=Zm9v",
            "Zh==", // 非正規パディングビット（下位 4 ビットが非 0）
            "Zm9=", // 非正規パディングビット（下位 2 ビットが非 0）
            " Zm9v",
            "Zm9v ",
            "Zm9v\n",
            "Zm\t9v",
            "ab-_",
            "ab$$",
            "あいうえ",
        ] {
            assert_eq!(
                base64_decode_strict(bad),
                Err(SecretProtectError::InvalidBase64),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn zeroize_slice_clears_all_bytes() {
        let mut buf = vec![0xaa, 0x55, 0xff, 0x01];
        zeroize_slice(&mut buf);
        assert!(buf.iter().all(|&b| b == 0));

        let mut empty: Vec<u8> = Vec::new();
        zeroize_slice(&mut empty);
        assert!(empty.is_empty());
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_default_protector_passthrough_and_rejects_dpapi_prefix() {
        let protector = PlatformSecretProtector;
        assert_eq!(protector.seal("plain-key").unwrap(), "plain-key");
        assert_eq!(
            protector.unseal("dpapi:v1:Zm9v"),
            Err(SecretProtectError::UnsupportedPlatform)
        );
        assert_eq!(
            protector.unseal("plain-key"),
            Err(SecretProtectError::InvalidFormat)
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_dpapi_roundtrip_and_invalid_ciphertext_errors() {
        let protector = PlatformSecretProtector;
        let sample = "AIzaSyDPAPI_UNIT_TEST_VALUE_日本語";
        let sealed = protector.seal(sample).expect("DPAPI seal must succeed");
        assert!(sealed.starts_with(DPAPI_PREFIX));
        assert!(!sealed.contains(sample));
        assert_eq!(
            protector
                .unseal(&sealed)
                .expect("DPAPI unseal must succeed"),
            sample
        );

        let sealed_empty = protector.seal("").expect("DPAPI empty seal must succeed");
        assert!(sealed_empty.starts_with(DPAPI_PREFIX));
        assert_eq!(
            protector
                .unseal(&sealed_empty)
                .expect("DPAPI empty unseal must succeed"),
            ""
        );

        assert_eq!(
            protector.unseal("no-prefix"),
            Err(SecretProtectError::InvalidFormat)
        );
        assert_eq!(
            protector.unseal(DPAPI_PREFIX),
            Err(SecretProtectError::InvalidFormat)
        );
        assert_eq!(
            protector.unseal(&format!("{DPAPI_PREFIX}bad!")),
            Err(SecretProtectError::InvalidBase64)
        );
        assert!(matches!(
            protector.unseal(&format!("{DPAPI_PREFIX}Zm9vYmFy")),
            Err(SecretProtectError::Platform(_))
        ));
    }
}
