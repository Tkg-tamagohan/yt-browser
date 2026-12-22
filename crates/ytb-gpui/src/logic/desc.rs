//! 概要欄テキストの分割ロジック（FR-33、仕様決定 BB）。
//!
//! `http(s)` URL と `mm:ss` / `h:mm:ss` 時刻表記を区切る。
//! URL 末尾の句読点や対応しない閉じ括弧は文脈側へ戻す。

/// 概要欄の分割要素。
#[derive(Clone, Debug, PartialEq)]
pub enum DescSegment {
    Text(String),
    Url { text: String, url: String },
    Seek { text: String, seconds: f64 },
}

fn is_url_body_char(ch: char) -> bool {
    ch.is_ascii()
        && !ch.is_ascii_whitespace()
        && !matches!(ch, '<' | '>' | '"' | '\'')
        && !ch.is_ascii_control()
}

fn is_trail_punct(ch: char) -> bool {
    matches!(ch, '.' | ',' | ';' | ':' | '!' | '?')
}

fn matching_open(close: char) -> Option<char> {
    match close {
        ')' => Some('('),
        ']' => Some('['),
        '}' => Some('{'),
        _ => None,
    }
}

/// URL 候補から末尾の句読点や対応しない閉じ括弧を分離する。
fn split_url_tail(raw: &str) -> (&str, &str) {
    let mut url = raw;
    loop {
        if let Some(last) = url.chars().next_back() {
            if is_trail_punct(last) {
                url = &url[..url.len() - last.len_utf8()];
                continue;
            }
            if let Some(open) = matching_open(last) {
                let closes = url.chars().filter(|&c| c == last).count();
                let opens = url.chars().filter(|&c| c == open).count();
                if closes > opens {
                    url = &url[..url.len() - last.len_utf8()];
                    continue;
                }
            }
        }
        break;
    }
    (url, &raw[url.len()..])
}

/// 位置 `idx` から `h:mm:ss` または `mm:ss` に一致するか検証し、一致長と秒数を返す。
fn match_timestamp_at(text: &str, idx: usize) -> Option<(usize, f64)> {
    let bytes = text.as_bytes();
    // 直前が数字またはコロンなら対象外
    if idx > 0 {
        let prev = bytes[idx - 1];
        if prev.is_ascii_digit() || prev == b':' {
            return None;
        }
    }
    let rest = &bytes[idx..];
    // 先頭 1〜3 桁の数字
    let mut d1 = 0;
    while d1 < rest.len() && d1 < 3 && rest[d1].is_ascii_digit() {
        d1 += 1;
    }
    if d1 == 0 || rest.get(d1) != Some(&b':') {
        return None;
    }
    // 次の 2 桁（00..=59）
    let p2 = d1 + 1;
    if p2 + 2 > rest.len()
        || !rest[p2].is_ascii_digit()
        || !rest[p2 + 1].is_ascii_digit()
        || rest[p2] > b'5'
    {
        return None;
    }
    let mut end = p2 + 2;
    let mut has_third = false;
    // 任意で `:ss`（00..=59）
    if rest.get(end) == Some(&b':') {
        let p3 = end + 1;
        if p3 + 2 <= rest.len()
            && rest[p3].is_ascii_digit()
            && rest[p3 + 1].is_ascii_digit()
            && rest[p3] <= b'5'
        {
            end = p3 + 2;
            has_third = true;
        }
    }
    // 直後が数字またはコロンなら対象外（例: 12:34:567 や 1:2:3）
    if let Some(&next) = rest.get(end) {
        if next.is_ascii_digit() || next == b':' {
            return None;
        }
    }
    let n1: f64 = text[idx..idx + d1].parse().ok()?;
    let n2: f64 = text[idx + p2..idx + p2 + 2].parse().ok()?;
    let seconds = if has_third {
        let n3: f64 = text[idx + p2 + 3..idx + p2 + 5].parse().ok()?;
        n1 * 3600.0 + n2 * 60.0 + n3
    } else {
        n1 * 60.0 + n2
    };
    Some((end, seconds))
}

