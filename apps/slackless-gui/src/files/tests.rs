use gpui_kit::assets::IconName;
use gpui_kit::component::v_flex;
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    self, IntoElement, ParentElement as _, Render, Styled as _, TestAppContext, Window,
};
use slackless_core::types::{File, FileId, FileMode};

use super::gallery::{COMPACT_BELOW, WIDE_FROM, gallery_tiles_for_dims};
use super::meta::{
    FileTileTone, INLINE_MAX_BYTES, ImageSurface, MAX_THUMB_H, MAX_THUMB_W,
    SNIPPET_MAX_EXPANDED_LINES, audio_wave_bars, clip_vtt_url, download_url,
    external_provider_label, external_subtitle, file_ext, file_icon_kind, file_name, fit,
    format_duration, human_size, image_dimensions, inline_allowed, inline_clip_transcript,
    is_audio, is_decodable_image_url, is_snippet, is_video, media_duration_ms, parse_webvtt,
    remote_thumbnail, remote_thumbnail_for_box, resolve_video_preview_size, single_image_box,
    snippet_hidden_lines, snippet_is_truncated, snippet_lines, snippet_visible_and_omitted,
    video_dimensions, video_playback_url, video_poster_url,
};
use super::snippet::{SnippetCard, SnippetStore};
use crate::blockkit::serde_json::json;

#[test]
fn human_size_fit_and_inline_limits() {
    assert_eq!(human_size(-50), "0 B");
    assert_eq!(human_size(0), "0 B");
    assert_eq!(human_size(512), "512 B");
    assert_eq!(human_size(1024), "1.0 KiB");
    assert_eq!(human_size(52 * 1024), "52.0 KiB");
    assert_eq!(human_size(2 * 1024 * 1024 + 300 * 1024), "2.3 MiB");

    // `fit` preserves aspect ratio, never upscales small images, and falls back on missing/invalid dims.
    assert_eq!(fit(Some(200), Some(100)), (200., 100.));
    assert_eq!(fit(Some(720), Some(360)), (360., 180.));
    let (pw, ph) = fit(Some(400), Some(800));
    assert!((pw - 120.).abs() < 0.01 && (ph - 240.).abs() < 0.01);
    assert_eq!(fit(None, None), (MAX_THUMB_W, MAX_THUMB_H));
    assert_eq!(fit(Some(0), Some(100)), (MAX_THUMB_W, MAX_THUMB_H));
    assert_eq!(fit(Some(-10), Some(100)), (MAX_THUMB_W, MAX_THUMB_H));

    // Inline size limit honors `show_large`.
    let small = File {
        size: Some(INLINE_MAX_BYTES),
        ..Default::default()
    };
    let big = File {
        size: Some(INLINE_MAX_BYTES + 1),
        ..Default::default()
    };
    assert!(inline_allowed(&small, false));
    assert!(!inline_allowed(&big, false));
    assert!(inline_allowed(&big, true));
}

#[test]
fn video_dimensions_and_preview_aspect_ratio_fallbacks() {
    // 1. `thumb_video_w` / `thumb_video_h` used when `original_w/h` are absent (common on Slack Clips).
    let mut portrait_clip = File {
        id: FileId::from("F0PORT"),
        mimetype: Some("video/mp4".into()),
        ..Default::default()
    };
    portrait_clip
        .extra
        .insert("thumb_video_w".into(), json!(405));
    portrait_clip
        .extra
        .insert("thumb_video_h".into(), json!(720));
    assert_eq!(video_dimensions(&portrait_clip), Some((405, 720)));
    let (w, h) = resolve_video_preview_size(video_dimensions(&portrait_clip), None, None);
    assert!((w - 135.).abs() < 0.05 && (h - 240.).abs() < 0.05);

    // 2. Falls back to `thumb_480_w/h` and `thumb_360_w/h` and ignores non-positive `original_w/h`.
    let thumb_only = File {
        id: FileId::from("F0T480"),
        original_w: Some(0),
        original_h: Some(0),
        thumb_480_w: Some(480),
        thumb_480_h: Some(270),
        ..Default::default()
    };
    assert_eq!(video_dimensions(&thumb_only), Some((480, 270)));
    let (w, h) = resolve_video_preview_size(video_dimensions(&thumb_only), None, None);
    assert!((w - 360.).abs() < 0.05 && (h - 202.5).abs() < 0.05);

    // 3. Honors 90/270-degree EXIF rotation on `original_w/h`.
    let mut rotated = File {
        id: FileId::from("F0ROT"),
        original_w: Some(1920),
        original_h: Some(1080),
        ..Default::default()
    };
    rotated.extra.insert("image_exif_rotation".into(), json!(6));
    assert_eq!(video_dimensions(&rotated), Some((1080, 1920)));

    // 4. When Slack omits all dimension metadata, decoded poster dimensions set the preview aspect ratio.
    let (pw, ph) = resolve_video_preview_size(None, Some((720, 1280)), None);
    assert!((pw - 135.).abs() < 0.05 && (ph - 240.).abs() < 0.05);

    // 5. If poster orientation contradicts unrotated metadata, poster orientation wins; live player dims win over all.
    let (ow, oh) = resolve_video_preview_size(Some((1920, 1080)), Some((405, 720)), None);
    assert!((ow - 135.).abs() < 0.05 && (oh - 240.).abs() < 0.05);
    let (sw, sh) =
        resolve_video_preview_size(Some((1920, 1080)), Some((405, 720)), Some((1080, 1080)));
    assert!((sw - 240.).abs() < 0.05 && (sh - 240.).abs() < 0.05);
}

#[test]
fn single_image_box_matches_slack_surfaces_and_preserves_aspect() {
    // (case, dims, surface, expected box (w, h), expected inner img (w, h))
    type ImageCase = (
        &'static str,
        Option<(i64, i64)>,
        ImageSurface,
        (f32, f32),
        (f32, f32),
    );
    let cases: &[ImageCase] = &[
        (
            "channel 16:9 landscape fills 235pt height",
            Some((1920, 1080)),
            ImageSurface::Channel,
            (417.0, 235.0),
            (417.0, 234.56),
        ),
        (
            "channel wide 1.82:1 matches QA2 427x235",
            Some((1818, 1000)),
            ImageSurface::Channel,
            (427.0, 235.0),
            (427.0, 234.87),
        ),
        (
            "channel 480x60 terminal strip letterboxes to 480x108 keeping 8:1 aspect",
            Some((480, 60)),
            ImageSurface::Channel,
            (480.0, 108.0),
            (480.0, 60.0),
        ),
        (
            "channel 1912x240 ultra-wide caps width at 716 and letterboxes to 108pt height",
            Some((1912, 240)),
            ImageSurface::Channel,
            (716.0, 108.0),
            (716.0, 89.87),
        ),
        (
            "channel portrait caps at 354pt height",
            Some((1080, 1920)),
            ImageSurface::Channel,
            (199.0, 354.0),
            (199.0, 353.78),
        ),
        (
            "channel square caps at 314x314",
            Some((800, 800)),
            ImageSurface::Channel,
            (314.0, 314.0),
            (314.0, 314.0),
        ),
        (
            "channel tiny image stays unscaled inside 108x108 min frame",
            Some((80, 50)),
            ImageSurface::Channel,
            (108.0, 108.0),
            (80.0, 50.0),
        ),
        (
            "thread 16:9 landscape caps at 154pt height",
            Some((1920, 1080)),
            ImageSurface::Thread,
            (273.0, 154.0),
            (273.0, 153.56),
        ),
        (
            "thread wide screenshot matches QA2 376x154",
            Some((2442, 1000)),
            ImageSurface::Thread,
            (376.0, 154.0),
            (376.0, 153.97),
        ),
        (
            "thread portrait caps at 276pt height",
            Some((1080, 1920)),
            ImageSurface::Thread,
            (155.0, 276.0),
            (155.0, 275.56),
        ),
        (
            "thread square caps at 206x206",
            Some((800, 800)),
            ImageSurface::Thread,
            (206.0, 206.0),
            (206.0, 206.0),
        ),
    ];

    for &(case, dims, surface, (exp_bw, exp_bh), (exp_iw, exp_ih)) in cases {
        let got = single_image_box(dims, surface);
        assert!(
            (got.box_w - exp_bw).abs() < 0.2 && (got.box_h - exp_bh).abs() < 0.2,
            "{case}: box expected ({exp_bw}, {exp_bh}), got ({}, {})",
            got.box_w,
            got.box_h
        );
        assert!(
            (got.img_w - exp_iw).abs() < 0.2 && (got.img_h - exp_ih).abs() < 0.2,
            "{case}: img expected ({exp_iw}, {exp_ih}), got ({}, {})",
            got.img_w,
            got.img_h
        );
        if let Some((w, h)) = dims {
            let src_ratio = w as f32 / h as f32;
            let dst_ratio = got.img_w / got.img_h;
            assert!(
                (src_ratio - dst_ratio).abs() < 0.02,
                "{case}: aspect ratio drifted ({src_ratio} vs {dst_ratio})"
            );
        }
    }

    // `image_dimensions` uses matched dimension pairs and applies 90/270-degree EXIF rotation.
    let mut rotated = File {
        id: FileId::from("F0IMG_ROT"),
        original_w: Some(1920),
        original_h: Some(1080),
        ..Default::default()
    };
    rotated.extra.insert("image_exif_rotation".into(), json!(6));
    assert_eq!(image_dimensions(&rotated), Some((1080, 1920)));
}

