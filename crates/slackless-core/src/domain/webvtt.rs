//! WebVTT transcript parser and Slack audio/video clip transcript extractors.

use crate::types::{File, TranscriptCue};

/// Extract inline transcript text from Slack clip metadata (`transcription.preview.content`,
/// `transcription.text`, `transcript`, or `file.preview` on audio/video clips).
pub fn inline_clip_transcript(file: &File) -> Option<String> {
    if let Some(t) = file.extra.get("transcription") {
        if let Some(s) = t
            .get("preview")
            .and_then(|p| p.get("content"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            return Some(s.trim().to_owned());
        }
        if let Some(s) = t
            .get("text")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            return Some(s.trim().to_owned());
        }
    }
    if let Some(s) = file
        .extra
        .get("transcript")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        return Some(s.trim().to_owned());
    }
    file.preview
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Validate that `raw` is a trimmed `http://` or `https://` URL (case-insensitive) with a
/// non-empty host component.
fn valid_http_vtt_url(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let rest = if trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        &trimmed[8..]
    } else if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
    {
        &trimmed[7..]
    } else {
        return None;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return None;
    }
    Some(trimmed)
}

/// Optional WebVTT URL (`vtt` or `transcription.vtt`) for lazy transcript loading.
pub fn clip_vtt_url(file: &File) -> Option<String> {
    file.extra
        .get("vtt")
        .and_then(|v| v.as_str())
        .and_then(valid_http_vtt_url)
        .or_else(|| {
            file.extra
                .get("transcription")
                .and_then(|t| t.get("vtt"))
                .and_then(|v| v.as_str())
                .and_then(valid_http_vtt_url)
        })
        .map(ToOwned::to_owned)
}

/// Parse a WebVTT / SRT timestamp token (`HH:MM:SS.mmm`, `MM:SS.mmm`, with `.` or `,`
/// fractional separator) into seconds.
pub fn parse_webvtt_timestamp(token: &str) -> Option<f64> {
    let trimmed = token.trim().replace(',', ".");
    let parts: Vec<&str> = trimmed.split(':').collect();
    let (hours, mins, secs) = match parts.as_slice() {
        [m, s] => (0.0, m.parse::<f64>().ok()?, s.parse::<f64>().ok()?),
        [h, m, s] => (
            h.parse::<f64>().ok()?,
            m.parse::<f64>().ok()?,
            s.parse::<f64>().ok()?,
        ),
        _ => return None,
    };
    if !hours.is_finite()
        || !mins.is_finite()
        || !secs.is_finite()
        || hours < 0.0
        || mins < 0.0
        || secs < 0.0
    {
        return None;
    }
    Some(hours * 3600.0 + mins * 60.0 + secs)
}

fn is_vtt_block_keyword(trimmed: &str, keyword: &str) -> bool {
    trimmed
        .strip_prefix(keyword)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

fn is_vtt_header_or_meta_block(trimmed: &str) -> bool {
    is_vtt_block_keyword(trimmed, "WEBVTT")
        || is_vtt_block_keyword(trimmed, "NOTE")
        || is_vtt_block_keyword(trimmed, "STYLE")
        || is_vtt_block_keyword(trimmed, "REGION")
}

/// Strip inline WebVTT cue markup (`<v Speaker>`, `<i>`, `<b>`, `<c>`, `<00:00:01.000>`) and
/// decode common HTML entities into clean display text.
fn clean_webvtt_cue_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let after_lt = &rest[lt + 1..];
        if let Some(gt) = after_lt.find('>')
            && !after_lt[..gt].contains('<')
        {
            rest = &after_lt[gt + 1..];
        } else {
            out.push('<');
            rest = after_lt;
        }
    }
    out.push_str(rest);
    // Decode `&amp;` last so double-escaped entities like `&amp;lt;` decode to `&lt;`, not `<`.
    let decoded = out
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&amp;", "&");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Parse a WebVTT document into timed [`TranscriptCue`] entries (`start_secs`, `end_secs`, `text`),
/// skipping `WEBVTT` headers, `NOTE`/`STYLE`/`REGION` blocks, cue identifiers, and cue settings.
pub fn parse_webvtt_cues(raw: &str) -> Vec<TranscriptCue> {
    let normalized = raw
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut cues = Vec::new();
    let lines: Vec<&str> = normalized.lines().collect();
    let mut i = 0usize;

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        // Skip WEBVTT header / NOTE / STYLE / REGION blocks until the next blank line.
        if is_vtt_header_or_meta_block(trimmed) {
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                i += 1;
            }
            continue;
        }

        // Optional cue identifier line before the timestamp line.
        let timing_line = if trimmed.contains("-->") {
            trimmed
        } else if i + 1 < lines.len() && lines[i + 1].contains("-->") {
            i += 1;
            lines[i].trim()
        } else {
            i += 1;
            continue;
        };

        let Some((lhs, rhs)) = timing_line.split_once("-->") else {
            i += 1;
            continue;
        };
        let start_token = lhs.split_whitespace().next().unwrap_or("");
        let end_token = rhs.split_whitespace().next().unwrap_or("");
        let (Some(start_secs), Some(end_secs)) = (
            parse_webvtt_timestamp(start_token),
            parse_webvtt_timestamp(end_token),
        ) else {
            i += 1;
            continue;
        };

        i += 1;
        let mut payload = Vec::new();
        while i < lines.len() {
            let line = lines[i].trim();
            if line.is_empty() {
                break;
            }
            payload.push(line);
            i += 1;
        }

        let text = clean_webvtt_cue_text(&payload.join(" "));
        if !text.is_empty() {
            cues.push(TranscriptCue {
                start_secs,
                end_secs: end_secs.max(start_secs),
                text,
            });
        }
    }

    cues
}

