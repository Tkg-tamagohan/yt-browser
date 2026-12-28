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
    redact_google_api_keys(&redact_key_values(&redact_bearer_tokens(
        &redact_url_userinfo(text),
    )))
}

/// 診断テキストから署名付き URL クエリと機微情報をマスクし、制御文字を単一行へ正規化する。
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
        let (raw_path_part, has_query) = match rest.find('?') {
            Some(q) => (&rest[..q], true),
            None => (rest, false),
        };
        // %2F と ':' が '@' に先行する曖昧形でも署名接頭辞消去による露出を防ぐ 2 段階フェイルクローズ
        masked_urls.push_str(&redact_manifest_url_rest(raw_path_part));
        if has_query {
            masked_urls.push_str("?<redacted>");
        }
        cursor = url_end;
    }
    // ヘッダ終端判定（\r / \n）を保ったまま機微情報マスクを終えてから単一行化する。
    normalize_single_line(&redact_ytdl_sensitive_text(&masked_urls))
}

fn redact_manifest_url_rest(raw_path_part: &str) -> String {
    let authority_end = raw_path_part
        .find(['/', '#'])
        .unwrap_or(raw_path_part.len());
    let auth_slice = &raw_path_part[..authority_end];
    let Some(at_offset) = auth_slice.find('@') else {
        return redact_url_path(raw_path_part);
    };
    let Some(colon_offset) = auth_slice[..at_offset].find(':') else {
        return redact_url_path(raw_path_part);
    };
    if !auth_slice[..at_offset].to_ascii_lowercase().contains("%2f") {
        // 通常 userinfo（@ 手前に %2F なし）は先にパスワードを伏せてからパス伏せ字化へ渡す。
        let mut userinfo_masked_rest = String::with_capacity(raw_path_part.len());
        push_redacted_authority_userinfo(auth_slice, &mut userinfo_masked_rest);
        userinfo_masked_rest.push_str(&raw_path_part[authority_end..]);
        return redact_url_path(&userinfo_masked_rest);
    }

    // %2F と ':' が '@' に先行する曖昧形（%2F 入り userinfo パスワード、または
    // host:port / IPv6 %2F セグメント + 署名値内 '@'）は、先に未置換の文字列へ
    // redact_url_path を適用して署名接頭辞消去による露出を防ぎ、
    // '@' が消費された・または <redacted> が '@' に先行した場合は col 以降をフェイルクローズ結合する。
    let pm = redact_url_path(raw_path_part);
    let pm_auth_end = pm.find(['/', '#']).unwrap_or(pm.len());
    let pm_auth = &pm[..pm_auth_end];
    let at_before_redacted = match (pm_auth.find('@'), pm_auth.find('>')) {
        (Some(pm_at), Some(pm_gt)) => pm_at < pm_gt,
        (Some(_), None) => true,
        _ => false,
    };
    if at_before_redacted {
        return pm;
    }

    let tail_start = if let Some(pm_at) = pm_auth.find('@') {
        // redact_url_userinfo は '>' で authority を終端するため、'<'redacted'>' と '@' の間もここで伏せる。
        pm_at
    } else {
        pm_auth
            .rfind("<redacted>")
            .map_or(pm_auth_end, |idx| idx + "<redacted>".len())
    };
    let col_prefix = redact_url_path(&raw_path_part[..colon_offset]);
    if col_prefix.ends_with("<redacted>") {
        return format!("{col_prefix}{}", &pm[tail_start..]);
    }
    format!("{col_prefix}:<redacted>{}", &pm[tail_start..])
}

fn find_path_delim(lower: &str) -> Option<(usize, usize)> {
    let slash = lower.find('/').map(|idx| (idx, 1));
    let encoded = lower.find("%2f").map(|idx| (idx, 3));
    match (slash, encoded) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn earliest_delimited_match(
    lower: &str,
    prefixes: &[&str],
    has_kind_segment: bool,
) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for prefix in prefixes {
        let mut search_from = 0;
        while let Some(rel) = lower[search_from..].find(prefix) {
            let pos = search_from + rel;
            let delim_pos = pos + prefix.len();
            if let Some((0, sep_len)) = find_path_delim(&lower[delim_pos..]) {
                let after_first = delim_pos + sep_len;
                let keep_end = if has_kind_segment {
                    let Some((next_off, next_len)) = find_path_delim(&lower[after_first..]) else {
                        break;
                    };
                    after_first + next_off + next_len
                } else {
                    after_first
                };
                if best.is_none_or(|(best_pos, _)| pos < best_pos) {
                    best = Some((pos, keep_end));
                }
                break;
            }
            search_from = delim_pos;
        }
    }
    best
}

fn earliest_twitch_hls_signed_match(lower: &str) -> Option<(usize, usize)> {
    const SIGNED_PREFIXES: &[&str] = &[
        "/v1/playlist",
        "/v1%2fplaylist",
        "%2fv1/playlist",
        "%2fv1%2fplaylist",
        "/v1/segment",
        "/v1%2fsegment",
        "%2fv1/segment",
        "%2fv1%2fsegment",
    ];
    earliest_delimited_match(lower, SIGNED_PREFIXES, false)
}

fn split_path_preserving_delims(path: &str) -> Vec<(&str, &str)> {
    // ASCII 小文字化はバイト長と UTF-8 境界を保持するため添字をそのまま path へ適用できる。
    let lower = path.to_ascii_lowercase();
    let mut parts = Vec::new();
    let mut cursor = 0;
    while let Some((rel_off, sep_len)) = find_path_delim(&lower[cursor..]) {
        let delim_start = cursor + rel_off;
        let delim_end = delim_start + sep_len;
        parts.push((&path[cursor..delim_start], &path[delim_start..delim_end]));
        cursor = delim_end;
    }
    parts.push((&path[cursor..], ""));
    parts
}

fn redact_sensitive_path_segments(path: &str, sensitive_keys: &[&str]) -> String {
    // 汎用 CDN 署名パス（/<key>/<value> および %2F 区切り）の値を伏せ、元の区切り表記を保つ。
    let parts = split_path_preserving_delims(path);
    let mut output = String::with_capacity(path.len());
    let mut index = 0;
    while index < parts.len() {
        let (seg, delim) = parts[index];
        output.push_str(seg);
        output.push_str(delim);
        if sensitive_keys.contains(&seg.to_ascii_lowercase().as_str()) {
            // フェイルクローズ連鎖マスク:
            // 直後の非空セグメントはキー名との衝突有無にかかわらず必ず <redacted> へ置換し、
            // 置換前の値が機微キー名と一致する場合は後続の非空セグメントも連鎖して伏せる。
            let mut key_idx = index;
            loop {
                let mut next_idx = key_idx + 1;
                while next_idx < parts.len() && parts[next_idx].0.is_empty() {
                    output.push_str(parts[next_idx].1);
                    next_idx += 1;
                }
                if next_idx >= parts.len() {
                    index = parts.len();
                    break;
                }
                output.push_str("<redacted>");
                output.push_str(parts[next_idx].1);
                let replaced_is_key =
                    sensitive_keys.contains(&parts[next_idx].0.to_ascii_lowercase().as_str());
                index = next_idx + 1;
                if !replaced_is_key {
                    break;
                }
                key_idx = next_idx;
            }
            continue;
        }
        index += 1;
    }
    output
}

