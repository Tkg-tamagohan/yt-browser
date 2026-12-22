use crate::error::YtbError;

use super::SubtitleCue;
/// WebVTT 本文をキュー列へ変換する。cue settings と inline tag は表示へ使わない。
pub fn parse_webvtt(input: &str) -> Result<Vec<SubtitleCue>, YtbError> {
    let text = input.strip_prefix('\u{feff}').unwrap_or(input);
    if !text.starts_with("WEBVTT") {
        return Err(YtbError::InvalidInput(
            "WebVTT ヘッダがありません".to_string(),
        ));
    }
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    for block in normalized.split("\n\n").skip(1) {
        parse_cue_block(block, &mut cues);
    }
    if cues.is_empty() {
        return Err(YtbError::InvalidInput(
            "WebVTT に表示可能なキューがありません".to_string(),
        ));
    }
    Ok(cues)
}

fn parse_cue_block(block: &str, cues: &mut Vec<SubtitleCue>) {
    let mut lines = block.lines().filter(|line| !line.trim().is_empty());
    let Some(mut first) = lines.next() else {
        return;
    };
    if first.starts_with("NOTE") || first == "STYLE" || first == "REGION" {
        return;
    }
    if !first.contains("-->") {
        let Some(timing) = lines.next() else {
            return;
        };
        first = timing;
    }
    let Some((start_seconds, end_seconds)) = parse_timing_line(first) else {
        return;
    };
    let text_lines = lines
        .map(|line| decode_entities(&strip_tags(line)))
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    if text_lines.is_empty() || end_seconds <= start_seconds {
        return;
    }
    cues.push(SubtitleCue {
        start_seconds,
        end_seconds,
        lines: text_lines,
    });
}

fn parse_timing_line(line: &str) -> Option<(f64, f64)> {
    let mut parts = line.split_whitespace();
    let start = parse_timestamp(parts.next()?)?;
    if parts.next()? != "-->" {
        return None;
    }
    let end = parse_timestamp(parts.next()?)?;
    Some((start, end))
}

pub(super) fn parse_timestamp(input: &str) -> Option<f64> {
    let parts = input.split(':').collect::<Vec<_>>();
    if parts.len() != 2 && parts.len() != 3 {
        return None;
    }
    let hours = if parts.len() == 3 {
        parse_ascii_digits(parts[0])?
    } else {
        0
    };
    let minutes_index = usize::from(parts.len() == 3);
    if parts[minutes_index].len() != 2 {
        return None;
    }
    let minutes = parse_ascii_digits(parts[minutes_index])?;
    let seconds_part = parts[minutes_index + 1];
    let (seconds_text, fraction_text) = seconds_part.split_once('.')?;
    if seconds_text.len() != 2 || fraction_text.len() != 3 {
        return None;
    }
    let seconds = parse_ascii_digits(seconds_text)?;
    let millis = parse_ascii_digits(fraction_text)?;
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    let whole_seconds = hours
        .checked_mul(3600)?
        .checked_add(minutes * 60)?
        .checked_add(seconds)?;
    Some(whole_seconds as f64 + millis as f64 / 1000.0)
}

fn parse_ascii_digits(input: &str) -> Option<u64> {
    if input.is_empty() || !input.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    input.parse().ok()
}

fn strip_tags(line: &str) -> String {
    let mut output = String::new();
    let mut in_tag = false;
    for character in line.chars() {
        match character {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => output.push(character),
            _ => {}
        }
    }
    output
}

pub(super) fn decode_entities(input: &str) -> String {
    let mut output = String::new();
    let mut rest = input;
    while let Some(ampersand) = rest.find('&') {
        output.push_str(&rest[..ampersand]);
        let entity_start = &rest[ampersand..];
        let Some(semicolon) = entity_start.find(';') else {
            output.push('&');
            rest = &entity_start[1..];
            continue;
        };
        if semicolon > 32 {
            output.push('&');
            rest = &entity_start[1..];
            continue;
        }
        let entity = &entity_start[1..semicolon];
        if let Some(decoded) = decode_entity(entity) {
            output.push_str(&decoded);
            rest = &entity_start[semicolon + 1..];
        } else {
            output.push('&');
            rest = &entity_start[1..];
        }
    }
    output.push_str(rest);
    output
}

fn decode_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => return Some("&".to_string()),
        "lt" => return Some("<".to_string()),
        "gt" => return Some(">".to_string()),
        "quot" => return Some("\"".to_string()),
        "apos" => return Some("'".to_string()),
        "nbsp" => return Some("\u{a0}".to_string()),
        "lrm" => return Some("\u{200e}".to_string()),
        "rlm" => return Some("\u{200f}".to_string()),
        _ => {}
    }
    let (digits, radix) = if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        (hex, 16)
    } else {
        (entity.strip_prefix('#')?, 10)
    };
    if digits.is_empty() || !digits.chars().all(|character| character.is_digit(radix)) {
        return None;
    }
    let value = u32::from_str_radix(digits, radix).ok()?;
    char::from_u32(value).map(|character| character.to_string())
}