#[test]
fn file_classification_naming_urls_and_icon_kinds() {
    let bare = File {
        id: FileId::from("F0BARE"),
        ..Default::default()
    };
    assert_eq!(file_name(&bare), "F0BARE");
    assert_eq!(file_ext(&bare, "bin"), "bin");
    assert_eq!(download_url(&bare), None);
    assert_eq!(remote_thumbnail(&bare), None);
    assert!(!is_audio(&bare));
    assert!(!is_video(&bare));
    assert!(!is_snippet(&bare));
    assert_eq!(file_icon_kind(&bare), (IconName::File, FileTileTone::Link));

    let titled = File {
        id: FileId::from("F0TITLE"),
        title: Some("Design Spec".into()),
        url_private: Some("https://files.slack.com/priv".into()),
        ..Default::default()
    };
    assert_eq!(file_name(&titled), "Design Spec");
    assert_eq!(
        download_url(&titled).as_deref(),
        Some("https://files.slack.com/priv")
    );

    let downloadable = File {
        id: FileId::from("F0DL"),
        name: Some("report.pdf".into()),
        filetype: Some("pdf".into()),
        url_private: Some("https://files.slack.com/priv".into()),
        url_private_download: Some("https://files.slack.com/dl".into()),
        ..Default::default()
    };
    assert_eq!(file_name(&downloadable), "report.pdf");
    assert_eq!(file_ext(&downloadable, "txt"), "pdf");
    assert_eq!(
        download_url(&downloadable).as_deref(),
        Some("https://files.slack.com/dl")
    );
    assert_eq!(
        file_icon_kind(&downloadable),
        (IconName::FileText, FileTileTone::Danger)
    );

    // Extension inferred from filename when `filetype` is absent.
    let by_name = File {
        name: Some("archive.tar.gz".into()),
        ..Default::default()
    };
    assert_eq!(file_ext(&by_name, "bin"), "gz");

    // Thumbnail preference: GIF animated thumbs win over static thumbs; non-image ignored.
    let img = File {
        mimetype: Some("image/gif".into()),
        thumb_360: Some("https://t/360".into()),
        thumb_480: Some("https://t/480".into()),
        thumb_360_gif: Some("https://t/360.gif".into()),
        thumb_480_gif: Some("https://t/480.gif".into()),
        ..Default::default()
    };
    assert_eq!(remote_thumbnail(&img).as_deref(), Some("https://t/480.gif"));
    let non_img = File {
        mimetype: Some("application/pdf".into()),
        thumb_480: Some("https://t/480".into()),
        ..Default::default()
    };
    assert_eq!(remote_thumbnail(&non_img), None);

    // Non-image container URLs (e.g. `.mp4` `thumb_video`, `.heic` originals) are skipped.
    assert!(is_decodable_image_url(
        "https://files.slack.com/files-tmb/T1-F1/img_720.jpg"
    ));
    assert!(is_decodable_image_url(
        "https://files.slack.com/files-tmb/T1-F1/img_720.png?t=123"
    ));
    assert!(!is_decodable_image_url(
        "https://files.slack.com/files-tmb/T1-F1/img_2040.mp4"
    ));
    assert!(!is_decodable_image_url(
        "https://files.slack.com/files-pri/T1-F1/img_1217.HEIC"
    ));

    // Box x scale factor thumbnail selection avoids decoding 720px thumbs (~2.25x bytes) when
    // 360 or 480 already covers the rendered box at the active display scale.
    let multi = File {
        mimetype: Some("image/png".into()),
        thumb_360: Some("https://t/360.png".into()),
        thumb_480: Some("https://t/480.png".into()),
        thumb_720: Some("https://t/720.png".into()),
        ..Default::default()
    };
    let gif = File {
        mimetype: Some("image/gif".into()),
        thumb_360: Some("https://t/360.png".into()),
        thumb_480: Some("https://t/480.png".into()),
        thumb_720: Some("https://t/720.png".into()),
        thumb_360_gif: Some("https://t/360.gif".into()),
        thumb_480_gif: Some("https://t/480.gif".into()),
        ..Default::default()
    };
    for (case, file, box_w, box_h, scale, expected) in [
        (
            "tiny 108x108 @2x picks 360",
            &multi,
            108.,
            108.,
            2.0,
            "https://t/360.png",
        ),
        (
            "thread square 206x206 @2x picks 480",
            &multi,
            206.,
            206.,
            2.0,
            "https://t/480.png",
        ),
        (
            "channel 16:9 417x235 @1x picks 480",
            &multi,
            417.,
            235.,
            1.0,
            "https://t/480.png",
        ),
        (
            "channel 16:9 417x235 @2x picks 720",
            &multi,
            417.,
            235.,
            2.0,
            "https://t/720.png",
        ),
        (
            "gif 200x200 @1x picks 360_gif",
            &gif,
            200.,
            200.,
            1.0,
            "https://t/360.gif",
        ),
        (
            "gif 250x250 @2x picks 480_gif",
            &gif,
            250.,
            250.,
            2.0,
            "https://t/480.gif",
        ),
    ] {
        assert_eq!(
            remote_thumbnail_for_box(file, box_w, box_h, scale).as_deref(),
            Some(expected),
            "{case}"
        );
    }
    // Cover-scaled gallery tiles: a 3:1 panorama or 1:3 portrait in a 180x180 @1x square tile
    // needs long-side 540px to cover without upscaling (picking thumb_720, not thumb_360), while
    // a 1:1 square image in the same tile stays on thumb_360.
    let panorama = File {
        original_w: Some(1500),
        original_h: Some(500),
        ..multi.clone()
    };
    let portrait = File {
        original_w: Some(500),
        original_h: Some(1500),
        ..multi.clone()
    };
    let square = File {
        original_w: Some(1000),
        original_h: Some(1000),
        ..multi.clone()
    };
    for (case, file, expected) in [
        (
            "3:1 panorama in 180x180 cover tile picks 720",
            &panorama,
            "https://t/720.png",
        ),
        (
            "1:3 portrait in 180x180 cover tile picks 720",
            &portrait,
            "https://t/720.png",
        ),
        (
            "1:1 square in 180x180 cover tile picks 360",
            &square,
            "https://t/360.png",
        ),
    ] {
        assert_eq!(
            remote_thumbnail_for_box(file, 180., 180., 1.0).as_deref(),
            Some(expected),
            "{case}"
        );
    }
    let video_with_mp4_thumb = File {
        mimetype: Some("video/mp4".into()),
        thumb_video: Some("https://files.slack.com/files-tmb/T1-F1/clip.mp4".into()),
        thumb_480: Some("https://files.slack.com/files-tmb/T1-F1/clip_480.jpg".into()),
        ..Default::default()
    };
    assert_eq!(
        video_poster_url(&video_with_mp4_thumb).as_deref(),
        Some("https://files.slack.com/files-tmb/T1-F1/clip_480.jpg")
    );
    let video_only_mp4_thumb = File {
        mimetype: Some("video/mp4".into()),
        thumb_video: Some("https://files.slack.com/files-tmb/T1-F1/clip.mp4".into()),
        ..Default::default()
    };
    assert_eq!(video_poster_url(&video_only_mp4_thumb), None);

    // Video playback URL precedence: extra["mp4"] -> url_private -> url_private_download -> extra["vjs_hls"].
    let mut vid_urls = File::default();
    vid_urls.extra.insert(
        "vjs_hls".into(),
        json!("https://files.slack.com/hls/v/master.m3u8"),
    );
    assert_eq!(
        video_playback_url(&vid_urls).as_deref(),
        Some("https://files.slack.com/hls/v/master.m3u8")
    );
    vid_urls.url_private_download = Some("https://files.slack.com/dl/v.mp4".into());
    assert_eq!(
        video_playback_url(&vid_urls).as_deref(),
        Some("https://files.slack.com/dl/v.mp4")
    );
    vid_urls.url_private = Some("https://files.slack.com/pri/v.mp4".into());
    assert_eq!(
        video_playback_url(&vid_urls).as_deref(),
        Some("https://files.slack.com/pri/v.mp4")
    );
    vid_urls
        .extra
        .insert("mp4".into(), json!("https://files.slack.com/stream/v.mp4"));
    assert_eq!(
        video_playback_url(&vid_urls).as_deref(),
        Some("https://files.slack.com/stream/v.mp4")
    );

    // Audio / video detection by mimetype and filetype.
    assert!(is_audio(&File {
        mimetype: Some("audio/mpeg".into()),
        ..Default::default()
    }));
    assert!(is_audio(&File {
        filetype: Some("opus".into()),
        ..Default::default()
    }));
    assert!(is_video(&File {
        mimetype: Some("video/mp4".into()),
        ..Default::default()
    }));
    assert!(is_video(&File {
        filetype: Some("webm".into()),
        ..Default::default()
    }));

    // Icon classification across major Slack file types.
    for (ft, expected) in [
        ("xlsx", (IconName::FileSpreadsheet, FileTileTone::Success)),
        ("zip", (IconName::FileArchive, FileTileTone::Warning)),
        ("png", (IconName::FileImage, FileTileTone::Link)),
        ("mp4", (IconName::Video, FileTileTone::Link)),
        ("m4a", (IconName::Mic, FileTileTone::Link)),
        ("quip", (IconName::StickyNote, FileTileTone::Link)),
        ("list", (IconName::Table2, FileTileTone::Link)),
    ] {
        let f = File {
            filetype: Some(ft.into()),
            ..Default::default()
        };
        assert_eq!(file_icon_kind(&f), expected, "filetype {ft}");
    }
}

