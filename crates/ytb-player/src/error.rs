use thiserror::Error;

/// Phase 0 で使う共通エラー。
#[derive(Debug, Error)]
pub enum YtbError {
    #[error("FFmpeg 処理に失敗しました: {0}")]
    Ffmpeg(String),
    #[error("wgpu 描画に失敗しました: {0}")]
    Render(String),
    #[error("入出力に失敗しました: {0}")]
    Io(#[from] std::io::Error),
    #[error("対応していないピクセル形式です: {0}")]
    UnsupportedPixelFormat(String),
    #[error("入力が不正です: {0}")]
    InvalidInput(String),
    #[error("ストリーム解決に失敗しました: {0}")]
    StreamResolution(String),
}

fn contains_http_status_code(lower: &str, code: &str) -> bool {
    let prefixes = [
        "http ",
        "http error ",
        "http/1.0 ",
        "http/1.1 ",
        "http/2 ",
        "status ",
        "status=",
        "status: ",
        "returned ",
        "code ",
    ];
    prefixes.iter().any(|prefix| {
        let mut cursor = 0;
        let pattern = format!("{prefix}{code}");
        while let Some(offset) = lower[cursor..].find(&pattern) {
            let after = cursor + offset + pattern.len();
            let boundary_ok = lower
                .as_bytes()
                .get(after)
                .is_none_or(|byte| !byte.is_ascii_alphanumeric());
            if boundary_ok {
                return true;
            }
            cursor += offset + 1;
        }
        false
    })
}

/// FFmpeg / yt-dlp のエラーが HTTP 403 相当かを判定する。
pub fn is_http_forbidden_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("forbidden")
        || lower.contains("403 forbidden")
        || contains_http_status_code(&lower, "403")
}

/// 同一 URL でのバックオフ再接続を打ち切って URL 再解決へ進むべき確定 HTTP 4xx エラーかを判定する。
pub fn is_permanent_http_client_error_message(message: &str) -> bool {
    if is_http_forbidden_message(message) {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    contains_http_status_code(&lower, "401")
        || lower.contains("401 unauthorized")
        || contains_http_status_code(&lower, "404")
        || lower.contains("404 not found")
        || contains_http_status_code(&lower, "410")
        || lower.contains("410 gone")
        || lower.contains("server returned 4xx")
}

/// `ffmpeg_next::Error` の型から同一 URL 再接続を打ち切るべき確定 HTTP 4xx エラーかを判定する。
pub fn is_permanent_http_ffmpeg_error(error: &ffmpeg_next::Error) -> bool {
    matches!(
        error,
        ffmpeg_next::Error::HttpUnauthorized
            | ffmpeg_next::Error::HttpForbidden
            | ffmpeg_next::Error::HttpNotFound
            | ffmpeg_next::Error::HttpOther4xx
    )
}

impl YtbError {
    pub fn is_http_forbidden(&self) -> bool {
        is_http_forbidden_message(&self.to_string())
    }
}

impl From<ffmpeg_next::Error> for YtbError {
    fn from(value: ffmpeg_next::Error) -> Self {
        Self::Ffmpeg(value.to_string())
    }
}

pub(crate) fn redact_ytdl_sensitive_text(text: &str) -> String {
    redact_key_values(&redact_bearer_tokens(&redact_url_userinfo(text)))
}

/// 診断テキストから署名付き URL クエリと機微情報をマスクする。
pub(crate) fn redact_manifest_error_text(text: &str) -> String {
    let mut masked_urls = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let Some(rel_scheme) = text[cursor..].find("://") else {
            masked_urls.push_str(&text[cursor..]);
            break;
        };
        let scheme_end = cursor + rel_scheme + 3;
        masked_urls.push_str(&text[cursor..scheme_end]);
        let url_end = text[scheme_end..]
            .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ')' | ']' | '}' | '>'))
            .map_or(text.len(), |off| scheme_end + off);
        let rest = &text[scheme_end..url_end];
        if let Some(q) = rest.find('?') {
            masked_urls.push_str(&rest[..q]);
            masked_urls.push_str("?<redacted>");
        } else {
            masked_urls.push_str(rest);
        }
        cursor = url_end;
    }
    redact_ytdl_sensitive_text(&masked_urls)
}