fn redact_url_path(rest: &str) -> String {
    const SENSITIVE_PATH_KEYS: &[&str] = &[
        "signature",
        "sig",
        "lsig",
        "pot",
        "po_token",
        "token",
        "auth",
        "apikey",
        "api_key",
        "api-key",
        "x-goog-api-key",
        "x-api-key",
        "passwd",
        "password",
        "secret",
        "hdnts",
        "hdnea",
        "session",
        "cookie",
    ];
    // ASCII 小文字化はバイト長と UTF-8 境界を保持するため添字をそのまま rest へ適用できる。
    let rest_lower = rest.to_ascii_lowercase();
    let Some((slash_idx, _)) = find_path_delim(&rest_lower) else {
        return rest.to_string();
    };
    let authority = &rest[..slash_idx];
    let path = &rest[slash_idx..];
    let lower = &rest_lower[slash_idx..];

    // YouTube HLS/DASH マニフェスト（/api/manifest/<種別>/...）、/videoplayback/...、
    // Twitch ライブ署名 HLS（/v1/playlist/...・/v1/segment/...）の %2F 混在変種を含め、
    // 最も手前に現れた署名パスで丸ごと伏せ、手前パスの汎用機微キーも同時にマスクする。
    const MANIFEST_PREFIXES: &[&str] = &[
        "/api/manifest",
        "/api%2fmanifest",
        "%2fapi/manifest",
        "%2fapi%2fmanifest",
    ];
    const PLAYBACK_PREFIXES: &[&str] = &["/videoplayback", "%2fvideoplayback"];
    let earliest = [
        earliest_delimited_match(lower, MANIFEST_PREFIXES, true),
        earliest_delimited_match(lower, PLAYBACK_PREFIXES, false),
        earliest_twitch_hls_signed_match(lower),
    ]
    .into_iter()
    .flatten()
    .min_by_key(|&(pos, _)| pos);
    if let Some((_, keep_end)) = earliest {
        let safe_prefix = redact_sensitive_path_segments(&path[..keep_end], SENSITIVE_PATH_KEYS);
        return format!("{authority}{safe_prefix}<redacted>");
    }

    format!(
        "{authority}{}",
        redact_sensitive_path_segments(path, SENSITIVE_PATH_KEYS)
    )
}