#[test]
fn external_provider_labels_and_subtitles() {
    let mk = |ext: Option<&str>, pretty: Option<&str>| File {
        external_type: ext.map(str::to_owned),
        pretty_type: pretty.map(str::to_owned),
        ..Default::default()
    };
    assert_eq!(
        external_provider_label(&mk(Some("gdrive"), None)),
        "Google Drive"
    );
    assert_eq!(
        external_provider_label(&mk(Some("SharePoint"), None)),
        "OneDrive"
    );
    assert_eq!(external_provider_label(&mk(Some("figma"), None)), "Figma");
    assert_eq!(external_provider_label(&mk(Some("linear"), None)), "Linear");
    assert_eq!(external_provider_label(&mk(None, None)), "External file");

    assert_eq!(
        external_subtitle(&mk(Some("gdrive"), Some("Google Docs"))),
        "Google Drive \u{b7} Google Docs"
    );
    // Duplicate pretty_type matching provider name (case-insensitive) is deduplicated.
    assert_eq!(
        external_subtitle(&mk(Some("dropbox"), Some("dropbox"))),
        "Dropbox"
    );
}

#[test]
fn clip_transcript_webvtt_duration_and_waveform_seams() {
    assert_eq!(format_duration(0), "0:00");
    assert_eq!(format_duration(5_000), "0:05");
    assert_eq!(format_duration(125_999), "2:05");

    let mut f = File::default();
    assert_eq!(media_duration_ms(&f), None);
    f.extra.insert("duration_ms".into(), json!(0));
    assert_eq!(media_duration_ms(&f), None);
    f.extra.insert("duration_ms".into(), json!(42_500.0));
    assert_eq!(media_duration_ms(&f), Some(42_500));

    // Inline transcript precedence: transcription.preview.content > transcription.text > transcript > preview.
    let mut tf = File {
        preview: Some("  from preview  ".into()),
        ..Default::default()
    };
    assert_eq!(inline_clip_transcript(&tf).as_deref(), Some("from preview"));
    tf.extra
        .insert("transcript".into(), json!("from transcript"));
    assert_eq!(
        inline_clip_transcript(&tf).as_deref(),
        Some("from transcript")
    );
    tf.extra
        .insert("transcription".into(), json!({ "text": "from text" }));
    assert_eq!(inline_clip_transcript(&tf).as_deref(), Some("from text"));
    tf.extra.insert(
        "transcription".into(),
        json!({ "text": "from text", "preview": { "content": "from preview content" } }),
    );
    assert_eq!(
        inline_clip_transcript(&tf).as_deref(),
        Some("from preview content")
    );

    // WebVTT URL extraction & http filtering.
    let mut vf = File::default();
    vf.extra.insert("vtt".into(), json!("not-a-url"));
    assert_eq!(clip_vtt_url(&vf), None);
    vf.extra.remove("vtt");
    vf.extra.insert(
        "transcription".into(),
        json!({ "vtt": "https://files.slack.com/clip.vtt" }),
    );
    assert_eq!(
        clip_vtt_url(&vf).as_deref(),
        Some("https://files.slack.com/clip.vtt")
    );

    // WebVTT stripping.
    let vtt = "WEBVTT\n\nNOTE generated\n\n1\n00:00:00.000 --> 00:00:02.000\nHello team\n\n2\n00:00:02.000 --> 00:00:04.000\nReady to ship.\n";
    assert_eq!(parse_webvtt(vtt), "Hello team Ready to ship.");

    // Audio waveform normalization & downsampling cap at 28 bars.
    let mut wf = File::default();
    assert!(audio_wave_bars(&wf).is_empty());
    let samples: Vec<f64> = (0..100).map(|i| i as f64).collect();
    wf.extra.insert("audio_wave_samples".into(), json!(samples));
    let bars = audio_wave_bars(&wf);
    assert_eq!(bars.len(), 28);
    assert!(bars.iter().all(|&b| (0.12..=1.0).contains(&b)));
}

#[test]
fn gallery_tiles_layout_across_compact_narrow_and_wide_widths() {
    let dims = [
        (Some(400), Some(1000)),  // tall
        (Some(1000), Some(1000)), // square
        (Some(1600), Some(900)),  // wide
        (None, None),             // missing metadata
    ];

    // Compact (< 376px): 2 square columns.
    let compact = gallery_tiles_for_dims(COMPACT_BELOW - 10., &dims);
    assert_eq!(compact.len(), 4);
    assert!(compact.iter().all(|&(cell, _, h)| (cell - h).abs() < 0.01));

    // Narrow (376..664px): row height capped at 136px, spans 2/3/4 columns.
    let narrow = gallery_tiles_for_dims(COMPACT_BELOW + 40., &dims);
    assert_eq!(narrow[0].2, 136.);
    assert!(narrow[0].1 < narrow[1].1);
    assert!(narrow[1].1 < narrow[2].1);

    // Wide (>= 664px): row height capped at 232px, spans 3/5/7 columns.
    let wide = gallery_tiles_for_dims(WIDE_FROM + 100., &dims);
    assert_eq!(wide[0].2, 232.);
    assert!(wide[0].1 < wide[1].1);
    assert!(wide[1].1 < wide[2].1);
    // Missing dimensions fall back cleanly to minimum 40px tile width.
    assert_eq!(wide[3].1, 40.);
}