/// Strip WebVTT headers, cue numbers, and timestamp arrows into clean readable transcript text.
pub fn parse_webvtt(raw: &str) -> String {
    let cues = parse_webvtt_cues(raw);
    if !cues.is_empty() {
        return TranscriptCue::plain_text(&cues);
    }
    let mut lines = Vec::new();
    for line in raw.trim_start_matches('\u{feff}').lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || is_vtt_header_or_meta_block(trimmed)
            || trimmed.contains("-->")
            || trimmed.chars().all(|c| c.is_ascii_digit())
        {
            continue;
        }
        let cleaned = clean_webvtt_cue_text(trimmed);
        if !cleaned.is_empty() {
            lines.push(cleaned);
        }
    }
    lines.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_webvtt_strips_headers_notes_cue_ids_and_timestamps() {
        let vtt = "\
WEBVTT - Clip Transcript

NOTE generated automatically

1
00:00:00.000 --> 00:00:02.500
Hello everyone,

2
00:00:02.500 --> 00:00:05.000
let's ship it today.
";
        assert_eq!(parse_webvtt(vtt), "Hello everyone, let's ship it today.");
        assert_eq!(parse_webvtt("WEBVTT\n\n"), "");
    }

    #[test]
    fn parse_webvtt_cues_preserves_timestamps_settings_multiline_and_tags() {
        let vtt = "\u{feff}WEBVTT
Kind: captions
Language: en

STYLE
::cue { color: white; }

NOTE
multi-line comment
still ignored

cue-1
00:01.250 --> 00:04.500 align:start position:0%
<v Alice>Hello <i>everyone</i> &amp; welcome,</v>
let's check the <c.hi>metrics</c>.

2
01:02:03,500 --> 01:02:07,000
Second cue after an hour.
";
        let cues = parse_webvtt_cues(vtt);
        assert_eq!(cues.len(), 2);
        assert!((cues[0].start_secs - 1.25).abs() < 1e-6);
        assert!((cues[0].end_secs - 4.5).abs() < 1e-6);
        assert_eq!(
            cues[0].text,
            "Hello everyone & welcome, let's check the metrics."
        );

        assert!((cues[1].start_secs - 3723.5).abs() < 1e-6);
        assert!((cues[1].end_secs - 3727.0).abs() < 1e-6);
        assert_eq!(cues[1].text, "Second cue after an hour.");

        assert_eq!(
            parse_webvtt(vtt),
            "Hello everyone & welcome, let's check the metrics. Second cue after an hour."
        );
    }

    #[test]
    fn inline_clip_transcript_and_vtt_url_follow_precedence() {
        let mut file = File {
            preview: Some("  preview fallback  ".into()),
            ..Default::default()
        };
        assert_eq!(
            inline_clip_transcript(&file).as_deref(),
            Some("preview fallback")
        );
        assert_eq!(clip_vtt_url(&file), None);

        file.extra.insert("transcript".into(), json!("direct text"));
        assert_eq!(
            inline_clip_transcript(&file).as_deref(),
            Some("direct text")
        );

        file.extra.insert(
            "transcription".into(),
            json!({
                "text": "transcription text",
                "vtt": "https://files.slack.com/clip.vtt"
            }),
        );
        assert_eq!(
            inline_clip_transcript(&file).as_deref(),
            Some("transcription text")
        );
        assert_eq!(
            clip_vtt_url(&file).as_deref(),
            Some("https://files.slack.com/clip.vtt")
        );

        file.extra.insert(
            "transcription".into(),
            json!({
                "preview": { "content": "  preview content wins  " },
                "text": "transcription text"
            }),
        );
        assert_eq!(
            inline_clip_transcript(&file).as_deref(),
            Some("preview content wins")
        );

        // Non-http URL is ignored.
        file.extra.insert("vtt".into(), json!("file:///etc/passwd"));
        assert_eq!(clip_vtt_url(&file), None);
    }

    #[test]
    fn clip_vtt_url_validates_http_urls_before_falling_back_to_transcription_vtt() {
        let fallback = "https://files.slack.com/fallback.vtt";
        for invalid_top_level in [
            "",
            "   ",
            "http-not-a-url",
            "https-not-a-url",
            "http:files.slack.com/clip.vtt",
            "http://",
            "https://",
            "https:///path-only.vtt",
            "https://?query=only",
            "https://#frag",
            "https://   /clip.vtt",
            "file:///etc/passwd",
            "ftp://files.slack.com/clip.vtt",
            "javascript:alert(1)",
            "åäöåäöåäö",
        ] {
            let mut file = File::default();
            file.extra.insert("vtt".into(), json!(invalid_top_level));
            file.extra
                .insert("transcription".into(), json!({ "vtt": fallback }));
            assert_eq!(
                clip_vtt_url(&file).as_deref(),
                Some(fallback),
                "invalid top-level vtt {invalid_top_level:?} must fall through to transcription.vtt"
            );

            // Without a valid fallback, the invalid URL returns None.
            file.extra.remove("transcription");
            assert_eq!(
                clip_vtt_url(&file),
                None,
                "invalid standalone vtt {invalid_top_level:?} must be rejected"
            );
        }

        // Invalid transcription.vtt is also rejected.
        let mut bad_nested = File::default();
        bad_nested.extra.insert("vtt".into(), json!(""));
        bad_nested
            .extra
            .insert("transcription".into(), json!({ "vtt": "http-not-a-url" }));
        assert_eq!(clip_vtt_url(&bad_nested), None);

        // Case-insensitive HTTP/HTTPS schemes and surrounding whitespace are accepted, and a
        // valid top-level `vtt` wins over `transcription.vtt`.
        let mut valid_both = File::default();
        valid_both
            .extra
            .insert("vtt".into(), json!("  HTTPS://cdn.slack.com/top.vtt  "));
        valid_both
            .extra
            .insert("transcription".into(), json!({ "vtt": fallback }));
        assert_eq!(
            clip_vtt_url(&valid_both).as_deref(),
            Some("HTTPS://cdn.slack.com/top.vtt")
        );

        let mut upper_http = File::default();
        upper_http.extra.insert(
            "transcription".into(),
            json!({ "vtt": "HTTP://files.slack.com:8080/clip.vtt?sig=1" }),
        );
        assert_eq!(
            clip_vtt_url(&upper_http).as_deref(),
            Some("HTTP://files.slack.com:8080/clip.vtt?sig=1")
        );
    }

    #[test]
    fn clean_entities_do_not_double_decode_and_cue_ids_with_keyword_prefixes_survive() {
        let vtt = "WEBVTT\r\
\r\
NOTE-1\r\
00:00:01.000 --> 00:00:00.500\r\
Use &amp;lt;tag&amp;gt; and &quot;quotes&quot; &nbsp; here\r\
\r\
STYLE_2\r\
00:00:02.000 --> 00:00:04.000\r\
REGION1 cue text\r\
";
        let cues = parse_webvtt_cues(vtt);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start_secs, 1.0);
        // end_secs is clamped up to start_secs when reversed.
        assert_eq!(cues[0].end_secs, 1.0);
        assert_eq!(cues[0].text, "Use &lt;tag&gt; and \"quotes\" here");
        assert_eq!(cues[1].text, "REGION1 cue text");

        // Fallback plain-text mode preserves words starting with NOTE/STYLE/REGION.
        assert_eq!(
            parse_webvtt("WEBVTT\n\nNOTE ignore this\nNOTES: keep this\nSTYLES stay"),
            "NOTES: keep this STYLES stay"
        );

        // Unclosed `<` in plain cue text (e.g. comparison operator) does not truncate the cue.
        let unclosed =
            "WEBVTT\n\n00:00:00.000 --> 00:00:03.000\nif x < 5 then <v Bob>ship it</v>\n";
        let unclosed_cues = parse_webvtt_cues(unclosed);
        assert_eq!(unclosed_cues.len(), 1);
        assert_eq!(unclosed_cues[0].text, "if x < 5 then ship it");
    }

    #[test]
    fn parse_webvtt_timestamp_rejects_invalid_and_negative_tokens() {
        assert_eq!(parse_webvtt_timestamp(""), None);
        assert_eq!(parse_webvtt_timestamp("12"), None);
        assert_eq!(parse_webvtt_timestamp("01:02:03:04"), None);
        assert_eq!(parse_webvtt_timestamp("-01:00.000"), None);
        assert_eq!(parse_webvtt_timestamp("00:-01.000"), None);
        assert_eq!(parse_webvtt_timestamp("NaN:00"), None);
        assert_eq!(parse_webvtt_timestamp("inf:00"), None);
        assert_eq!(parse_webvtt_timestamp("00:00.000"), Some(0.0));
        assert_eq!(parse_webvtt_timestamp("01:02,250"), Some(62.25));
    }
}