fn is_api_key_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn redact_google_api_keys(text: &str) -> String {
    const PREFIX: &[u8] = b"AIza";
    const TAIL_LEN: usize = 35;
    const TOTAL_LEN: usize = PREFIX.len() + TAIL_LEN;
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        let bounded_before = index == 0 || !is_api_key_char(bytes[index - 1]);
        if bounded_before
            && bytes[index..].starts_with(PREFIX)
            && index + TOTAL_LEN <= bytes.len()
            && bytes[index + PREFIX.len()..index + TOTAL_LEN]
                .iter()
                .copied()
                .all(is_api_key_char)
            && bytes
                .get(index + TOTAL_LEN)
                .is_none_or(|&byte| !is_api_key_char(byte))
        {
            output.push_str("<redacted>");
            index += TOTAL_LEN;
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

fn normalize_single_line(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut prev_was_cr = false;
    for ch in text.chars() {
        if ch == '\r' {
            output.push(' ');
            prev_was_cr = true;
            continue;
        }
        if ch == '\n' {
            if !prev_was_cr {
                output.push(' ');
            }
            prev_was_cr = false;
            continue;
        }
        prev_was_cr = false;
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            output.push(' ');
        } else {
            output.push(ch);
        }
    }
    output.trim().to_string()
}

fn push_redacted_authority_userinfo(authority: &str, output: &mut String) {
    if let Some(at_offset) = authority.find('@') {
        if let Some(colon_offset) = authority[..at_offset].find(':') {
            output.push_str(&authority[..=colon_offset]);
            output.push_str("<redacted>");
            output.push_str(&authority[at_offset..]);
            return;
        }
    }
    output.push_str(authority);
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
                    || matches!(character, '\'' | '"' | ')' | ']' | '}' | '?' | '#' | '>')
            })
            .map_or(text.len(), |offset| authority_start + offset);
        push_redacted_authority_userinfo(&text[authority_start..authority_end], &mut output);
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
        "x-goog-api-key",
        "sig",
        "lsig",
        "pot",
        "passwd",
    ];
    const SENSITIVE_HEADER_KEYS: &[&str] = &[
        "cookie",
        "set-cookie",
        "authorization",
        "proxy-authorization",
        "x-api-key",
        "x-goog-api-key",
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

    #[test]
    fn i599_redact_manifest_error_text_masks_extended_keys_aiza_and_normalizes_controls() {
        let fake_aiza = ["AIza", "0123456789abcdefghijABCDEFGHIJ_-123"].concat();
        let fake_longer = format!("{fake_aiza}Z");
        let raw = format!(
            "X-Goog-Api-Key: secret-hdr\r\nx-goog-api-key=secret-eq sig=S1 lsig=S2 pot=P1 passwd=PW1 bare={fake_aiza} long={fake_longer} hotkey=Ctrl+K monkey=banana\x1b[31m\nnext\rline\x00end\r\n"
        );
        let redacted = redact_manifest_error_text(&raw);
        assert!(!redacted.contains("secret-hdr"));
        assert!(!redacted.contains("secret-eq"));
        assert!(!redacted.contains("S1"));
        assert!(!redacted.contains("S2"));
        assert!(!redacted.contains("P1"));
        assert!(!redacted.contains("PW1"));
        assert!(!redacted.contains(&format!("bare={fake_aiza}")));
        assert!(redacted.contains("X-Goog-Api-Key: <redacted>"));
        assert!(redacted.contains("x-goog-api-key=<redacted>"));
        assert!(redacted.contains("sig=<redacted>"));
        assert!(redacted.contains("lsig=<redacted>"));
        assert!(redacted.contains("pot=<redacted>"));
        assert!(redacted.contains("passwd=<redacted>"));
        assert!(redacted.contains("bare=<redacted>"));
        assert!(
            redacted.contains(&fake_longer),
            "40 文字以上の識別子は単独 AIza キーと誤認しないこと"
        );
        assert!(redacted.contains("hotkey=Ctrl+K"));
        assert!(redacted.contains("monkey=banana"));
        assert!(!redacted.chars().any(char::is_control));
        assert!(redacted.ends_with("next line end"));
    }

    #[test]
    fn i599_redact_manifest_error_text_masks_hls_signed_paths_and_unicode_separators() {
        let hls_playlist = "Opening 'https://manifest.googlevideo.com/api/manifest/hls_playlist/expire/1700000000/ei/xyz/ip/1.2.3.4/signature/HLS_SIG_SECRET/playlist/index.m3u8' for reading";
        let hls_variant = "https://manifest.googlevideo.com/api/manifest/hls_variant/signature/VAR_SIG_SECRET/index.m3u8?foo=bar";
        let hls_encoded = "https://manifest.googlevideo.com/api/manifest/hls_playlist%2Fexpire%2F1%2Fsignature%2FENC_SIG_SECRET";
        let playback_path = "https://rr1.googlevideo.com/videoplayback/expire/1700/signature/PB_SIG_SECRET/index.m3u8";
        let cdn_segments = "https://cdn.example.com/hls/signature/CDN_SIG/sig/CDN_S/lsig/CDN_L/pot/CDN_P/token/CDN_T/index.m3u8";
        let normal = "https://example.com/videos/sample.mp4";
        let raw = format!(
            "{hls_playlist}\u{2028}{hls_variant}\u{2029}{hls_encoded} {playback_path} {cdn_segments} {normal}"
        );
        let redacted = redact_manifest_error_text(&raw);
        for secret in [
            "1700000000",
            "1.2.3.4",
            "HLS_SIG_SECRET",
            "VAR_SIG_SECRET",
            "ENC_SIG_SECRET",
            "PB_SIG_SECRET",
            "CDN_SIG",
            "CDN_S",
            "CDN_L",
            "CDN_P",
            "CDN_T",
        ] {
            assert!(
                !redacted.contains(secret),
                "秘匿値が残存しています ({secret}): {redacted}"
            );
        }
        assert!(redacted
            .contains("https://manifest.googlevideo.com/api/manifest/hls_playlist/<redacted>"));
        assert!(redacted.contains(
            "https://manifest.googlevideo.com/api/manifest/hls_variant/<redacted>?<redacted>"
        ));
        assert!(redacted.contains("https://rr1.googlevideo.com/videoplayback/<redacted>"));
        assert!(redacted.contains("https://cdn.example.com/hls/signature/<redacted>/sig/<redacted>/lsig/<redacted>/pot/<redacted>/token/<redacted>/index.m3u8"));
        assert!(redacted.contains(normal));
        assert!(!redacted.contains('\u{2028}'));
        assert!(!redacted.contains('\u{2029}'));
    }

    #[test]
    fn i599_redact_url_path_handles_consecutive_keys_empty_segments_and_manifest_tail() {
        let jwt = ["SEC", "RET_", "JWT_1"].concat();
        let sig = ["SEC", "RET_", "SIG_2"].concat();
        let dbl = ["SEC", "RET_", "DBL_3"].concat();
        let tail = ["SEC", "RET_", "TAIL_4"].concat();
        let pre_manifest = ["SEC", "RET_", "PRE_5"].concat();
        let real_tok = ["REAL", "_TOK_6"].concat();
        let raw = format!(
            "https://cdn.example.com/auth/token/{jwt}/index.m3u8 \
             https://cdn.example.com/session/signature/{sig}/playlist.m3u8 \
             https://cdn.example.com/token//{dbl} \
             https://cdn.example.com/auth/{tail} \
             https://cdn.example.com/auth/token \
             https://cdn.example.com/auth/token/ \
             https://cdn.example.com/password/secret/index.m3u8 \
             https://cdn.example.com/password/secret/token/{real_tok}/index.m3u8 \
             https://cdn.example.com/token/password/playlist.m3u8 \
             https://cdn.example.com/token/{pre_manifest}/api/manifest/hls_playlist"
        );
        let redacted = redact_manifest_error_text(&raw);
        for secret in [&jwt, &sig, &dbl, &tail, &pre_manifest, &real_tok] {
            assert!(
                !redacted.contains(secret),
                "秘匿値が残存しています ({secret}): {redacted}"
            );
        }
        assert!(redacted.contains("https://cdn.example.com/auth/<redacted>/<redacted>/index.m3u8"));
        assert!(redacted
            .contains("https://cdn.example.com/session/<redacted>/<redacted>/playlist.m3u8"));
        assert!(redacted.contains("https://cdn.example.com/token//<redacted>"));
        assert!(redacted.contains("https://cdn.example.com/auth/<redacted> https://cdn.example.com/auth/<redacted> https://cdn.example.com/auth/<redacted>/ "));
        assert!(redacted.contains("https://cdn.example.com/password/<redacted>/<redacted> "));
        assert!(redacted.contains(
            "https://cdn.example.com/password/<redacted>/<redacted>/<redacted>/index.m3u8"
        ));
        assert!(redacted.contains("https://cdn.example.com/token/<redacted>/<redacted> "));
        assert!(!redacted.contains("/password/secret"));
        assert!(!redacted.contains("/token/password"));
        assert!(!redacted.contains("/auth/token"));
        assert!(!redacted.contains("/session/signature"));
        assert!(
            redacted.contains("https://cdn.example.com/token/<redacted>/api/manifest/hls_playlist")
        );
    }

    #[test]
    fn twitch_redact_01_masks_live_signed_hls_playlist_path() {
        let raw_tok = ["FAKE_TWITCH_PLAYLIST_", "TOKEN_0123456789"].concat();
        let enc_tok = ["FAKE_ENCODED_", "TOKEN_9876543210"].concat();
        let enc_both_tok = ["FAKE_BOTH_ENC_", "TOKEN_5555555555"].concat();
        let pre_secret = ["FAKE_PRE_", "SECRET_7777777777"].concat();
        let earlier_enc_tok = ["FAKE_EARLIER_ENC_", "TOKEN_1111111111"].concat();
        let later_raw_tok = ["FAKE_LATER_RAW_", "TOKEN_2222222222"].concat();
        let proxy_enc_tok = ["FAKE_PROXY_ENC_", "TOKEN_3333333333"].concat();
        let nested_tok = ["FAKE_NESTED_", "TOKEN_4444444444"].concat();
        let upper_tok = ["FAKE_UPPER_", "TOKEN_6666666666"].concat();
        let seg_raw_tok = ["FAKE_SEG_RAW_", "TOKEN_8888888888"].concat();
        let seg_enc_tok = ["FAKE_SEG_ENC_", "TOKEN_9999999999"].concat();
        let seg_both_enc_tok = ["FAKE_SEG_BOTH_", "TOKEN_1212121212"].concat();
        let seg_pre_secret = ["FAKE_SEG_PRE_", "SECRET_3434343434"].concat();
        let seg_earlier_tok = ["FAKE_SEG_EARLY_", "TOKEN_5656565656"].concat();
        let seg_proxy_tok = ["FAKE_SEG_PROXY_", "TOKEN_7878787878"].concat();
        let seg_nested_tok = ["FAKE_SEG_NEST_", "TOKEN_9090909090"].concat();
        let seg_upper_tok = ["FAKE_SEG_UPPER_", "TOKEN_1313131313"].concat();
        let query_sig = ["FAKE_SIG_", "ABCDEF"].concat();
        let query_tok = ["FAKE_QTOK_", "GHIJKL"].concat();
        let raw = format!(
            "Opening 'https://video-weaver.nrt02.hls.ttvnw.net/v1/playlist/{raw_tok}.m3u8' \
             https://video-weaver.nrt02.hls.ttvnw.net/v1/playlist/{raw_tok}.m3u8?sig={query_sig}&token={query_tok} \
             https://video-weaver.nrt02.hls.ttvnw.net/v1/playlist%2F{enc_tok}.m3u8 \
             https://video-weaver.nrt02.hls.ttvnw.net/v1%2fplaylist%2f{enc_both_tok}.m3u8 \
             https://cdn.example.com/token/{pre_secret}/v1/playlist/{raw_tok}.m3u8 \
             https://video-weaver.nrt02.hls.ttvnw.net/v1%2fplaylist/{earlier_enc_tok}/v1/playlist/{later_raw_tok}.m3u8 \
             https://proxy.example.com/fetch/https%3A%2F%2Fvideo-weaver.nrt02.hls.ttvnw.net%2Fv1%2Fplaylist%2F{proxy_enc_tok}.m3u8 \
             https://video-weaver.nrt02.hls.ttvnw.net/v1/playlist2/v1/playlist/{nested_tok}.m3u8 \
             https://video-weaver.nrt02.hls.ttvnw.net/V1/PLAYLIST/{upper_tok}.m3u8 \
             https://video-weaver.nrt02.hls.ttvnw.net/v1/playlist2/keep.m3u8 \
             https://cdn.example.com/foo/av1/playlist/keep.m3u8 \
             https://video-edge-abc.nrt02.abs.hls.ttvnw.net/v1/segment/{seg_raw_tok}.ts \
             https://f3c469a86b72.j.cloudfront.hls.ttvnw.net/v1/segment/{seg_raw_tok}.ts?sig={query_sig}&token={query_tok} \
             https://video-edge-abc.nrt02.abs.hls.ttvnw.net/v1/segment%2F{seg_enc_tok}.ts \
             https://video-edge-abc.nrt02.abs.hls.ttvnw.net/v1%2fsegment%2f{seg_both_enc_tok}.ts \
             https://cdn.example.com/token/{seg_pre_secret}/v1/segment/{seg_raw_tok}.ts \
             https://video-edge-abc.nrt02.abs.hls.ttvnw.net/v1%2fsegment/{seg_earlier_tok}/v1/playlist/{later_raw_tok}.m3u8 \
             https://proxy.example.com/fetch/https%3A%2F%2Fvideo-edge-abc.nrt02.abs.hls.ttvnw.net%2Fv1%2Fsegment%2F{seg_proxy_tok}.ts \
             https://video-edge-abc.nrt02.abs.hls.ttvnw.net/v1/segment2/v1/segment/{seg_nested_tok}.ts \
             https://video-edge-abc.nrt02.abs.hls.ttvnw.net/V1/SEGMENT/{seg_upper_tok}.ts \
             https://video-edge-abc.nrt02.abs.hls.ttvnw.net/v1/segments/keep.ts \
             https://video-edge-abc.nrt02.abs.hls.ttvnw.net/v1/segment2/keep.ts \
             https://cdn.example.com/foo/av1/segment/keep.ts \
             https://usher.ttvnw.net/api/channel/hls/sample_channel.m3u8?sig={query_sig}&token={query_tok}"
        );
        let redacted = redact_manifest_error_text(&raw);
        for secret in [
            &raw_tok,
            &enc_tok,
            &enc_both_tok,
            &pre_secret,
            &earlier_enc_tok,
            &later_raw_tok,
            &proxy_enc_tok,
            &nested_tok,
            &upper_tok,
            &seg_raw_tok,
            &seg_enc_tok,
            &seg_both_enc_tok,
            &seg_pre_secret,
            &seg_earlier_tok,
            &seg_proxy_tok,
            &seg_nested_tok,
            &seg_upper_tok,
            &query_sig,
            &query_tok,
        ] {
            assert!(
                !redacted.contains(secret),
                "秘匿値が残存しています ({secret}): {redacted}"
            );
        }
        assert!(
            redacted.contains("https://video-weaver.nrt02.hls.ttvnw.net/v1/playlist/<redacted>")
        );
        assert!(redacted.contains(
            "https://video-weaver.nrt02.hls.ttvnw.net/v1/playlist/<redacted>?<redacted>"
        ));
        assert!(
            redacted.contains("https://video-weaver.nrt02.hls.ttvnw.net/v1/playlist%2F<redacted>")
        );
        assert!(redacted
            .contains("https://video-weaver.nrt02.hls.ttvnw.net/v1%2fplaylist%2f<redacted>"));
        assert!(
            redacted.contains("https://cdn.example.com/token/<redacted>/v1/playlist/<redacted>")
        );
        assert!(
            redacted.contains("https://video-weaver.nrt02.hls.ttvnw.net/v1%2fplaylist/<redacted>")
        );
        assert!(redacted.contains(
            "https://proxy.example.com/fetch/https%3A%2F%2Fvideo-weaver.nrt02.hls.ttvnw.net%2Fv1%2Fplaylist%2F<redacted>"
        ));
        assert!(redacted.contains(
            "https://video-weaver.nrt02.hls.ttvnw.net/v1/playlist2/v1/playlist/<redacted>"
        ));
        assert!(
            redacted.contains("https://video-weaver.nrt02.hls.ttvnw.net/V1/PLAYLIST/<redacted>")
        );
        assert!(
            redacted.contains("https://video-weaver.nrt02.hls.ttvnw.net/v1/playlist2/keep.m3u8")
        );
        assert!(redacted.contains("https://cdn.example.com/foo/av1/playlist/keep.m3u8"));
        assert!(redacted
            .contains("https://video-edge-abc.nrt02.abs.hls.ttvnw.net/v1/segment/<redacted>"));
        assert!(redacted.contains(
            "https://f3c469a86b72.j.cloudfront.hls.ttvnw.net/v1/segment/<redacted>?<redacted>"
        ));
        assert!(redacted
            .contains("https://video-edge-abc.nrt02.abs.hls.ttvnw.net/v1/segment%2F<redacted>"));
        assert!(redacted
            .contains("https://video-edge-abc.nrt02.abs.hls.ttvnw.net/v1%2fsegment%2f<redacted>"));
        assert!(redacted.contains("https://cdn.example.com/token/<redacted>/v1/segment/<redacted>"));
        assert!(redacted
            .contains("https://video-edge-abc.nrt02.abs.hls.ttvnw.net/v1%2fsegment/<redacted>"));
        assert!(redacted.contains(
            "https://proxy.example.com/fetch/https%3A%2F%2Fvideo-edge-abc.nrt02.abs.hls.ttvnw.net%2Fv1%2Fsegment%2F<redacted>"
        ));
        assert!(redacted.contains(
            "https://video-edge-abc.nrt02.abs.hls.ttvnw.net/v1/segment2/v1/segment/<redacted>"
        ));
        assert!(redacted
            .contains("https://video-edge-abc.nrt02.abs.hls.ttvnw.net/V1/SEGMENT/<redacted>"));
        assert!(
            redacted.contains("https://video-edge-abc.nrt02.abs.hls.ttvnw.net/v1/segments/keep.ts")
        );
        assert!(
            redacted.contains("https://video-edge-abc.nrt02.abs.hls.ttvnw.net/v1/segment2/keep.ts")
        );
        assert!(redacted.contains("https://cdn.example.com/foo/av1/segment/keep.ts"));
        assert!(redacted
            .contains("https://usher.ttvnw.net/api/channel/hls/sample_channel.m3u8?<redacted>"));
    }

    #[test]
    fn redact_early_return_01_masks_prefix_sensitive_keys_for_manifest_and_videoplayback() {
        let pre_manifest = ["FAKE_MANIFEST_", "PRE_012345"].concat();
        let manifest_sig = ["FAKE_MANIFEST_", "SIG_678901"].concat();
        let pre_manifest_chain = ["FAKE_MANIFEST_", "CHAIN_234567"].concat();
        let manifest_enc_sig = ["FAKE_MANIFEST_", "ENC_890123"].concat();
        let pre_playback = ["FAKE_PLAYBACK_", "PRE_456789"].concat();
        let playback_sig = ["FAKE_PLAYBACK_", "SIG_012345"].concat();
        let pre_playback_chain = ["FAKE_PLAYBACK_", "CHAIN_678901"].concat();
        let playback_enc_sig = ["FAKE_PLAYBACK_", "ENC_234567"].concat();
        let tail_pre = ["FAKE_MANIFEST_", "TAIL_890123"].concat();
        let adj_manifest_sig = ["FAKE_MANIFEST_", "ADJ_456789"].concat();
        let adj_playback_sig = ["FAKE_PLAYBACK_", "ADJ_012345"].concat();
        let query_sig = ["FAKE_EARLY_", "QSIG_555555"].concat();

        let cases = [
            (
                format!(
                    "https://cdn.example.com/token/{pre_manifest}/api/manifest/hls_playlist/{manifest_sig}/index.m3u8"
                ),
                "https://cdn.example.com/token/<redacted>/api/manifest/hls_playlist/<redacted>"
                    .to_string(),
                vec![pre_manifest.as_str(), manifest_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/auth/token/{pre_manifest_chain}/api/manifest/hls_variant/{manifest_sig}/index.m3u8"
                ),
                "https://cdn.example.com/auth/<redacted>/<redacted>/api/manifest/hls_variant/<redacted>"
                    .to_string(),
                vec![pre_manifest_chain.as_str(), manifest_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/token/{pre_manifest}/api/manifest/hls_playlist%2F{manifest_enc_sig}"
                ),
                "https://cdn.example.com/token/<redacted>/api/manifest/hls_playlist%2F<redacted>"
                    .to_string(),
                vec![pre_manifest.as_str(), manifest_enc_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/token/{pre_playback}/videoplayback/{playback_sig}/index.m3u8"
                ),
                "https://cdn.example.com/token/<redacted>/videoplayback/<redacted>".to_string(),
                vec![pre_playback.as_str(), playback_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/auth/token/{pre_playback_chain}/videoplayback/{playback_sig}/index.m3u8"
                ),
                "https://cdn.example.com/auth/<redacted>/<redacted>/videoplayback/<redacted>"
                    .to_string(),
                vec![pre_playback_chain.as_str(), playback_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/token/{pre_playback}/videoplayback%2F{playback_enc_sig}"
                ),
                "https://cdn.example.com/token/<redacted>/videoplayback%2F<redacted>".to_string(),
                vec![pre_playback.as_str(), playback_enc_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/token/api/manifest/hls_playlist/{adj_manifest_sig}"
                ),
                "https://cdn.example.com/token/<redacted>/manifest/hls_playlist/<redacted>"
                    .to_string(),
                vec![adj_manifest_sig.as_str()],
            ),
            (
                format!("https://cdn.example.com/token/videoplayback/{adj_playback_sig}"),
                "https://cdn.example.com/token/<redacted>/<redacted>".to_string(),
                vec![adj_playback_sig.as_str()],
            ),
            // 大文字小文字混在・非区切り擬似接頭辞・連続スラッシュ・%2F・クエリ併用・非 ASCII UTF-8 の境界確認
            (
                format!(
                    "https://cdn.example.com/TOKEN/{pre_manifest}/API/MANIFEST/hls_playlist/{manifest_sig}/index.m3u8"
                ),
                "https://cdn.example.com/TOKEN/<redacted>/API/MANIFEST/hls_playlist/<redacted>"
                    .to_string(),
                vec![pre_manifest.as_str(), manifest_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/TOKEN/{pre_playback}/VIDEOPLAYBACK/{playback_sig}/index.m3u8"
                ),
                "https://cdn.example.com/TOKEN/<redacted>/VIDEOPLAYBACK/<redacted>".to_string(),
                vec![pre_playback.as_str(), playback_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/token/{pre_manifest}/api/manifest2/api/manifest/hls_playlist/{manifest_sig}"
                ),
                "https://cdn.example.com/token/<redacted>/api/manifest2/api/manifest/hls_playlist/<redacted>"
                    .to_string(),
                vec![pre_manifest.as_str(), manifest_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/token/{pre_playback}/videoplayback2/videoplayback/{playback_sig}"
                ),
                "https://cdn.example.com/token/<redacted>/videoplayback2/videoplayback/<redacted>"
                    .to_string(),
                vec![pre_playback.as_str(), playback_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/token//{pre_manifest}/api/manifest/hls_playlist/{manifest_sig}"
                ),
                "https://cdn.example.com/token//<redacted>/api/manifest/hls_playlist/<redacted>"
                    .to_string(),
                vec![pre_manifest.as_str(), manifest_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/token//{pre_playback}/videoplayback/{playback_sig}"
                ),
                "https://cdn.example.com/token//<redacted>/videoplayback/<redacted>".to_string(),
                vec![pre_playback.as_str(), playback_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/token/{pre_manifest}/api/manifest%2Fhls_playlist/{manifest_sig}"
                ),
                "https://cdn.example.com/token/<redacted>/api/manifest%2Fhls_playlist/<redacted>"
                    .to_string(),
                vec![pre_manifest.as_str(), manifest_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/token/{pre_manifest}/api/manifest/hls_playlist/{manifest_sig}?sig={query_sig}"
                ),
                "https://cdn.example.com/token/<redacted>/api/manifest/hls_playlist/<redacted>?<redacted>"
                    .to_string(),
                vec![pre_manifest.as_str(), manifest_sig.as_str(), query_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/token/{pre_playback}/videoplayback/{playback_sig}?sig={query_sig}"
                ),
                "https://cdn.example.com/token/<redacted>/videoplayback/<redacted>?<redacted>"
                    .to_string(),
                vec![pre_playback.as_str(), playback_sig.as_str(), query_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/動画/token/{pre_manifest}/api/manifest/hls_playlist/{manifest_sig}"
                ),
                "https://cdn.example.com/動画/token/<redacted>/api/manifest/hls_playlist/<redacted>"
                    .to_string(),
                vec![pre_manifest.as_str(), manifest_sig.as_str()],
            ),
            // 通常パス・早期 return 非該当パスの非回帰確認
            (
                format!(
                    "https://manifest.googlevideo.com/api/manifest/hls_playlist/{manifest_sig}/index.m3u8"
                ),
                "https://manifest.googlevideo.com/api/manifest/hls_playlist/<redacted>".to_string(),
                vec![manifest_sig.as_str()],
            ),
            (
                format!("https://rr1.googlevideo.com/videoplayback/{playback_sig}/index.m3u8"),
                "https://rr1.googlevideo.com/videoplayback/<redacted>".to_string(),
                vec![playback_sig.as_str()],
            ),
            (
                format!("https://cdn.example.com/token/{tail_pre}/api/manifest/hls_playlist"),
                "https://cdn.example.com/token/<redacted>/api/manifest/hls_playlist".to_string(),
                vec![tail_pre.as_str()],
            ),
            (
                "https://example.com/videos/sample.mp4".to_string(),
                "https://example.com/videos/sample.mp4".to_string(),
                vec![],
            ),
        ];

        for (raw, expected, secrets) in cases {
            let redacted = redact_manifest_error_text(&raw);
            for secret in secrets {
                assert!(
                    !redacted.contains(secret),
                    "秘匿値が残存しています ({secret}): {redacted}"
                );
            }
            assert_eq!(redacted, expected, "入力: {raw}");
        }
    }

    #[test]
    fn redact_order_and_enc_01_splits_encoded_delims_orders_families_and_handles_encoded_prefixes()
    {
        let pre_secret = ["FAKE_ENC_PRE_", "SECRET_112233"].concat();
        let chain_secret = ["FAKE_ENC_CHAIN_", "SECRET_445566"].concat();
        let first_tok = ["FAKE_FIRST_", "TOK_778899"].concat();
        let second_sig = ["FAKE_SECOND_", "SIG_990011"].concat();
        let proxy_sig = ["FAKE_PROXY_M_", "SIG_223344"].concat();
        let playback_sig = ["FAKE_PROXY_P_", "SIG_556677"].concat();
        let tail_secret = ["FAKE_ENC_TAIL_", "SECRET_889900"].concat();
        let user_pass = ["FAKE_USER_", "PASS_123456"].concat();
        let user_pw_prefix = ["FAKE_PW_", "PREFIX_111"].concat();
        let user_pw_mid = ["FAKE_PW_", "MID_333"].concat();
        let user_pw_tail = ["FAKE_PW_", "TAIL_222"].concat();
        let at_sig_part1 = ["FAKE_AT_", "PART1_444"].concat();
        let at_sig_part2 = ["FAKE_AT_", "PART2_555"].concat();
        let at_sig_part3 = ["FAKE_AT_", "PART3_666"].concat();

        let cases = [
            // (a) %2F / %2f 大文字小文字非依存の分割と連鎖マスク（元の区切り表記保持）
            (
                format!(
                    "https://cdn.example.com/token%2F{pre_secret}%2Fapi/manifest/hls_playlist/{second_sig}"
                ),
                "https://cdn.example.com/token%2F<redacted>%2Fapi/manifest/hls_playlist/<redacted>"
                    .to_string(),
                vec![pre_secret.as_str(), second_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/AUTH%2ftoken%2F{chain_secret}/videoplayback/{second_sig}"
                ),
                "https://cdn.example.com/AUTH%2f<redacted>%2F<redacted>/videoplayback/<redacted>"
                    .to_string(),
                vec![chain_secret.as_str(), second_sig.as_str()],
            ),
            (
                format!("https://cdn.example.com/token%2F%2f{pre_secret}/index.m3u8"),
                "https://cdn.example.com/token%2F%2f<redacted>/index.m3u8".to_string(),
                vec![pre_secret.as_str()],
            ),
            (
                format!("https://cdn.example.com/動画%2Ftoken%2F{pre_secret}%2Fkeep"),
                "https://cdn.example.com/動画%2Ftoken%2F<redacted>%2Fkeep".to_string(),
                vec![pre_secret.as_str()],
            ),
            (
                format!("https://cdn.example.com%2Ftoken%2F{pre_secret}"),
                "https://cdn.example.com%2Ftoken%2F<redacted>".to_string(),
                vec![pre_secret.as_str()],
            ),
            (
                "https://cdn.example.com/token%2F".to_string(),
                "https://cdn.example.com/token%2F".to_string(),
                vec![],
            ),
            // (b) 3 系統（manifest / videoplayback / Twitch HLS）間の最前一致順序統一
            (
                format!(
                    "https://cdn.example.com/v1/playlist/{first_tok}/api/manifest/hls_playlist/{second_sig}"
                ),
                "https://cdn.example.com/v1/playlist/<redacted>".to_string(),
                vec![first_tok.as_str(), second_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/v1/segment/{first_tok}/api/manifest/hls_playlist/{second_sig}"
                ),
                "https://cdn.example.com/v1/segment/<redacted>".to_string(),
                vec![first_tok.as_str(), second_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/videoplayback/{first_tok}/api/manifest/hls_playlist/{second_sig}"
                ),
                "https://cdn.example.com/videoplayback/<redacted>".to_string(),
                vec![first_tok.as_str(), second_sig.as_str()],
            ),
            (
                format!("https://cdn.example.com/v1/playlist/{first_tok}/videoplayback/{second_sig}"),
                "https://cdn.example.com/v1/playlist/<redacted>".to_string(),
                vec![first_tok.as_str(), second_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/api/manifest/hls_playlist/{first_tok}/v1/playlist/{second_sig}"
                ),
                "https://cdn.example.com/api/manifest/hls_playlist/<redacted>".to_string(),
                vec![first_tok.as_str(), second_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/api/manifest/hls_playlist/{first_tok}/videoplayback/{second_sig}"
                ),
                "https://cdn.example.com/api/manifest/hls_playlist/<redacted>".to_string(),
                vec![first_tok.as_str(), second_sig.as_str()],
            ),
            (
                format!("https://cdn.example.com/videoplayback/{first_tok}/v1/playlist/{second_sig}"),
                "https://cdn.example.com/videoplayback/<redacted>".to_string(),
                vec![first_tok.as_str(), second_sig.as_str()],
            ),
            // (c) /api%2Fmanifest・先頭 %2Fapi/manifest・%2Fvideoplayback・非区切り擬似接頭辞
            (
                format!("https://cdn.example.com/api%2Fmanifest/hls_playlist/{second_sig}"),
                "https://cdn.example.com/api%2Fmanifest/hls_playlist/<redacted>".to_string(),
                vec![second_sig.as_str()],
            ),
            (
                format!("https://cdn.example.com/api%2fmanifest%2fhls_playlist%2f{second_sig}"),
                "https://cdn.example.com/api%2fmanifest%2fhls_playlist%2f<redacted>".to_string(),
                vec![second_sig.as_str()],
            ),
            (
                format!("https://cdn.example.com%2Fapi/manifest/hls_playlist/{second_sig}"),
                "https://cdn.example.com%2Fapi/manifest/hls_playlist/<redacted>".to_string(),
                vec![second_sig.as_str()],
            ),
            (
                format!("https://cdn.example.com%2fapi%2fmanifest%2fhls_playlist%2f{second_sig}"),
                "https://cdn.example.com%2fapi%2fmanifest%2fhls_playlist%2f<redacted>".to_string(),
                vec![second_sig.as_str()],
            ),
            (
                format!(
                    "https://proxy.example.com/fetch/https%3A%2F%2Fmanifest.googlevideo.com%2Fapi%2Fmanifest%2Fhls_playlist%2F{proxy_sig}"
                ),
                "https://proxy.example.com/fetch/https%3A%2F%2Fmanifest.googlevideo.com%2Fapi%2Fmanifest%2Fhls_playlist%2F<redacted>"
                    .to_string(),
                vec![proxy_sig.as_str()],
            ),
            (
                format!(
                    "https://proxy.example.com/fetch/https%3A%2F%2Frr1.googlevideo.com%2Fvideoplayback%2F{playback_sig}"
                ),
                "https://proxy.example.com/fetch/https%3A%2F%2Frr1.googlevideo.com%2Fvideoplayback%2F<redacted>"
                    .to_string(),
                vec![playback_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/api%2Fmanifest2/api%2Fmanifest/hls_playlist/{second_sig}"
                ),
                "https://cdn.example.com/api%2Fmanifest2/api%2Fmanifest/hls_playlist/<redacted>"
                    .to_string(),
                vec![second_sig.as_str()],
            ),
            (
                format!("https://cdn.example.com/token%2F{tail_secret}%2Fapi%2Fmanifest/hls_playlist"),
                "https://cdn.example.com/token%2F<redacted>%2Fapi%2Fmanifest/hls_playlist"
                    .to_string(),
                vec![tail_secret.as_str()],
            ),
            // 追加境界: userinfo+port+%2F・混在大小文字連鎖の keep_end 境界・%2Fvideoplayback・%2Fv1%2Fplaylist・フェイルクローズ重複接頭辞
            (
                format!(
                    "https://user:{user_pass}@cdn.example.com:443%2Fapi%2Fmanifest%2Fhls_playlist%2F{second_sig}"
                ),
                "https://user:<redacted>@cdn.example.com:443%2Fapi%2Fmanifest%2Fhls_playlist%2F<redacted>"
                    .to_string(),
                vec![user_pass.as_str(), second_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/token%2Fauth%2fapi/manifest/hls_playlist/{second_sig}"
                ),
                "https://cdn.example.com/token%2F<redacted>%2f<redacted>/manifest/hls_playlist/<redacted>"
                    .to_string(),
                vec![second_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/token%2Fauth%2F{chain_secret}%2Fapi%2fmanifest%2Fhls_playlist%2F{second_sig}"
                ),
                "https://cdn.example.com/token%2F<redacted>%2F<redacted>%2Fapi%2fmanifest%2Fhls_playlist%2F<redacted>"
                    .to_string(),
                vec![chain_secret.as_str(), second_sig.as_str()],
            ),
            (
                format!("https://cdn.example.com%2Fvideoplayback%2F{playback_sig}"),
                "https://cdn.example.com%2Fvideoplayback%2F<redacted>".to_string(),
                vec![playback_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com%2Fvideoplayback2%2Fvideoplayback%2F{playback_sig}"
                ),
                "https://cdn.example.com%2Fvideoplayback2%2Fvideoplayback%2F<redacted>".to_string(),
                vec![playback_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com%2Fv1%2Fplaylist%2F{first_tok}%2Fapi%2Fmanifest%2Fhls_playlist%2F{second_sig}"
                ),
                "https://cdn.example.com%2Fv1%2Fplaylist%2F<redacted>".to_string(),
                vec![first_tok.as_str(), second_sig.as_str()],
            ),
            (
                format!("https://cdn.example.com/token%2F{pre_secret}/v1/playlist/{second_sig}"),
                "https://cdn.example.com/token%2F<redacted>/v1/playlist/<redacted>".to_string(),
                vec![pre_secret.as_str(), second_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com/api/manifest%2Fapi/manifest/hls_playlist/{second_sig}"
                ),
                "https://cdn.example.com/api/manifest%2Fapi/<redacted>".to_string(),
                vec![second_sig.as_str()],
            ),
            (
                format!("https://cdn.example.com/token%2F{pre_secret}"),
                "https://cdn.example.com/token%2F<redacted>".to_string(),
                vec![pre_secret.as_str()],
            ),
            // userinfo 内 %2F の先行マスクと、%2F 署名パス内 '@' の非スキップ回帰（PR #713 レビュー指摘）
            (
                format!(
                    "https://user:{user_pw_prefix}%2Ftoken%2F{user_pw_tail}@cdn.example.com/keep"
                ),
                "https://user:<redacted>/keep".to_string(),
                vec![user_pw_prefix.as_str(), user_pw_tail.as_str()],
            ),
            (
                format!(
                    "https://user:{user_pw_prefix}%2Fapi%2Fmanifest%2Fhls_playlist%2F{user_pw_tail}@cdn.example.com/keep"
                ),
                "https://user:<redacted>".to_string(),
                vec![user_pw_prefix.as_str(), user_pw_tail.as_str()],
            ),
            (
                format!(
                    "https://user:{user_pw_prefix}%2Fapi%2Fmanifest%2Fhls_playlist%2F{user_pw_tail}@cdn.example.com:443%2Fapi%2Fmanifest%2Fhls_playlist%2F{second_sig}"
                ),
                "https://user:<redacted>".to_string(),
                vec![
                    user_pw_prefix.as_str(),
                    user_pw_tail.as_str(),
                    second_sig.as_str(),
                ],
            ),
            // ポート番号 / IPv6 %2F セグメントの ':' と署名値内 '@' の組み合わせ（ラウンド 2 退行防止）
            (
                format!(
                    "https://cdn.example.com:443%2Fapi%2Fmanifest%2Fhls_playlist%2F{at_sig_part1}@{at_sig_part2}"
                ),
                "https://cdn.example.com:<redacted>".to_string(),
                vec![at_sig_part1.as_str(), at_sig_part2.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com:443%2Fapi%2Fmanifest%2Fhls_playlist%2F{at_sig_part1}@{at_sig_part2}/{at_sig_part3}"
                ),
                "https://cdn.example.com:<redacted>".to_string(),
                vec![
                    at_sig_part1.as_str(),
                    at_sig_part2.as_str(),
                    at_sig_part3.as_str(),
                ],
            ),
            (
                format!(
                    "https://cdn.example.com:443%2Fv1%2Fplaylist%2F{at_sig_part1}@{at_sig_part2}.m3u8"
                ),
                "https://cdn.example.com:<redacted>".to_string(),
                vec![at_sig_part1.as_str(), at_sig_part2.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com:443%2Fvideoplayback%2F{at_sig_part1}@{at_sig_part2}"
                ),
                "https://cdn.example.com:<redacted>".to_string(),
                vec![at_sig_part1.as_str(), at_sig_part2.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com:443%2Ftoken%2F{at_sig_part1}@{at_sig_part2}"
                ),
                "https://cdn.example.com:<redacted>".to_string(),
                vec![at_sig_part1.as_str(), at_sig_part2.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com%2Fip%2F2001:db8::1%2Fapi%2Fmanifest%2Fhls_playlist%2F{at_sig_part1}@{at_sig_part2}"
                ),
                "https://cdn.example.com%2Fip%2F2001:<redacted>".to_string(),
                vec![at_sig_part1.as_str(), at_sig_part2.as_str()],
            ),
            (
                format!(
                    "https://user:{user_pw_prefix}%2Ftoken%2F{user_pw_mid}%2Fmid%2Ftoken%2F{user_pw_tail}@cdn.example.com/keep"
                ),
                "https://user:<redacted>/keep".to_string(),
                vec![
                    user_pw_prefix.as_str(),
                    user_pw_mid.as_str(),
                    user_pw_tail.as_str(),
                ],
            ),
            (
                format!(
                    "https://user:{user_pw_prefix}%2Ftoken%2F{user_pw_mid}%2F{user_pw_tail}@cdn.example.com/keep"
                ),
                "https://user:<redacted>@cdn.example.com/keep".to_string(),
                vec![
                    user_pw_prefix.as_str(),
                    user_pw_mid.as_str(),
                    user_pw_tail.as_str(),
                ],
            ),
            (
                format!(
                    "https://x%2Ftoken%2Fa:{user_pw_prefix}%2F{user_pw_tail}@cdn.example.com/keep"
                ),
                "https://x%2Ftoken%2F<redacted>@cdn.example.com/keep".to_string(),
                vec![user_pw_prefix.as_str(), user_pw_tail.as_str()],
            ),
            (
                // col_prefix が <redacted> 終端かつ '@' が消費済みでも中間パスワード断片を残さない（ラウンド 3 修正）
                format!(
                    "https://x%2Ftoken%2Fa:{user_pw_prefix}%2F{user_pw_mid}%2Ftoken%2F{user_pw_tail}@cdn.example.com/keep"
                ),
                "https://x%2Ftoken%2F<redacted>/keep".to_string(),
                vec![
                    user_pw_prefix.as_str(),
                    user_pw_mid.as_str(),
                    user_pw_tail.as_str(),
                ],
            ),
            (
                format!(
                    "https://cdn.example.com%2Fapi%2Fmanifest%2Fhls_playlist%2F{second_sig}@123"
                ),
                "https://cdn.example.com%2Fapi%2Fmanifest%2Fhls_playlist%2F<redacted>".to_string(),
                vec![second_sig.as_str()],
            ),
            (
                format!(
                    "https://cdn.example.com%2Fapi%2Fmanifest%2Fhls_playlist%2F{second_sig}:foo@123"
                ),
                "https://cdn.example.com%2Fapi%2Fmanifest%2Fhls_playlist%2F<redacted>".to_string(),
                vec![second_sig.as_str()],
            ),
            (
                // 入力中のリテラル '>' は url_end 終端だが、直前の署名値は漏れなく伏せられる
                format!(
                    "https://cdn.example.com%2Fapi%2Fmanifest%2Fhls_playlist%2F{second_sig}:<redacted>@123"
                ),
                "https://cdn.example.com%2Fapi%2Fmanifest%2Fhls_playlist%2F<redacted>>@123"
                    .to_string(),
                vec![second_sig.as_str()],
            ),
            (
                format!("https://CORP%2Fuser:{user_pass}@cdn.example.com/keep"),
                "https://CORP%2Fuser:<redacted>@cdn.example.com/keep".to_string(),
                vec![user_pass.as_str()],
            ),
            (
                // "token" は authority 側に入るためパスワードを伏せつつホスト名を保持する
                format!("https://token%2Fuser:{user_pass}@cdn.example.com/keep"),
                "https://token%2Fuser:<redacted>@cdn.example.com/keep".to_string(),
                vec![user_pass.as_str()],
            ),
            (
                // ユーザー名内 %2F の後続セグメントが機微キーに一致する場合でも秘匿値は残らない（フェイルクローズ）
                format!(
                    "https://user%2Ftoken%2F{user_pw_tail}:{user_pass}@cdn.example.com/keep"
                ),
                "https://user%2Ftoken%2F<redacted>/keep".to_string(),
                vec![user_pw_tail.as_str(), user_pass.as_str()],
            ),
            (
                format!(
                    "<https://user:{user_pw_prefix}%2Ftoken%2F{user_pw_tail}@cdn.example.com>"
                ),
                "<https://user:<redacted>>".to_string(),
                vec![user_pw_prefix.as_str(), user_pw_tail.as_str()],
            ),
            (
                format!(
                    "https://user:{user_pw_prefix}%2Ftoken%2F{user_pw_tail}@cdn.example.com#frag"
                ),
                "https://user:<redacted>".to_string(),
                vec![user_pw_prefix.as_str(), user_pw_tail.as_str()],
            ),
        ];

        for (raw, expected, secrets) in cases {
            let redacted = redact_manifest_error_text(&raw);
            for secret in secrets {
                assert!(
                    !redacted.contains(secret),
                    "秘匿値が残存しています ({secret}): {redacted}"
                );
            }
            assert_eq!(redacted, expected, "入力: {raw}");
        }

        // redact_url_userinfo の '?' 終端でクエリ内別 URL の userinfo を誤結合しないことを確認
        let nested =
            format!("https://cdn.example.com?url=https://user:{user_pass}@other.example.com");
        let nested_redacted = redact_ytdl_sensitive_text(&nested);
        assert!(!nested_redacted.contains(&user_pass));
        assert_eq!(
            nested_redacted,
            "https://cdn.example.com?url=https://user:<redacted>@other.example.com"
        );
    }
}