#[test]
fn snippet_detection_truncation_and_line_counts_match_slack() {
    // Untruncated 7-line preview.
    let snippet = File {
        id: FileId::from("F0SNIP"),
        name: Some("Chalk_Custom.terminal".into()),
        mode: Some(FileMode::Snippet),
        filetype: Some("xml".into()),
        preview: Some("line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\n".into()),
        ..Default::default()
    };
    assert!(is_snippet(&snippet));
    let lines = snippet_lines(&snippet);
    assert_eq!(lines.len(), 7);
    assert!(!snippet_is_truncated(&snippet, lines.len()));
    assert_eq!(snippet_hidden_lines(&snippet, lines.len(), false), 2);

    // Server-truncated Slack snippet: only 5 preview lines, `lines: 252`, `lines_more: 247`.
    let mut truncated = File {
        id: FileId::from("F0TRUNC"),
        name: Some("Chalk.terminal".into()),
        mode: Some(FileMode::Snippet),
        filetype: Some("xml".into()),
        preview: Some("line 1\nline 2\nline 3\nline 4\nline 5\n".into()),
        ..Default::default()
    };
    truncated
        .extra
        .insert("preview_is_truncated".into(), json!(true));
    truncated.extra.insert("lines".into(), json!(252));
    truncated.extra.insert("lines_more".into(), json!(247));
    let trunc_lines = snippet_lines(&truncated);
    assert_eq!(trunc_lines.len(), 5);
    assert!(snippet_is_truncated(&truncated, trunc_lines.len()));
    assert_eq!(
        snippet_hidden_lines(&truncated, trunc_lines.len(), false),
        247
    );
    // Once full text is fetched (say 252 lines), hidden lines computes from loaded text.
    assert_eq!(snippet_hidden_lines(&truncated, 252, true), 247);

    // String-encoded `lines_more` without `lines` or `preview_is_truncated` still triggers expansion.
    let mut string_meta = File {
        id: FileId::from("F0STR"),
        mode: Some(FileMode::Snippet),
        preview: Some("a\nb\nc\nd\ne\n".into()),
        ..Default::default()
    };
    string_meta.extra.insert("lines_more".into(), json!("19"));
    assert!(snippet_is_truncated(&string_meta, 5));
    assert_eq!(snippet_hidden_lines(&string_meta, 5, false), 19);

    // Short 3-line snippet is NOT truncated and has 0 hidden lines.
    let short = File {
        id: FileId::from("F0SHORT"),
        mode: Some(FileMode::Snippet),
        preview: Some("a\nb\nc\n".into()),
        ..Default::default()
    };
    assert!(!snippet_is_truncated(&short, 3));
    assert_eq!(snippet_hidden_lines(&short, 3, false), 0);

    // Non-snippet canvas / PDF files must not render as code snippet cards.
    let canvas = File {
        id: FileId::from("F0CANV"),
        filetype: Some("quip".into()),
        preview: Some("hello".into()),
        ..Default::default()
    };
    assert!(!is_snippet(&canvas));

    // Expanding a 252-line file shows the entire file inline; files beyond the inline cap
    // report the exact omitted line count so the UI tells the user it was truncated.
    assert_eq!(snippet_visible_and_omitted(252, false), (5, 0));
    assert_eq!(snippet_visible_and_omitted(252, true), (252, 0));
    assert_eq!(
        snippet_visible_and_omitted(SNIPPET_MAX_EXPANDED_LINES + 500, true),
        (SNIPPET_MAX_EXPANDED_LINES, 500)
    );
}

#[gpui::test]
fn snippet_card_renders_and_persists_expansion_across_unmount(cx: &mut TestAppContext) {
    struct Host {
        visible: bool,
        files: Vec<File>,
    }
    impl Render for Host {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            v_flex()
                .size_full()
                .gap_4()
                .p_4()
                .when(self.visible, |col| {
                    col.children(self.files.iter().enumerate().map(|(ix, file)| SnippetCard {
                        file: file.clone(),
                        order_base: (ix as u64 + 1) * 1024,
                    }))
                })
        }
    }

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut truncated = File {
        id: FileId::from("F0TRUNC"),
        name: Some("Chalk_Custom.terminal".into()),
        title: Some("Chalk_Custom.terminal".into()),
        mode: Some(FileMode::Snippet),
        pretty_type: Some("Plain Text".into()),
        preview: Some("line 1\nline 2\nline 3\nline 4\nline 5\n".into()),
        ..Default::default()
    };
    truncated
        .extra
        .insert("preview_is_truncated".into(), json!(true));
    truncated.extra.insert("lines".into(), json!(252));
    truncated.extra.insert("lines_more".into(), json!(247));

    let untruncated = File {
        id: FileId::from("F0FULL"),
        name: Some("deploy.sh".into()),
        title: Some("deploy.sh".into()),
        mode: Some(FileMode::Snippet),
        pretty_type: Some("Shell".into()),
        preview: Some("1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n".into()),
        ..Default::default()
    };

    let huge_text: String = (1..=SNIPPET_MAX_EXPANDED_LINES + 50)
        .map(|n| format!("line {n}\n"))
        .collect();
    let huge = File {
        id: FileId::from("F0HUGE"),
        name: Some("dump.log".into()),
        title: Some("dump.log".into()),
        mode: Some(FileMode::Snippet),
        pretty_type: Some("Plain Text".into()),
        preview: Some(huge_text),
        ..Default::default()
    };

    let (view, cx) = cx.add_window_view(|_, _| Host {
        visible: true,
        files: vec![truncated, untruncated, huge],
    });
    cx.update(|window, cx| {
        // Simulate expanding `F0TRUNC` with fetched full text cached in `SnippetStore`,
        // and expanding `F0HUGE` (> 1,000 lines) to exercise the truncation notice banner.
        let entries = &mut cx.default_global::<SnippetStore>().entries;
        let entry = entries.entry(FileId::from("F0TRUNC")).or_default();
        entry.expanded = true;
        entry.full_text = Some("line 1\nline 2\nline 3\nline 4\nline 5\nline 6\n".into());
        entries.entry(FileId::from("F0HUGE")).or_default().expanded = true;
        let _ = window.draw(cx);
    });

    // Unmount the snippet cards completely (simulating scrolling out of virtualized list view).
    view.update(cx, |host, cx| {
        host.visible = false;
        cx.notify();
    });
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // Remount (scroll back into view) and confirm expanded state & cached full text survived.
    view.update(cx, |host, cx| {
        host.visible = true;
        cx.notify();
    });
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let stored = cx
            .global::<SnippetStore>()
            .entries
            .get(&FileId::from("F0TRUNC"))
            .expect("snippet state must survive unmount/scroll-out");
        assert!(stored.expanded);
        assert!(
            stored
                .full_text
                .as_deref()
                .is_some_and(|t| t.contains("line 6"))
        );
    });
    cx.run_until_parked();
}

#[test]
fn pdf_detection_and_thumbnail_filtering() {
    let mut pdf = File {
        id: FileId::from("F_PDF_META"),
        name: Some("q4-plan.pdf".into()),
        mimetype: Some("application/pdf".into()),
        filetype: Some("pdf".into()),
        thumb_pdf: Some("https://files.slack.com/tmb/q4-plan.png".into()),
        url_private: Some("https://files.slack.com/pri/q4-plan.pdf".into()),
        ..Default::default()
    };
    assert!(super::is_pdf(&pdf));
    assert_eq!(
        super::pdf_thumb_url(&pdf).as_deref(),
        Some("https://files.slack.com/tmb/q4-plan.png")
    );

    // Non-decodable `.pdf` URL in thumb_pdf is skipped in favor of PNG/JPG fallback.
    pdf.thumb_pdf = Some("https://files.slack.com/tmb/raw.pdf".into());
    pdf.thumb_360 = Some("https://files.slack.com/tmb/q4-plan_360.jpg".into());
    assert_eq!(
        super::pdf_thumb_url(&pdf).as_deref(),
        Some("https://files.slack.com/tmb/q4-plan_360.jpg")
    );

    // Detection also works from filename extension alone.
    let by_name = File {
        id: FileId::from("F_PDF_NAME"),
        name: Some("handbook.PDF".into()),
        ..Default::default()
    };
    assert!(super::is_pdf(&by_name));

    let img = File {
        id: FileId::from("F_PNG"),
        name: Some("photo.png".into()),
        mimetype: Some("image/png".into()),
        ..Default::default()
    };
    assert!(!super::is_pdf(&img));

    // Slack sends `"external_type": ""` on normal hosted uploads — must still classify as PDF.
    let hosted_with_empty_ext_type = File {
        id: FileId::from("F_HOSTED_PDF"),
        name: Some("onboarding-guide.pdf".into()),
        mimetype: Some("application/pdf".into()),
        filetype: Some("pdf".into()),
        is_external: false,
        external_type: Some(String::new()),
        ..Default::default()
    };
    assert!(super::is_pdf(&hosted_with_empty_ext_type));

    // External PDFs (e.g. Google Drive links) must route to `external_file_card`, not the local
    // PDF renderer, because their URLs point to provider web pages rather than raw PDF bytes.
    let external_pdf = File {
        id: FileId::from("F_GDRIVE_PDF"),
        name: Some("deck.pdf".into()),
        mimetype: Some("application/pdf".into()),
        filetype: Some("pdf".into()),
        is_external: true,
        external_type: Some("gdrive".into()),
        ..Default::default()
    };
    assert!(!super::is_pdf(&external_pdf));
}