/// 概要欄本文を `Text` / `Url` / `Seek` セグメントへ分割する。
pub fn parse_description(text: &str) -> Vec<DescSegment> {
    let mut segs: Vec<DescSegment> = Vec::new();
    let mut last = 0usize;
    let mut i = 0usize;
    let bytes = text.as_bytes();

    while i < bytes.len() {
        // 1) http:// または https:// を優先走査
        if text[i..].starts_with("https://") || text[i..].starts_with("http://") {
            let prefix_len = if text[i..].starts_with("https://") {
                8
            } else {
                7
            };
            let mut end = i + prefix_len;
            for ch in text[end..].chars() {
                if is_url_body_char(ch) {
                    end += ch.len_utf8();
                } else {
                    break;
                }
            }
            if end > i + prefix_len {
                if i > last {
                    push_text(&mut segs, &text[last..i]);
                }
                let raw = &text[i..end];
                let (url, rest) = split_url_tail(raw);
                if !url.is_empty() {
                    segs.push(DescSegment::Url {
                        text: url.to_string(),
                        url: url.to_string(),
                    });
                }
                if !rest.is_empty() {
                    push_text(&mut segs, rest);
                }
                i = end;
                last = end;
                continue;
            }
        }

        // 2) 時刻表記（mm:ss / h:mm:ss）
        if bytes[i].is_ascii_digit() {
            if let Some((len, seconds)) = match_timestamp_at(text, i) {
                if i > last {
                    push_text(&mut segs, &text[last..i]);
                }
                segs.push(DescSegment::Seek {
                    text: text[i..i + len].to_string(),
                    seconds,
                });
                i += len;
                last = i;
                continue;
            }
        }

        // 次の文字へ進む
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
        i += ch.len_utf8();
    }

    if last < text.len() {
        push_text(&mut segs, &text[last..]);
    }
    segs
}

fn push_text(segs: &mut Vec<DescSegment>, chunk: &str) {
    if chunk.is_empty() {
        return;
    }
    if let Some(DescSegment::Text(prev)) = segs.last_mut() {
        prev.push_str(chunk);
    } else {
        segs.push(DescSegment::Text(chunk.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DS-01: URL と括弧・句読点・非 ASCII 終端の分離。
    #[test]
    fn ds_01_url_tail_and_non_ascii_boundary() {
        let segs =
            parse_description("(https://en.wikipedia.org/wiki/Foo_(bar)), https://x.com/aを参照。");
        assert_eq!(
            segs,
            vec![
                DescSegment::Text("(".into()),
                DescSegment::Url {
                    text: "https://en.wikipedia.org/wiki/Foo_(bar)".into(),
                    url: "https://en.wikipedia.org/wiki/Foo_(bar)".into(),
                },
                DescSegment::Text("), ".into()),
                DescSegment::Url {
                    text: "https://x.com/a".into(),
                    url: "https://x.com/a".into(),
                },
                DescSegment::Text("を参照。".into()),
            ]
        );
    }

    /// DS-02: mm:ss / h:mm:ss 抽出と誤爆防止（16:9, URL 内 12:34）。
    #[test]
    fn ds_02_timestamps_and_non_matches() {
        let segs =
            parse_description("0:00 Intro\n1:02:03 Main\n画面比 16:9 https://example.com/?t=12:34");
        assert_eq!(
            segs,
            vec![
                DescSegment::Seek {
                    text: "0:00".into(),
                    seconds: 0.0,
                },
                DescSegment::Text(" Intro\n".into()),
                DescSegment::Seek {
                    text: "1:02:03".into(),
                    seconds: 3723.0,
                },
                DescSegment::Text(" Main\n画面比 16:9 ".into()),
                DescSegment::Url {
                    text: "https://example.com/?t=12:34".into(),
                    url: "https://example.com/?t=12:34".into(),
                },
            ]
        );
    }
}