fn redact_url_userinfo(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let Some(relative_scheme_end) = text[cursor..].find("://") else {
            output.push_str(&text[cursor..]);
            break;
        };
        let scheme_end = cursor + relative_scheme_end;
        let authority_start = scheme_end + 3;
        output.push_str(&text[cursor..authority_start]);
        let authority_end = text[authority_start..]
            .find(|character: char| {
                character == '/'
                    || character.is_whitespace()
                    || matches!(character, '\'' | '"' | ')' | ']' | '}')
            })
            .map_or(text.len(), |offset| authority_start + offset);
        let authority = &text[authority_start..authority_end];
        if let Some(at_offset) = authority.find('@') {
            if let Some(colon_offset) = authority[..at_offset].find(':') {
                output.push_str(&authority[..=colon_offset]);
                output.push_str("<redacted>");
                output.push_str(&authority[at_offset..]);
            } else {
                output.push_str(authority);
            }
        } else {
            output.push_str(authority);
        }
        cursor = authority_end;
    }
    output
}

fn redact_bearer_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let is_start = index == 0
            || !(bytes[index - 1].is_ascii_alphanumeric()
                || bytes[index - 1] == b'_'
                || bytes[index - 1] == b'-');
        if is_start
            && text[index..]
                .get(..6)
                .is_some_and(|word| word.eq_ignore_ascii_case("bearer"))
            && bytes
                .get(index + 6)
                .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
        {
            output.push_str(&text[index..index + 7]);
            index += 7;
            while index < text.len() && matches!(bytes[index], b' ' | b'\t') {
                output.push(' ');
                index += 1;
            }
            while index < text.len()
                && !matches!(
                    bytes[index],
                    b' ' | b'\t' | b'\r' | b'\n' | b',' | b';' | b'\'' | b'"' | b'}' | b']'
                )
            {
                index += 1;
            }
            output.push_str("<redacted>");
            continue;
        }
        let Some(character) = text[index..].chars().next() else {
            break;
        };
        output.push(character);
        index += character.len_utf8();
    }
    output
}