#[gpui::test]
fn pdf_attachment_card_renders_with_click_to_preview(cx: &mut gpui::TestAppContext) {
    use gpui::{Context, IntoElement, ParentElement as _, Render, Window, div};
    use std::cell::Cell;
    use std::rc::Rc;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let opened = Rc::new(Cell::new(false));
    let opened_cb = Rc::clone(&opened);
    let on_open: crate::image_viewer::ImageClick = Rc::new(move |origin, _, _| {
        if origin == crate::image_viewer::ImageOrigin::File(0) {
            opened_cb.set(true);
        }
    });
    let msg = slackless_core::types::Message {
        ts: slackless_core::types::Ts::from("1700000100.000100"),
        files: vec![File {
            id: FileId::from("F_PDF_CARD"),
            name: Some("spec.pdf".into()),
            mimetype: Some("application/pdf".into()),
            filetype: Some("pdf".into()),
            size: Some(204_800),
            url_private: Some("https://files.slack.com/pri/spec.pdf".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let fixtures = crate::fixtures::load();
    struct PdfHost {
        fixtures: crate::fixtures::Fixtures,
        msg: slackless_core::types::Message,
        on_open: crate::image_viewer::ImageClick,
    }
    impl Render for PdfHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().children(super::attachments(
                &self.fixtures,
                &self.msg,
                Some(&self.on_open),
                cx,
            ))
        }
    }
    let (_view, cx) = cx.add_window_view(|_, _| PdfHost {
        fixtures,
        msg,
        on_open,
    });
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(!opened.get());
    cx.run_until_parked();
}

#[gpui::test]
fn clip_transcript_prefers_completed_local_transcript_over_stale_vtt_error(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let file_id = FileId::from("F_CLIP_ERR");
    let mut file = File {
        id: file_id.clone(),
        name: Some("clip.mp4".into()),
        mimetype: Some("video/mp4".into()),
        filetype: Some("mp4".into()),
        url_private: Some("https://files.slack.com/pri/clip.mp4".into()),
        ..Default::default()
    };
    file.extra
        .insert("vtt".into(), json!("https://files.slack.com/pri/clip.vtt"));
    let fixtures = crate::fixtures::load()
        .with_file_transcript(file_id.clone(), "Completed local transcript".into());

    // Inject a stale VTT fetch error into `ClipTranscriptStore` and expand the transcript panel.
    cx.update(|cx| {
        super::media_cards::set_clip_transcript_expanded(file_id.clone(), true, cx);
        super::media_cards::set_clip_transcript_error(
            file_id.clone(),
            Some("403 stale VTT error".into()),
            cx,
        );
    });

    let msg = slackless_core::types::Message {
        ts: slackless_core::types::Ts::from("1700000200.000100"),
        files: vec![file],
        ..Default::default()
    };
    struct ClipHost {
        fixtures: crate::fixtures::Fixtures,
        msg: slackless_core::types::Message,
    }
    impl Render for ClipHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            gpui::div().children(super::attachments(&self.fixtures, &self.msg, None, cx))
        }
    }
    let (_view, cx) = cx.add_window_view(|_, _| ClipHost { fixtures, msg });
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let status = super::media_cards::clip_transcript_status(&file_id, cx);
        assert!(
            !status.loading,
            "completed local transcript must not kick off a redundant VTT fetch"
        );
    });
    cx.run_until_parked();
}

#[test]
fn file_classifiers_handle_uppercase_external_and_gallery_narrow_widths() {
    use super::gallery::gallery_tiles_for_dims;
    use super::meta::{is_audio, is_snippet, is_video};

    // Uppercase audio/video filetypes classify without mimetype.
    let upper_vid = File {
        id: FileId::from("F_VID"),
        filetype: Some("MP4".into()),
        ..Default::default()
    };
    assert!(is_video(&upper_vid));
    let upper_aud = File {
        id: FileId::from("F_AUD"),
        filetype: Some("M4A".into()),
        ..Default::default()
    };
    assert!(is_audio(&upper_aud));

    // External files carrying a preview must NOT be misclassified as code snippets.
    let ext_doc = File {
        id: FileId::from("F_EXT"),
        is_external: true,
        external_type: Some("gdrive".into()),
        preview: Some("Quarterly roadmap summary".into()),
        ..Default::default()
    };
    assert!(!is_snippet(&ext_doc));

    // Narrow and zero gallery widths must never yield negative geometry or tile > cell.
    for width in [0.0_f32, 4.0, 60.0, 96.0, 375.0, 376.0, 664.0] {
        let tiles =
            gallery_tiles_for_dims(width, &[(Some(1920), Some(1080)), (Some(800), Some(600))]);
        for (cell, tile, height) in tiles {
            assert!(cell >= 0.0, "width={width} cell={cell}");
            assert!(tile >= 0.0, "width={width} tile={tile}");
            assert!(height >= 0.0, "width={width} height={height}");
            if width < super::gallery::COMPACT_BELOW {
                assert!(tile <= cell, "width={width} tile={tile} > cell={cell}");
            }
        }
    }
}

#[gpui::test]
fn audio_video_snippet_and_gallery_cards_render_and_track_transcript_state(
    cx: &mut TestAppContext,
) {
    use slackless_core::types::{File, FileId, Message, Ts};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let aud_id = FileId::from("F_AUD_CARD");
    let vid_id = FileId::from("F_VID_CARD");
    let audio = File {
        id: aud_id.clone(),
        name: Some("standup.mp3".into()),
        title: Some("Morning standup".into()),
        mimetype: Some("audio/mpeg".into()),
        filetype: Some("mp3".into()),
        size: Some(128_000),
        url_private: Some("https://files.slack.com/pri/standup.mp3".into()),
        ..Default::default()
    };
    let mut video = File {
        id: vid_id.clone(),
        name: Some("walkthrough.mp4".into()),
        title: Some("Checkout walkthrough".into()),
        mimetype: Some("video/mp4".into()),
        filetype: Some("mp4".into()),
        size: Some(2_048_000),
        url_private: Some("https://files.slack.com/pri/walkthrough.mp4".into()),
        ..Default::default()
    };
    video.extra.insert("duration_ms".into(), json!(45_000));
    let snippet = File {
        id: FileId::from("F_SNIP"),
        name: Some("deploy.rs".into()),
        title: Some("Deploy script".into()),
        filetype: Some("rust".into()),
        mode: Some("snippet".into()),
        preview: Some("fn main() {\n    println!(\"ship\");\n}".into()),
        ..Default::default()
    };
    let img1 = File {
        id: FileId::from("F_IMG1"),
        name: Some("shot1.png".into()),
        mimetype: Some("image/png".into()),
        filetype: Some("png".into()),
        original_w: Some(800),
        original_h: Some(600),
        thumb_480: Some("https://files.slack.com/tmb/shot1.png".into()),
        url_private: Some("https://files.slack.com/pri/shot1.png".into()),
        ..Default::default()
    };
    let img2 = File {
        id: FileId::from("F_IMG2"),
        name: Some("shot2.png".into()),
        mimetype: Some("image/png".into()),
        filetype: Some("png".into()),
        original_w: Some(600),
        original_h: Some(800),
        thumb_480: Some("https://files.slack.com/tmb/shot2.png".into()),
        url_private: Some("https://files.slack.com/pri/shot2.png".into()),
        ..Default::default()
    };

    let mut fixtures = crate::fixtures::load().with_file_transcript(
        aud_id.clone(),
        "Everything deployed cleanly this morning.".into(),
    );
    fixtures.sample = false;
    let msg = Message {
        ts: Ts::from("1700000900.000100"),
        files: vec![audio, video, snippet],
        ..Default::default()
    };
    let gallery_msg = Message {
        ts: Ts::from("1700000901.000100"),
        files: vec![img1, img2],
        ..Default::default()
    };

    struct MediaCardsHost {
        fixtures: crate::fixtures::Fixtures,
        msg: Message,
        gallery_msg: Message,
        opened: std::rc::Rc<std::cell::RefCell<Vec<usize>>>,
    }
    impl Render for MediaCardsHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let opened = self.opened.clone();
            let on_open: crate::image_viewer::ImageClick = std::rc::Rc::new(move |origin, _, _| {
                if let crate::image_viewer::ImageOrigin::File(ix) = origin {
                    opened.borrow_mut().push(ix);
                }
            });
            let cards = super::attachments(&self.fixtures, &self.msg, Some(&on_open), cx);
            let gallery = super::attachments(&self.fixtures, &self.gallery_msg, Some(&on_open), cx);
            assert!(
                cards.is_some() && gallery.is_some(),
                "attachments() must produce elements for media cards and multi-image gallery"
            );
            gpui::div().size_full().children(cards).children(gallery)
        }
    }

    cx.update(|cx| {
        super::media_cards::set_clip_transcript_expanded(aud_id.clone(), true, cx);
        super::media_cards::set_clip_transcript_expanded(vid_id.clone(), true, cx);
        super::media_cards::set_clip_transcript_error(
            vid_id.clone(),
            Some("No audio track".into()),
            cx,
        );
    });
    use gpui::AppContext as _;
    let opened: std::rc::Rc<std::cell::RefCell<Vec<usize>>> =
        std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let opened_in = opened.clone();
    let host_slot: std::rc::Rc<std::cell::RefCell<Option<gpui::Entity<MediaCardsHost>>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let host_slot_in = host_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(900.), gpui::px(1800.)),
        move |window, cx| {
            let view = cx.new(|_| MediaCardsHost {
                fixtures,
                msg,
                gallery_msg,
                opened: opened_in,
            });
            *host_slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        },
    );
    let host = host_slot.borrow_mut().take().expect("MediaCardsHost");
    let mut cx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(!super::media_cards::clip_transcript_status(&aud_id, cx).loading);
        assert_eq!(
            super::media_cards::clip_transcript_status(&vid_id, cx)
                .error
                .as_deref(),
            Some("No audio track")
        );
    });
    // Every rendered card type must produce its expected interactive control, and inline video
    // close control must stay hidden before playback starts.
    for (label, sel) in [
        ("audio card play button", "audio-play-F_AUD_CARD"),
        ("snippet copy button", "snippet-copy-F_SNIP"),
        ("gallery image 1 tile", "file-open-F_IMG1"),
        ("gallery image 2 tile", "file-open-F_IMG2"),
    ] {
        assert!(
            cx.debug_bounds(sel).is_some(),
            "{label} ({sel}) must render"
        );
    }
    // Clicking gallery image 1 invokes the ImageClick callback with its file index.
    let img1_pt = cx
        .debug_bounds("file-open-F_IMG1")
        .expect("gallery image 1 tile")
        .center();
    cx.simulate_click(img1_pt, gpui::Modifiers::default());
    cx.run_until_parked();
    assert_eq!(
        opened.borrow().as_slice(),
        [0],
        "clicking F_IMG1 gallery tile must invoke on_open with file index 0"
    );

    assert!(
        cx.debug_bounds("video-inline-close-F_VID_CARD").is_none(),
        "inline video close button must not render before video playback starts"
    );

    // Seed active inline video playback on F_VID_CARD so the live video player card renders.
    cx.update(|window, cx| {
        crate::media::seed_inline_video_for_test(
            crate::media::InlineVideoMeta {
                file_id: vid_id.to_string(),
                title: "Checkout walkthrough".into(),
                url: "https://files.slack.com/pri/walkthrough.mp4".into(),
                ext: "mp4".into(),
                ..Default::default()
            },
            true,
            true,
            cx,
        );
        let _ = window.draw(cx);
        assert!(crate::media::inline_video_snapshot(vid_id.as_str(), cx).is_some());
    });
    let close_vid = cx
        .debug_bounds("video-inline-close-F_VID_CARD")
        .expect("active inline video card close button")
        .center();
    cx.simulate_click(close_vid, gpui::Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            crate::media::inline_video_snapshot(vid_id.as_str(), cx).is_none(),
            "clicking inline video card close button must stop playback"
        );
    });
    assert!(
        cx.debug_bounds("video-inline-close-F_VID_CARD").is_none(),
        "inline video close button must disappear once playback stops"
    );

    // Also exercise compact (< 280px) inline video transport controls (play, rate, mute, expand).
    let narrow_msg = Message {
        ts: Ts::from("1700000105.000100"),
        files: vec![File {
            id: FileId::from("F_VID_NARROW"),
            name: Some("portrait.mp4".into()),
            title: Some("Portrait clip".into()),
            mimetype: Some("video/mp4".into()),
            filetype: Some("mp4".into()),
            original_w: Some(180),
            original_h: Some(320),
            url_private: Some("https://files.slack.com/pri/portrait.mp4".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    cx.update(|window, cx| {
        host.update(cx, |h, cx| {
            h.msg = narrow_msg;
            cx.notify();
        });
        crate::media::seed_inline_video_for_test(
            crate::media::InlineVideoMeta {
                file_id: "F_VID_NARROW".into(),
                title: "Portrait clip".into(),
                url: "https://files.slack.com/pri/portrait.mp4".into(),
                ext: "mp4".into(),
                ..Default::default()
            },
            true,
            true,
            cx,
        );
        let _ = window.draw(cx);
    });
    for sel in [
        "video-inline-play-F_VID_NARROW",
        "video-inline-rate-F_VID_NARROW",
        "video-inline-mute-F_VID_NARROW",
    ] {
        let pt = cx.debug_bounds(sel).expect(sel).center();
        cx.simulate_click(pt, gpui::Modifiers::default());
        cx.run_until_parked();
    }
    let exp_pt = cx
        .debug_bounds("video-inline-expand-F_VID_NARROW")
        .expect("video-inline-expand-F_VID_NARROW")
        .center();
    opened.borrow_mut().clear();
    cx.simulate_click(exp_pt, gpui::Modifiers::default());
    cx.run_until_parked();
    assert_eq!(
        opened.borrow().as_slice(),
        [0],
        "clicking inline video expand button must invoke on_open with file index 0"
    );
    cx.update(|_, cx| {
        assert!(
            crate::media::inline_video_snapshot("F_VID_NARROW", cx).is_none(),
            "expanding inline video must stop inline playback for viewer handoff"
        );
    });

    // Also exercise paused inline video overlay (`!snap.playing`) and oversized snippet with empty lines & omitted_lines banner.
    let mut big_lines: Vec<String> = (1..=45)
        .map(|i| {
            if i % 10 == 0 {
                String::new()
            } else {
                format!("fn step_{i}() {{}}")
            }
        })
        .collect();
    big_lines.push("fn end() {}".into());
    let big_code = big_lines.join("\n");
    let big_snip = File {
        id: FileId::from("F_BIG_SNIP"),
        name: Some("big.rs".into()),
        title: Some("Big snippet".into()),
        filetype: Some("rust".into()),
        mode: Some("snippet".into()),
        preview: Some(big_code),
        ..Default::default()
    };
    let paused_vid = File {
        id: FileId::from("F_VID_PAUSED"),
        name: Some("paused.mp4".into()),
        title: Some("Paused clip".into()),
        mimetype: Some("video/mp4".into()),
        filetype: Some("mp4".into()),
        original_w: Some(480),
        original_h: Some(270),
        url_private: Some("https://files.slack.com/pri/paused.mp4".into()),
        ..Default::default()
    };
    cx.update(|window, cx| {
        host.update(cx, |h, cx| {
            h.msg = Message {
                ts: Ts::from("1700000106.000100"),
                files: vec![paused_vid, big_snip],
                ..Default::default()
            };
            cx.notify();
        });
        crate::media::seed_inline_video_for_test(
            crate::media::InlineVideoMeta {
                file_id: "F_VID_PAUSED".into(),
                title: "Paused clip".into(),
                url: "https://files.slack.com/pri/paused.mp4".into(),
                ext: "mp4".into(),
                ..Default::default()
            },
            true,
            true,
            cx,
        );
        let _ = window.draw(cx);
    });
    assert!(
        cx.debug_bounds("video-inline-play-F_VID_PAUSED").is_some(),
        "paused inline video must still expose play button"
    );
    let big_tog = cx
        .debug_bounds("snippet-toggle-F_BIG_SNIP")
        .expect("big snippet toggle")
        .center();
    cx.simulate_click(big_tog, gpui::Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        crate::media::stop_inline_video("F_VID_PAUSED", window, cx);
        assert!(crate::media::inline_video_snapshot("F_VID_PAUSED", cx).is_none());
    });
}

#[gpui::test]
fn snippet_expand_copy_external_pdf_and_waveform_clip_transcript_toggle_work(
    cx: &mut TestAppContext,
) {
    use gpui::AppContext as _;
    use slackless_core::types::{File, FileId, Message, Ts};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let long_code = (1..=16)
        .map(|i| format!("let line_{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut long_snip = File {
        id: FileId::from("F_LONG_SNIP"),
        name: Some("long.rs".into()),
        title: Some("Long Rust snippet".into()),
        filetype: Some("rust".into()),
        mode: Some("snippet".into()),
        preview: Some(long_code.clone()),
        url_private_download: Some("https://files.slack.com/pri/long.rs".into()),
        ..Default::default()
    };
    long_snip
        .extra
        .insert("preview_is_truncated".into(), json!(true));
    long_snip.extra.insert("lines".into(), json!(40));

    let ext_doc = File {
        id: FileId::from("F_GDRIVE"),
        name: Some("Q4 Roadmap".into()),
        title: Some("Q4 Roadmap".into()),
        is_external: true,
        external_type: Some("gdrive".into()),
        permalink: Some("https://drive.google.com/file/d/abc".into()),
        ..Default::default()
    };
    let zip_file = File {
        id: FileId::from("F_ZIP"),
        name: Some("bundle.zip".into()),
        pretty_type: Some("Zip".into()),
        filetype: Some("zip".into()),
        size: Some(42_000),
        url_private_download: Some("https://files.slack.com/pri/bundle.zip".into()),
        ..Default::default()
    };
    let pdf_file = File {
        id: FileId::from("F_PDF"),
        name: Some("spec.pdf".into()),
        mimetype: Some("application/pdf".into()),
        filetype: Some("pdf".into()),
        size: Some(98_000),
        url_private: Some("https://files.slack.com/pri/spec.pdf".into()),
        ..Default::default()
    };
    let mut wave_audio = File {
        id: FileId::from("F_WAVE"),
        name: Some("voice.m4a".into()),
        mimetype: Some("audio/mp4".into()),
        filetype: Some("m4a".into()),
        size: Some(64_000),
        url_private: Some("https://files.slack.com/pri/voice.m4a".into()),
        ..Default::default()
    };
    wave_audio.extra.insert("duration_ms".into(), json!(9_000));
    wave_audio.extra.insert(
        "audio_wave_samples".into(),
        json!([10, 40, 85, 60, 25, 90, 50, 30]),
    );

    let fixtures = crate::fixtures::load().with_file_transcript(
        FileId::from("F_WAVE"),
        "Waveform voice clip transcript.".into(),
    );
    let msg = Message {
        ts: Ts::from("1700000950.000100"),
        files: vec![long_snip, ext_doc, zip_file, pdf_file, wave_audio],
        ..Default::default()
    };

    struct CardsHost {
        fixtures: crate::fixtures::Fixtures,
        msg: Message,
        opened: std::rc::Rc<std::cell::RefCell<Vec<usize>>>,
    }
    impl Render for CardsHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let opened = self.opened.clone();
            let on_open: crate::image_viewer::ImageClick = std::rc::Rc::new(move |origin, _, _| {
                if let crate::image_viewer::ImageOrigin::File(ix) = origin {
                    opened.borrow_mut().push(ix);
                }
            });
            gpui::div().size_full().children(super::attachments(
                &self.fixtures,
                &self.msg,
                Some(&on_open),
                cx,
            ))
        }
    }

    let opened: std::rc::Rc<std::cell::RefCell<Vec<usize>>> =
        std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let opened_in = opened.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(900.), gpui::px(1800.)),
        move |window, cx| {
            let view = cx.new(|_| CardsHost {
                fixtures,
                msg,
                opened: opened_in,
            });
            gpui_kit::base::Root::new(view, window, cx)
        },
    );
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    for (label, sel) in [
        ("long snippet copy button", "snippet-copy-F_LONG_SNIP"),
        ("long snippet toggle button", "snippet-toggle-F_LONG_SNIP"),
        ("external gdrive card", "ext-file-card-F_GDRIVE"),
        ("generic zip file card", "file-card-F_ZIP"),
        ("PDF preview card", "pdf-card-F_PDF"),
        (
            "waveform clip transcript toggle",
            "clip-transcript-toggle-F_WAVE",
        ),
    ] {
        assert!(
            vcx.debug_bounds(sel).is_some(),
            "{label} ({sel}) must render"
        );
    }

    let copy_pt = vcx
        .debug_bounds("snippet-copy-F_LONG_SNIP")
        .expect("snippet copy")
        .center();
    vcx.simulate_click(copy_pt, gpui::Modifiers::default());
    let toggle_pt = vcx
        .debug_bounds("snippet-toggle-F_LONG_SNIP")
        .expect("snippet toggle")
        .center();
    vcx.simulate_click(toggle_pt, gpui::Modifiers::default());
    let pdf_pt = vcx
        .debug_bounds("pdf-card-F_PDF")
        .expect("pdf card")
        .center();
    vcx.simulate_click(pdf_pt, gpui::Modifiers::default());
    let transcript_pt = vcx
        .debug_bounds("clip-transcript-toggle-F_WAVE")
        .expect("transcript toggle")
        .center();
    vcx.simulate_click(transcript_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let clip_text = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default();
        assert_eq!(clip_text, long_code);
        let snip_state = cx
            .try_global::<super::snippet::SnippetStore>()
            .and_then(|s| s.entries.get(&FileId::from("F_LONG_SNIP")))
            .expect("snippet state recorded");
        assert!(snip_state.expanded, "snippet toggle must expand card");
        assert!(snip_state.copied, "snippet copy must mark card copied");
        assert!(super::media_cards::is_clip_transcript_expanded_for_test(
            &FileId::from("F_WAVE"),
            cx,
        ));
    });
    assert_eq!(opened.borrow().as_slice(), [3]);
}