fn redact_key_values(text: &str) -> String {
    const SENSITIVE_EQUALS_PARTS: &[&str] = &[
        "token",
        "cookie",
        "authorization",
        "auth",
        "secret",
        "password",
        "signature",
        "session",
    ];
    const SENSITIVE_EQUALS_KEYS: &[&str] = &[
        "auth",
        "sid",
        "hsid",
        "ssid",
        "apisid",
        "sapisid",
        "login_info",
        "__secure-1psid",
        "__secure-3psid",
        "api_key",
        "api-key",
        "apikey",
        "x-api-key",
    ];
    const SENSITIVE_HEADER_KEYS: &[&str] = &[
        "cookie",
        "set-cookie",
        "authorization",
        "proxy-authorization",
        "x-api-key",
        "api-key",
    ];
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let key_start = index;
        let quoted_key = matches!(bytes[index], b'\'' | b'"');
        if quoted_key {
            index += 1;
        }
        let word_start = index;
        while index < text.len()
            && (bytes[index].is_ascii_alphanumeric()
                || bytes[index] == b'_'
                || bytes[index] == b'-')
        {
            index += 1;
        }
        let word_end = index;
        if quoted_key && index < text.len() && bytes[index] == bytes[key_start] {
            index += 1;
        }
        let mut separator_end = index;
        while separator_end < text.len() && matches!(bytes[separator_end], b' ' | b'\t') {
            separator_end += 1;
        }
        let bounded_before = key_start == 0
            || !(bytes[key_start - 1].is_ascii_alphanumeric()
                || bytes[key_start - 1] == b'_'
                || bytes[key_start - 1] == b'-');
        if word_start < word_end
            && bounded_before
            && separator_end < text.len()
            && matches!(bytes[separator_end], b'=' | b':')
        {
            let key = text[word_start..word_end].to_ascii_lowercase();
            let separator = bytes[separator_end];
            let sensitive = if separator == b'=' {
                SENSITIVE_EQUALS_KEYS.contains(&key.as_str())
                    || SENSITIVE_EQUALS_PARTS.iter().any(|part| key.contains(part))
            } else {
                SENSITIVE_HEADER_KEYS.contains(&key.as_str())
            };
            if sensitive {
                output.push_str(&text[key_start..=separator_end]);
                index = separator_end + 1;
                while index < text.len() && matches!(bytes[index], b' ' | b'\t') {
                    output.push(' ');
                    index += 1;
                }
                if index < text.len() && matches!(bytes[index], b'\'' | b'"') {
                    let quote = bytes[index];
                    output.push(quote as char);
                    index += 1;
                    while index < text.len() {
                        if bytes[index] == b'\\' && index + 1 < text.len() {
                            index += 2;
                            continue;
                        }
                        if bytes[index] == quote {
                            break;
                        }
                        index += 1;
                    }
                    output.push_str("<redacted>");
                    if index < text.len() && bytes[index] == quote {
                        output.push(quote as char);
                        index += 1;
                    }
                } else {
                    while index < text.len()
                        && if separator == b':' {
                            !matches!(bytes[index], b'\r' | b'\n')
                        } else {
                            !matches!(
                                bytes[index],
                                b' ' | b'\t'
                                    | b'\r'
                                    | b'\n'
                                    | b'&'
                                    | b','
                                    | b';'
                                    | b'\''
                                    | b'"'
                                    | b'}'
                                    | b']'
                                    | b')'
                            )
                        }
                    {
                        index += 1;
                    }
                    output.push_str("<redacted>");
                }
                continue;
            }
        }
        index = key_start;
        let Some(character) = text[index..].chars().next() else {
            break;
        };
        output.push(character);
        index += character.len_utf8();
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn i474_p1_02_permanent_http_client_error_detection_matches_4xx_and_rejects_bare_numbers() {
        // 境界内（確定 4xx として即時バックオフ打ち切り対象）
        assert!(is_http_forbidden_message("HTTP 403 Forbidden"));
        assert!(is_http_forbidden_message("Server returned 403 Forbidden"));
        assert!(is_http_forbidden_message("HTTP error 403"));
        assert!(is_permanent_http_client_error_message("HTTP 403 Forbidden"));
        assert!(is_permanent_http_client_error_message(
            "Server returned 401 Unauthorized"
        ));
        assert!(is_permanent_http_client_error_message(
            "HTTP Error 404: Not Found"
        ));
        assert!(is_permanent_http_client_error_message("HTTP 410 Gone"));
        assert!(is_permanent_http_client_error_message(
            "Server returned 4XX Client Error, but not one of 40{0,1,3,4}"
        ));

        // 境界外（3 桁数字単体や一時障害は誤判定しない）
        assert!(!is_http_forbidden_message("seek failed at frame 403"));
        assert!(!is_http_forbidden_message("port 4030 connection reset"));
        assert!(!is_permanent_http_client_error_message(
            "frame 404 decode error"
        ));
        assert!(!is_permanent_http_client_error_message("offset 4100 bytes"));
        assert!(!is_permanent_http_client_error_message(
            "HTTP 503 Service Unavailable"
        ));
        assert!(!is_permanent_http_client_error_message(
            "connection reset by peer"
        ));
        assert!(!is_permanent_http_client_error_message(
            "local file not found"
        ));
    }

    #[test]
    fn i474_p1_03_permanent_http_ffmpeg_error_variants() {
        assert!(is_permanent_http_ffmpeg_error(
            &ffmpeg_next::Error::HttpUnauthorized
        ));
        assert!(is_permanent_http_ffmpeg_error(
            &ffmpeg_next::Error::HttpForbidden
        ));
        assert!(is_permanent_http_ffmpeg_error(
            &ffmpeg_next::Error::HttpNotFound
        ));
        assert!(is_permanent_http_ffmpeg_error(
            &ffmpeg_next::Error::HttpOther4xx
        ));
        assert!(!is_permanent_http_ffmpeg_error(
            &ffmpeg_next::Error::HttpServerError
        ));
        assert!(!is_permanent_http_ffmpeg_error(&ffmpeg_next::Error::Eof));
    }

    #[test]
    fn i474_p1_04_redact_manifest_error_text_masks_signed_url_and_bearer() {
        let fake_sig = ["SIG", "VALUE", "12345"].concat();
        let fake_bearer = ["Bearer ", "tok_", "secret_", "999"].concat();
        let raw = format!(
            "open failed for https://rr1.googlevideo.com/videoplayback?expire=1&sig={fake_sig} Authorization: {fake_bearer}"
        );
        let redacted = redact_manifest_error_text(&raw);
        assert!(redacted.contains("https://rr1.googlevideo.com/videoplayback?<redacted>"));
        assert!(!redacted.contains(&fake_sig));
        assert!(!redacted.contains("secret_"));
    }

    #[test]
    fn pm07_redact_key_values_masks_api_key_equals_variants() {
        let fake_key = ["AIza", "TEST_", "FAKE_", "001"].concat();
        let raw = format!(
            "api_key={fake_key} API-KEY={fake_key} apikey={fake_key} x-api-key={fake_key} hotkey=Ctrl+K monkey=banana"
        );
        let redacted = redact_key_values(&raw);
        assert!(!redacted.contains(&fake_key));
        assert!(redacted.contains("api_key=<redacted>"));
        assert!(redacted.contains("API-KEY=<redacted>"));
        assert!(redacted.contains("apikey=<redacted>"));
        assert!(redacted.contains("x-api-key=<redacted>"));
        assert!(redacted.contains("hotkey=Ctrl+K"));
        assert!(redacted.contains("monkey=banana"));
    }
}