#[gpui::test]
fn snippet_card_truncated_offline_error_and_clip_vtt_fetch_update_store_and_render(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, IntoElement, Modifiers, Render};
    use gpui_kit::VisualTestContext;
    use slackless_core::types::{Message, Ts};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::media::disable_downloads(cx);
    });

    // 1. Truncated server snippet without live fetcher: clicking Show more expands and records offline notice.
    let mut extra = serde_json::Map::new();
    extra.insert("preview_is_truncated".to_owned(), serde_json::json!(true));
    extra.insert("lines_more".to_owned(), serde_json::json!(42));
    extra.insert("lines".to_owned(), serde_json::json!(45));
    let trunc_snippet = File {
        id: FileId::from("F_TRUNC_SNIP"),
        name: Some("deploy.rs".into()),
        title: Some("deploy.rs".into()),
        filetype: Some("rust".into()),
        pretty_type: Some("Rust".into()),
        mode: Some("snippet".into()),
        preview: Some("fn main() {\n    println!(\"a\");\n    println!(\"b\");\n}".into()),
        url_private: Some("https://files.slack.com/pri/deploy.rs".into()),
        extra,
        ..Default::default()
    };
    let vid_fail = File {
        id: FileId::from("F_VID_FAIL"),
        name: Some("broken.mp4".into()),
        mimetype: Some("video/mp4".into()),
        filetype: Some("mp4".into()),
        url_private: Some("https://files.slack.com/pri/broken.mp4".into()),
        ..Default::default()
    };
    let pdf_prev = File {
        id: FileId::from("F_PDF_PREV"),
        name: Some("spec.pdf".into()),
        title: Some("Spec PDF".into()),
        mimetype: Some("application/pdf".into()),
        filetype: Some("pdf".into()),
        thumb_pdf: Some("https://files.slack.com/tmb/spec.png".into()),
        url_private_download: Some("https://files.slack.com/pri/spec.pdf".into()),
        ..Default::default()
    };
    let msg = Message {
        ts: Ts::from("1700001001.000100"),
        files: vec![trunc_snippet, vid_fail, pdf_prev],
        ..Default::default()
    };
    let fixtures = crate::fixtures::load();
    struct TruncHost {
        fixtures: crate::fixtures::Fixtures,
        msg: Message,
    }
    impl Render for TruncHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            gpui::div().size_full().children(super::attachments(
                &self.fixtures,
                &self.msg,
                None,
                cx,
            ))
        }
    }

    let win = cx.open_window(
        gpui::size(gpui::px(900.), gpui::px(700.)),
        move |window, cx| {
            let host = cx.new(|_| TruncHost { fixtures, msg });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        crate::media::seed_inline_video_for_test(
            crate::media::InlineVideoMeta {
                file_id: "F_VID_FAIL".into(),
                title: "broken.mp4".into(),
                url: "https://files.slack.com/pri/broken.mp4".into(),
                ext: "mp4".into(),
                ..Default::default()
            },
            true,
            false,
            cx,
        );
        let _ = window.draw(cx);
    });
    let toggle_pt = vcx
        .debug_bounds("snippet-toggle-F_TRUNC_SNIP")
        .expect("snippet-toggle-F_TRUNC_SNIP")
        .center();
    vcx.simulate_click(toggle_pt, Modifiers::default());
    vcx.run_until_parked();
    let pdf_pt = vcx
        .debug_bounds("pdf-card-F_PDF_PREV")
        .expect("pdf-card-F_PDF_PREV with thumb preview must render")
        .center();
    let notifs_before = vcx.update(|window, cx| {
        use gpui_kit::component::WindowExt as _;
        window.notifications(cx).len()
    });
    vcx.simulate_click(pdf_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        use gpui_kit::component::WindowExt as _;
        assert!(
            window.notifications(cx).len() > notifs_before,
            "clicking PDF card without on_open must trigger offline download notification"
        );
    });
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let st = cx
            .global::<super::snippet::SnippetStore>()
            .entries
            .get(&FileId::from("F_TRUNC_SNIP"))
            .expect("SnippetStore entry for F_TRUNC_SNIP");
        assert!(st.expanded, "clicking toggle must expand truncated snippet");
        assert!(
            st.error
                .as_deref()
                .is_some_and(|e| e.contains("live Slack session")),
            "offline truncated snippet expand must record live-session error; got {:?}",
            st.error
        );

        // 2. fetch_clip_vtt_if_needed without fetcher sets signed-in error cleanly.
        let clip_id = FileId::from("F_VTT_OFFLINE");
        super::media_cards::fetch_clip_vtt_if_needed(
            clip_id.clone(),
            "https://files.slack.com/pri/clip.vtt".into(),
            window,
            cx,
        );
        let status = super::clip_transcript_status(&clip_id, cx);
        assert!(!status.loading);
        assert!(
            status
                .error
                .as_deref()
                .is_some_and(|e| e.contains("signed-in")),
            "fetch_clip_vtt_if_needed offline must record signed-in error; got {:?}",
            status.error
        );
    });
}

#[gpui::test]
fn letterboxed_image_shrinks_inside_narrow_container_without_clipping(cx: &mut TestAppContext) {
    use std::sync::Arc;

    use gpui::{AppContext as _, VisualTestContext, div, px};
    use slackless_core::types::{Message, Ts};

    use super::attachments_for_surface;
    use crate::fixtures::Fixtures;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let fixtures = Arc::new(crate::fixtures::load());
    // 1912x240 ultra-wide image -> box 716x108, inner 716x89.87 (letterboxed: img_h < box_h - 2).
    let msg = Message {
        ts: Ts::from("1700000010.000100"),
        files: vec![File {
            id: FileId::from("F_WIDE_LB"),
            name: Some("terminal.png".into()),
            mimetype: Some("image/png".into()),
            original_w: Some(1912),
            original_h: Some(240),
            thumb_480: Some("https://files.slack.com/t/480.png".into()),
            thumb_720: Some("https://files.slack.com/t/720.png".into()),
            ..Default::default()
        }],
        ..Default::default()
    };

    struct NarrowHost {
        fixtures: Arc<Fixtures>,
        msg: Message,
    }
    impl Render for NarrowHost {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            div().w(px(280.)).children(attachments_for_surface(
                &self.fixtures,
                None,
                &self.msg,
                ImageSurface::Channel,
                None,
                None,
                cx,
            ))
        }
    }

    let win = cx.open_window(
        gpui::size(gpui::px(400.), gpui::px(300.)),
        move |window, cx| {
            let host = cx.new(|_| NarrowHost { fixtures, msg });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let frame_bounds = vcx
        .debug_bounds("file-open-F_WIDE_LB")
        .expect("file-open-F_WIDE_LB");
    let inner_bounds = vcx
        .debug_bounds("file-inner-F_WIDE_LB")
        .expect("file-inner-F_WIDE_LB");
    assert!(
        f32::from(frame_bounds.size.width) <= 280.5,
        "frame must shrink to narrow container width; got {:?}",
        frame_bounds.size.width
    );
    assert!(
        f32::from(inner_bounds.size.width) <= f32::from(frame_bounds.size.width),
        "letterboxed inner wrapper must shrink with frame instead of clipping at 714px; inner={:?} frame={:?}",
        inner_bounds.size.width,
        frame_bounds.size.width
    );
}

#[gpui::test]
fn external_file_card_in_attachments_for_surface_routes_through_link_handler(
    cx: &mut TestAppContext,
) {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    use gpui::{AppContext as _, Modifiers, VisualTestContext, div};
    use slackless_core::types::{Message, Ts};

    use super::attachments_for_surface;
    use crate::fixtures::Fixtures;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let routed: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let routed_cb = routed.clone();
    let links: crate::messages::LinkHandler = Rc::new(move |target, _, _| {
        if let crate::messages::LinkTarget::Url(url) = target {
            routed_cb.borrow_mut().push(url.to_string());
        }
    });

    let fixtures = Arc::new(crate::fixtures::load());
    let msg = Message {
        ts: Ts::from("1700000011.000100"),
        files: vec![
            File {
                id: FileId::from("F_SURF_GDOC"),
                name: Some("Q4 Plan.gdoc".into()),
                is_external: true,
                external_type: Some("gdrive".into()),
                permalink: Some("https://docs.google.com/document/d/q4plan".into()),
                ..Default::default()
            },
            File {
                id: FileId::from("F_SURF_FIGMA"),
                name: Some("Design System".into()),
                is_external: true,
                external_type: Some("figma".into()),
                permalink: Some("figma://file/design-system".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    struct SurfaceHost {
        fixtures: Arc<Fixtures>,
        msg: Message,
        links: crate::messages::LinkHandler,
    }
    impl Render for SurfaceHost {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            div().size_full().p_2().children(attachments_for_surface(
                &self.fixtures,
                None,
                &self.msg,
                ImageSurface::Channel,
                None,
                Some(&self.links),
                cx,
            ))
        }
    }

    let win = cx.open_window(
        gpui::size(gpui::px(500.), gpui::px(300.)),
        move |window, cx| {
            let host = cx.new(|_| SurfaceHost {
                fixtures,
                msg,
                links,
            });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    for id in ["ext-file-card-F_SURF_GDOC", "ext-file-card-F_SURF_FIGMA"] {
        let pt = vcx
            .debug_bounds(id)
            .unwrap_or_else(|| panic!("{id} must render"))
            .center();
        vcx.simulate_click(pt, Modifiers::default());
    }
    vcx.run_until_parked();

    assert_eq!(
        routed.borrow().as_slice(),
        &[
            "https://docs.google.com/document/d/q4plan",
            "figma://file/design-system",
        ]
    );
}
