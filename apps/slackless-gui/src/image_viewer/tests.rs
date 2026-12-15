use super::item::{ViewerPdf, empty_placeholder_source, message_images, poster_source_if_present};
use super::pdf::{
    PDF_PAGE_GAP, PDF_STAGE_PAD_Y, VIEWER_PDF_MAX_H, VIEWER_PDF_MAX_W,
    minimap_scroll_target_for_page, pdf_minimap_layout, pdf_page_layout, pdf_render_tier,
    visible_minimap_pages, visible_pdf_pages,
};
use super::*;
use crate::blockkit::serde_json::json;
use gpui::{IntoElement, Render, px};
use slackless_core::types::{File, FileId, Message, Ts, UserId};

#[test]
fn message_images_collects_videos_alongside_images_in_order() {
    let fixtures = crate::fixtures::load();
    let mut video_file = File {
        id: FileId::from("F_VID1"),
        name: Some("demo.mp4".into()),
        mimetype: Some("video/mp4".into()),
        filetype: Some("mp4".into()),
        thumb_480: Some("https://files.slack.com/tmb/demo_480.jpg".into()),
        url_private: Some("https://files.slack.com/pri/demo.mp4".into()),
        url_private_download: Some("https://files.slack.com/dl/demo.mp4".into()),
        user: Some(UserId::from("U_ALICE")),
        timestamp: Some(1_700_000_123),
        ..Default::default()
    };
    video_file.extra.insert("duration_ms".into(), json!(18_500));
    video_file.extra.insert(
        "mp4".into(),
        json!("https://files.slack.com/stream/demo.mp4"),
    );
    video_file
        .extra
        .insert("transcript".into(), json!("Hello from the demo video"));
    video_file
        .extra
        .insert("vtt".into(), json!("https://files.slack.com/demo.vtt"));

    let image_file = File {
        id: FileId::from("F_IMG1"),
        name: Some("shot.png".into()),
        mimetype: Some("image/png".into()),
        url_private: Some("https://files.slack.com/pri/shot.png".into()),
        ..Default::default()
    };

    let video_no_poster = File {
        id: FileId::from("F_VID2"),
        name: Some("clip.mov".into()),
        filetype: Some("mov".into()),
        thumb_video: Some("https://files.slack.com/tmb/clip.mp4".into()),
        url_private: Some("https://files.slack.com/pri/clip.mov".into()),
        ..Default::default()
    };

    let video_no_url = File {
        id: FileId::from("F_VID_EMPTY"),
        name: Some("broken.mp4".into()),
        mimetype: Some("video/mp4".into()),
        ..Default::default()
    };

    let msg = Message {
        ts: Ts::from("1700000000.000100"),
        user: Some(UserId::from("U_BOB")),
        files: vec![image_file, video_file, video_no_poster, video_no_url],
        ..Default::default()
    };

    let entries = message_images(&fixtures, &msg);
    assert_eq!(entries.len(), 3, "video without playback URL is skipped");

    assert_eq!(entries[0].origin, ImageOrigin::File(0));
    assert_eq!(entries[0].image.media, ViewerMedia::Image);
    assert_eq!(entries[0].image.name, "shot.png");

    assert_eq!(entries[1].origin, ImageOrigin::File(1));
    assert_eq!(entries[1].image.name, "demo.mp4");
    assert_eq!(entries[1].image.user, Some(UserId::from("U_ALICE")));
    assert_eq!(entries[1].image.taken_at, Some(1_700_000_123));
    assert_eq!(
        entries[1].image.download,
        Some((
            "https://files.slack.com/dl/demo.mp4".to_owned(),
            "demo.mp4".to_owned()
        ))
    );
    assert!(poster_source_if_present(&entries[1].image.source).is_some());
    assert_eq!(
        entries[1].image.media,
        ViewerMedia::Video(ViewerVideo {
            file_id: "F_VID1".to_owned(),
            url: "https://files.slack.com/stream/demo.mp4".to_owned(),
            ext: "mp4".to_owned(),
            duration_ms: Some(18_500),
            inline_transcript: Some("Hello from the demo video".to_owned()),
            vtt_url: Some("https://files.slack.com/demo.vtt".to_owned()),
        })
    );

    assert_eq!(entries[2].origin, ImageOrigin::File(2));
    assert!(
        poster_source_if_present(&entries[2].image.source).is_none(),
        "video with only .mp4 thumb_video uses empty placeholder"
    );
    assert_eq!(
        entries[2].image.media,
        ViewerMedia::Video(ViewerVideo {
            file_id: "F_VID2".to_owned(),
            url: "https://files.slack.com/pri/clip.mov".to_owned(),
            ext: "mov".to_owned(),
            duration_ms: None,
            inline_transcript: None,
            vtt_url: None,
        })
    );

    // `collect_viewer_images` resolves the clicked video origin accurately.
    let (all, ix) = collect_viewer_images(
        &fixtures,
        std::iter::once(&msg),
        &msg.ts,
        &ImageOrigin::File(1),
    )
    .expect("clicked video must be found");
    assert_eq!(all.len(), 3);
    assert_eq!(ix, 1);
    let ViewerMedia::Video(video) = &all[ix].media else {
        panic!("the clicked item must be a video");
    };
    assert_eq!(video.file_id, "F_VID1");
}

#[gpui::test]
fn viewer_steps_between_image_and_video_and_cleans_up_on_close(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let items = Rc::new(vec![
        ViewerImage {
            source: empty_placeholder_source(),
            name: "photo.png".into(),
            user: None,
            taken_at: None,
            download: None,
            media: ViewerMedia::Image,
        },
        ViewerImage {
            source: empty_placeholder_source(),
            name: "demo.mp4".into(),
            user: None,
            taken_at: None,
            download: Some((
                "https://files.slack.com/dl/demo.mp4".into(),
                "demo.mp4".into(),
            )),
            media: ViewerMedia::Video(ViewerVideo {
                file_id: "F_DEMO".into(),
                url: "https://files.slack.com/pri/demo.mp4".into(),
                ext: "mp4".into(),
                duration_ms: Some(12_000),
                inline_transcript: Some("Welcome to the walkthrough clip.".into()),
                vtt_url: None,
            }),
        },
    ]);
    let (viewer, cx) = cx.add_window_view(|window, cx| {
        let entity = ImageViewer::new(
            Arc::new(crate::fixtures::load()),
            "#norce".into(),
            items,
            0,
            window,
            cx,
        );
        // Unwrap the created entity into a host view that mounts `ImageViewer`.
        struct Host(Entity<ImageViewer>);
        impl Render for Host {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                self.0.clone()
            }
        }
        Host(entity)
    });
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let iv = viewer.read(cx).0.clone();
        assert!(!iv.read(cx).is_video());
        iv.update(cx, |v, cx| v.step(1, window, cx));
        assert!(iv.read(cx).is_video());
        assert!(iv.read(cx).video_playback().is_some());
        assert!(!iv.read(cx).showing_transcript());
        iv.update(cx, |v, cx| v.toggle_transcript(window, cx));
        assert!(iv.read(cx).showing_transcript());
        let _ = window.draw(cx);
        // Stepping back to an image stops and clears video playback immediately and hides the transcript drawer.
        iv.update(cx, |v, cx| v.step(-1, window, cx));
        assert!(!iv.read(cx).is_video());
        assert!(!iv.read(cx).showing_transcript());
        assert!(iv.read(cx).video_playback().is_none());
        // Stepping onto video then closing via `evict_assets` stops playback immediately.
        iv.update(cx, |v, cx| v.step(1, window, cx));
        assert!(iv.read(cx).video_playback().is_some());
        iv.update(cx, |v, cx| v.toggle_transcript(window, cx));
        assert!(!iv.read(cx).showing_transcript());
        iv.update(cx, |v, cx| v.evict_assets(window, cx));
        assert!(iv.read(cx).video_playback().is_none());
    });
    cx.run_until_parked();
}

#[test]
fn message_images_collects_pdfs_alongside_images_and_videos() {
    let fixtures = crate::fixtures::load();
    let pdf_file = File {
        id: FileId::from("F_PDF1"),
        name: Some("architecture.pdf".into()),
        mimetype: Some("application/pdf".into()),
        filetype: Some("pdf".into()),
        thumb_pdf: Some("https://files.slack.com/tmb/architecture.png".into()),
        url_private: Some("https://files.slack.com/pri/architecture.pdf".into()),
        url_private_download: Some("https://files.slack.com/dl/architecture.pdf".into()),
        ..Default::default()
    };
    let msg = Message {
        ts: Ts::from("1700000001.000100"),
        user: Some(UserId::from("U_ALICE")),
        files: vec![pdf_file],
        ..Default::default()
    };
    let entries = message_images(&fixtures, &msg);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].origin, ImageOrigin::File(0));
    assert_eq!(entries[0].image.name, "architecture.pdf");
    assert_eq!(
        entries[0].image.media,
        ViewerMedia::Pdf(ViewerPdf {
            file_id: "F_PDF1".into(),
            url: "https://files.slack.com/dl/architecture.pdf".into(),
            local_path: None,
        })
    );
}

#[gpui::test]
fn viewer_renders_timestamped_clickable_transcript_cues(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let cues = vec![
        TranscriptCue {
            start_secs: 0.0,
            end_secs: 3.0,
            text: "First spoken segment.".into(),
        },
        TranscriptCue {
            start_secs: 3.5,
            end_secs: 7.0,
            text: "Second spoken segment.".into(),
        },
    ];
    let fixtures = Arc::new(crate::fixtures::load().with_file_transcript_cues(
        FileId::from("F_TIMED"),
        "First spoken segment. Second spoken segment.".into(),
        cues.clone(),
    ));
    let items = Rc::new(vec![ViewerImage {
        source: empty_placeholder_source(),
        name: "walkthrough.mp4".into(),
        user: None,
        taken_at: None,
        download: None,
        media: ViewerMedia::Video(ViewerVideo {
            file_id: "F_TIMED".into(),
            url: "https://files.slack.com/pri/walkthrough.mp4".into(),
            ext: "mp4".into(),
            duration_ms: Some(10_000),
            inline_transcript: None,
            vtt_url: None,
        }),
    }]);
    let (host, cx) = cx.add_window_view(|window, cx| {
        let entity = ImageViewer::new(fixtures, "#eng".into(), items, 0, window, cx);
        struct Host(Entity<ImageViewer>);
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.clone()
            }
        }
        Host(entity)
    });
    let (iv, transcript) = cx.update(|window, cx| {
        let iv = host.read(cx).0.clone();
        iv.update(cx, |v, cx| v.toggle_transcript(window, cx));
        assert!(iv.read(cx).showing_transcript());
        let _ = window.draw(cx);
        let transcript = iv
            .read(cx)
            .transcript
            .as_ref()
            .map(|(transcript, _)| transcript.clone())
            .expect("the open drawer is mounted");
        assert_eq!(
            transcript.read(cx).text.as_deref(),
            Some("First spoken segment. Second spoken segment.")
        );
        assert_eq!(&*transcript.read(cx).cues, cues.as_slice());
        // Verify cue row click tracking persists across re-renders while rejecting drag
        // selections and mismatched cue indices.
        transcript.update(cx, |t, cx| {
            t.record_cue_mouse_down(1, 1, gpui::point(px(40.), px(60.)));
            cx.notify();
        });
        let _ = window.draw(cx);
        assert!(
            transcript.update(cx, |t, _| t
                .take_cue_click(1, gpui::point(px(41.), px(61.)))),
            "cue click must survive a re-render between mouse-down and mouse-up"
        );
        transcript.update(cx, |t, cx| {
            t.record_cue_mouse_down(1, 1, gpui::point(px(40.), px(60.)));
            cx.notify();
        });
        let _ = window.draw(cx);
        assert!(
            !transcript.update(cx, |t, _| t
                .take_cue_click(1, gpui::point(px(75.), px(60.)))),
            "text drag-selection must NOT trigger a cue click seek"
        );
        (iv, transcript)
    });

    // The playhead repaints the drawer only when the cue under it changes, so the 30 fps
    // playback tick leaves the cue list alone.
    let repaints = Rc::new(std::cell::Cell::new(0));
    let counter = repaints.clone();
    let _watch =
        cx.update(|_, cx| cx.observe(&transcript, move |_, _| counter.set(counter.get() + 1)));
    for position in [0.5, 1.0, 2.5, 4.0, 4.5] {
        cx.update(|_, cx| {
            transcript.update(cx, |t, cx| t.set_playhead(position, true, cx));
        });
    }
    assert_eq!(repaints.get(), 2);
    assert_eq!(transcript.read_with(cx, |t, _| t.active_cue), Some(1));
    cx.update(|window, cx| iv.update(cx, |v, cx| v.evict_assets(window, cx)));
    cx.run_until_parked();
}

#[test]
fn pdf_multipage_layout_tracks_visible_pages_and_render_tiers() {
    let dims = vec![
        (612.0, 792.0),
        (612.0, 792.0),
        (960.0, 540.0),
        (612.0, 792.0),
    ];
    let layout = pdf_page_layout(&dims, 960.0, 720.0, 1.0);
    assert_eq!(layout.len(), 4);
    assert!((layout[0].y - PDF_STAGE_PAD_Y).abs() < 0.01);
    assert!(
        (layout[1].y - (layout[0].y + layout[0].h + PDF_PAGE_GAP)).abs() < 0.01,
        "consecutive page sheets must be separated by PDF_PAGE_GAP"
    );
    // Landscape slide keeps landscape aspect ratio.
    assert!(layout[2].w > layout[2].h);

    // At top of document, page 0 is active and pages 0..=2 are prefetched (page 1 peeks or neighbors).
    let (active, range) = visible_pdf_pages(&layout, 0.0, 720.0).expect("visible range");
    assert_eq!(active, 0);
    assert!(range.contains(&0) && range.contains(&1));

    // Scrolled to page 2 (index 2): active page updates to 2 and prefetches 1..=3.
    let (active2, range2) =
        visible_pdf_pages(&layout, layout[2].y - 10.0, 720.0).expect("visible page 2");
    assert_eq!(active2, 2);
    assert!(range2.contains(&1) && range2.contains(&2) && range2.contains(&3));

    // Zooming in escalates the rasterization tier for sharper text.
    assert_eq!(pdf_render_tier(0.5, 2.0), (1200, 1600));
    assert_eq!(pdf_render_tier(1.0, 2.0), (1800, 2400));
    assert_eq!(pdf_render_tier(2.0, 2.0), (2800, 3600));

    // Minimap layout & auto-scroll tracking on a 12-page PDF inside a 420px tall rail.
    let many_pages = vec![(612.0, 792.0); 12];
    let mm = pdf_minimap_layout(&many_pages);
    assert_eq!(mm.len(), 12);
    // Page 0 at scroll=0 is already comfortably in view (no scroll jump).
    assert_eq!(minimap_scroll_target_for_page(&mm, 0, 0.0, 420.0), None);
    // Scrolling main document to page 8 pulls the minimap down to center page 8.
    let target = minimap_scroll_target_for_page(&mm, 8, 0.0, 420.0)
        .expect("minimap must scroll down to reveal active page 8");
    assert!(target > 0.0);
    // Once scrolled to `target`, page 8 is centered and visible in minimap prefetch range.
    assert_eq!(minimap_scroll_target_for_page(&mm, 8, target, 420.0), None);
    let vis_mm = visible_minimap_pages(&mm, target, 420.0).expect("visible minimap range");
    assert!(vis_mm.contains(&8));
}

#[gpui::test]
fn viewer_renders_and_steps_multipage_local_pdf(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let path = std::env::temp_dir().join(format!(
        "slackless-viewer-pdf-test-{}.pdf",
        std::process::id()
    ));
    let pdf_bytes = {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offs = Vec::new();
        offs.push(out.len());
        out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        offs.push(out.len());
        out.extend_from_slice(
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>\nendobj\n",
        );
        offs.push(out.len());
        out.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] >>\nendobj\n",
        );
        offs.push(out.len());
        out.extend_from_slice(
            b"4 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] >>\nendobj\n",
        );
        offs.push(out.len());
        out.extend_from_slice(
            b"5 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] >>\nendobj\n",
        );
        let xref = out.len();
        out.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
        for o in offs {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
        );
        out
    };
    std::fs::write(&path, pdf_bytes).expect("write test PDF");

    let items = Rc::new(vec![ViewerImage {
        source: empty_placeholder_source(),
        name: "spec.pdf".into(),
        user: None,
        taken_at: None,
        download: None,
        media: ViewerMedia::Pdf(ViewerPdf {
            file_id: "F_LOCAL_PDF".into(),
            url: String::new(),
            local_path: Some(path.clone()),
        }),
    }]);
    let (host, cx) = cx.add_window_view(|window, cx| {
        let entity = ImageViewer::new(
            Arc::new(crate::fixtures::load()),
            "#eng".into(),
            items,
            0,
            window,
            cx,
        );
        struct Host(Entity<ImageViewer>);
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.clone()
            }
        }
        Host(entity)
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let iv = host.read(cx).0.clone();
        assert!(iv.read(cx).is_pdf());
        assert_eq!(iv.read(cx).pdf_page(), 0);
        assert_eq!(iv.read(cx).pdf_page_count(), Some(3));
        assert!(
            iv.read(cx).pdf_playback().is_some_and(|pb| {
                pb.page_dims.len() == 3
                    && pb.pages.contains_key(&0)
                    && pb.thumbs.contains_key(&0)
                    && pb.thumbs.contains_key(&2)
            }),
            "document open must populate all page dimensions, page 0, and visible minimap thumbs"
        );
        let _ = window.draw(cx);
        assert!(iv.update(cx, |v, cx| v.step_pdf_page(1, window, cx)));
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let iv = host.read(cx).0.clone();
        assert_eq!(iv.read(cx).pdf_page(), 1);
        assert!(iv.update(cx, |v, cx| v.step_pdf_page(1, window, cx)));
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let iv = host.read(cx).0.clone();
        assert_eq!(iv.read(cx).pdf_page(), 2);
        assert!(!iv.update(cx, |v, cx| v.step_pdf_page(1, window, cx)));
        let _ = window.draw(cx);
        assert!(iv.update(cx, |v, cx| v.step_pdf_page(-1, window, cx)));
        assert_eq!(iv.read(cx).pdf_page(), 1);
        iv.update(cx, |v, cx| v.evict_assets(window, cx));
        assert!(iv.read(cx).pdf_playback().is_none());
        assert!(
            crate::media::cached_pdf_page("F_LOCAL_PDF", 0, VIEWER_PDF_MAX_W, VIEWER_PDF_MAX_H, cx)
                .is_none(),
            "evict_assets must drop full-resolution viewer PDF pages from cache"
        );
    });
    cx.run_until_parked();
    let _ = std::fs::remove_file(&path);
}

#[gpui::test]
fn viewer_keystroke_isolation_handles_image_video_and_pdf(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let ks = |spec: &'static str| gpui::Keystroke::parse(spec).unwrap();
    let items = Rc::new(vec![
        ViewerImage {
            source: empty_placeholder_source(),
            name: "photo.png".into(),
            user: None,
            taken_at: None,
            download: None,
            media: ViewerMedia::Image,
        },
        ViewerImage {
            source: empty_placeholder_source(),
            name: "demo.mp4".into(),
            user: None,
            taken_at: None,
            download: None,
            media: ViewerMedia::Video(ViewerVideo {
                file_id: "F_VID_KEYS".into(),
                url: String::new(),
                ext: "mp4".into(),
                duration_ms: Some(12_000),
                vtt_url: None,
                inline_transcript: Some("hello world".into()),
            }),
        },
        ViewerImage {
            source: empty_placeholder_source(),
            name: "deck.pdf".into(),
            user: None,
            taken_at: None,
            download: None,
            media: ViewerMedia::Pdf(ViewerPdf {
                file_id: "F_PDF_KEYS".into(),
                url: String::new(),
                local_path: None,
            }),
        },
    ]);
    let (host, cx) = cx.add_window_view(|window, cx| {
        let entity = ImageViewer::new(
            Arc::new(crate::fixtures::load()),
            "#eng".into(),
            items,
            0,
            window,
            cx,
        );
        struct Host(Entity<ImageViewer>);
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.clone()
            }
        }
        Host(entity)
    });
    cx.update(|window, cx| {
        let iv = host.read(cx).0.clone();
        // On an image: up/down/space are absorbed so hidden transcript does not move;
        // plain `c` and `Cmd+C` are ignored; `Escape` requests close; `Cmd+Left` ignored.
        assert_eq!(
            iv.update(cx, |v, cx| v.handle_keystroke(&ks("up"), window, cx)),
            ViewerKeyOutcome::Handled
        );
        assert_eq!(
            iv.update(cx, |v, cx| v.handle_keystroke(&ks("space"), window, cx)),
            ViewerKeyOutcome::Handled
        );
        let pri_ks = |cx: &gpui::App, mac: &'static str, other: &'static str| {
            gpui::Keystroke::parse(if cx.platform_info().is_mac() {
                mac
            } else {
                other
            })
            .unwrap()
        };
        assert_eq!(
            iv.update(cx, |v, cx| v.handle_keystroke(&ks("c"), window, cx)),
            ViewerKeyOutcome::Ignored
        );
        assert_eq!(
            iv.update(cx, |v, cx| {
                let combo = pri_ks(cx, "cmd-c", "ctrl-c");
                v.handle_keystroke(&combo, window, cx)
            }),
            ViewerKeyOutcome::Ignored
        );
        assert_eq!(
            iv.update(cx, |v, cx| {
                let combo = pri_ks(cx, "cmd-left", "ctrl-left");
                v.handle_keystroke(&combo, window, cx)
            }),
            ViewerKeyOutcome::Ignored
        );
        assert_eq!(
            iv.update(cx, |v, cx| v.handle_keystroke(&ks("escape"), window, cx)),
            ViewerKeyOutcome::Close
        );

        // Step to video item: plain `c` toggles transcript, `Secondary+C` still passes through.
        assert_eq!(
            iv.update(cx, |v, cx| v.handle_keystroke(&ks("right"), window, cx)),
            ViewerKeyOutcome::Handled
        );
        assert!(iv.read(cx).is_video());
        assert_eq!(
            iv.update(cx, |v, cx| {
                let combo = pri_ks(cx, "cmd-c", "ctrl-c");
                v.handle_keystroke(&combo, window, cx)
            }),
            ViewerKeyOutcome::Ignored
        );
        assert!(!iv.read(cx).showing_transcript());
        assert_eq!(
            iv.update(cx, |v, cx| v.handle_keystroke(&ks("c"), window, cx)),
            ViewerKeyOutcome::Handled
        );
        assert!(iv.read(cx).showing_transcript());

        // Step to PDF item: shift-left on page 0 is still Handled (no leak to hidden UI).
        assert_eq!(
            iv.update(cx, |v, cx| v.handle_keystroke(&ks("right"), window, cx)),
            ViewerKeyOutcome::Handled
        );
        assert!(iv.read(cx).is_pdf());
        assert_eq!(
            iv.update(cx, |v, cx| v.handle_keystroke(
                &ks("shift-left"),
                window,
                cx
            )),
            ViewerKeyOutcome::Handled
        );
        assert_eq!(
            iv.update(cx, |v, cx| v.handle_keystroke(&ks("up"), window, cx)),
            ViewerKeyOutcome::Handled
        );
        iv.update(cx, |v, cx| v.evict_assets(window, cx));
    });
}

#[gpui::test]
fn viewer_extracts_selects_and_copies_pdf_text(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let path = std::env::temp_dir().join(format!(
        "slackless-viewer-pdf-text-test-{}.pdf",
        std::process::id()
    ));
    let stream =
        "BT /F1 18 Tf 72 720 Td [(Hello) -450 (PDF)] TJ 0 -28 Td (Selectable text) Tj ET\n";
    let pdf_bytes = {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offs = Vec::new();
        offs.push(out.len());
        out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        offs.push(out.len());
        out.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        offs.push(out.len());
        out.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n",
        );
        offs.push(out.len());
        out.extend_from_slice(
            b"4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
        );
        offs.push(out.len());
        out.extend_from_slice(
            format!(
                "5 0 obj\n<< /Length {} >>\nstream\n{stream}endstream\nendobj\n",
                stream.len()
            )
            .as_bytes(),
        );
        let xref = out.len();
        out.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
        for o in offs {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
        );
        out
    };
    std::fs::write(&path, pdf_bytes).expect("write text PDF");

    let items = Rc::new(vec![ViewerImage {
        source: empty_placeholder_source(),
        name: "guide.pdf".into(),
        user: None,
        taken_at: None,
        download: None,
        media: ViewerMedia::Pdf(ViewerPdf {
            file_id: "F_TEXT_PDF".into(),
            url: String::new(),
            local_path: Some(path.clone()),
        }),
    }]);
    let (host, cx) = cx.add_window_view(|window, cx| {
        let entity = ImageViewer::new(
            Arc::new(crate::fixtures::load()),
            "#eng".into(),
            items,
            0,
            window,
            cx,
        );
        struct Host(Entity<ImageViewer>);
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.clone()
            }
        }
        Host(entity)
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let iv = host.read(cx).0.clone();
        assert!(!iv.read(cx).has_pdf_selection());
        // Secondary+A selects all extracted text on the active PDF page.
        let select_all = gpui::Keystroke::parse(if cx.platform_info().is_mac() {
            "cmd-a"
        } else {
            "ctrl-a"
        })
        .unwrap();
        let copy = gpui::Keystroke::parse(if cx.platform_info().is_mac() {
            "cmd-c"
        } else {
            "ctrl-c"
        })
        .unwrap();
        assert_eq!(
            iv.update(cx, |v, cx| v.handle_keystroke(&select_all, window, cx)),
            ViewerKeyOutcome::Handled
        );
        assert!(iv.read(cx).has_pdf_selection());
        assert_eq!(
            iv.read(cx).selected_pdf_text().as_deref(),
            Some("Hello PDF\nSelectable text")
        );
        let _ = window.draw(cx);
        // Secondary+C copies the selected PDF text to the clipboard.
        assert_eq!(
            iv.update(cx, |v, cx| v.handle_keystroke(&copy, window, cx)),
            ViewerKeyOutcome::Handled
        );
        assert_eq!(
            cx.read_from_clipboard().and_then(|c| c.text()),
            Some("Hello PDF\nSelectable text".to_owned())
        );

        // Toggle PDF minimap and draw stage with minimap visible.
        iv.update(cx, |v, cx| v.toggle_pdf_minimap(window, cx));
        let _ = window.draw(cx);

        // Exercise pdf_mouse_down (double-click word, triple-click line, single-click + drag)
        // using real painted page_bounds and extracted character coordinates.
        iv.update(cx, |v, cx| {
            let (bounds, first_char_pos, last_char_pos) = match v.playback.as_ref() {
                Some(Playback::Pdf(pb)) => {
                    let b = pb.page_bounds.get(&0).expect("page 0 bounds").get();
                    let pt = pb.page_texts.get(&0).expect("page 0 text");
                    assert!(pt.chars.len() >= 8);
                    let to_win = |ix: usize| {
                        let c = &pt.chars[ix];
                        let nx = ((c.x0 + c.x1) * 0.5) / pt.page_width;
                        let ny = ((c.y0 + c.y1) * 0.5) / pt.page_height;
                        gpui::point(
                            b.origin.x + b.size.width * nx,
                            b.origin.y + b.size.height * ny,
                        )
                    };
                    (b, to_win(0), to_win(4))
                }
                _ => panic!("expected Pdf playback"),
            };
            assert!(bounds.size.width > gpui::px(0.));

            // Double-click selects the word "Hello".
            v.pdf_mouse_down(0, first_char_pos, 2, false, cx);
            assert_eq!(v.selected_pdf_text().as_deref(), Some("Hello"));

            // Triple-click selects the full line "Hello PDF".
            v.pdf_mouse_down(0, first_char_pos, 3, false, cx);
            assert_eq!(v.selected_pdf_text().as_deref(), Some("Hello PDF"));

            // Single-click + drag across characters selects "Hello", mouse-up keeps it;
            // bare single-click + mouse-up clears selection.
            v.pdf_mouse_down(0, first_char_pos, 1, false, cx);
            assert!(v.is_dragging_pdf_selection());
            v.pdf_mouse_move(last_char_pos, cx);
            v.pdf_mouse_up(cx);
            assert!(!v.is_dragging_pdf_selection());
            assert_eq!(v.selected_pdf_text().as_deref(), Some("Hello"));

            v.pdf_mouse_down(0, first_char_pos, 1, false, cx);
            v.pdf_mouse_up(cx);
            assert!(!v.has_pdf_selection());
        });
        let _ = window.draw(cx);

        // visible_pdf_pages empty layout & no-overlap closest-page fallback.
        assert_eq!(super::pdf::visible_pdf_pages(&[], 0.0, 500.0), None);
        let two_pages = super::pdf::pdf_page_layout(&[(612., 792.), (612., 792.)], 800., 600., 1.0);
        assert_eq!(
            super::pdf::visible_pdf_pages(&two_pages, 50_000.0, 600.0),
            Some((1, 0..=1))
        );

        // Exercise pdf_stage loading, error, and multi-page unrendered states + minimap visibility.
        iv.update(cx, |v, cx| {
            v.toggle_pdf_minimap(window, cx);
            assert!(v.pdf_minimap_visible());
            if let Some(Playback::Pdf(pb)) = v.playback.as_mut() {
                pb.error = Some("corrupt pdf".into());
            }
            assert!(!v.pdf_minimap_visible());
            cx.notify();
        });
        let _ = window.draw(cx);

        iv.update(cx, |v, cx| {
            if let Some(Playback::Pdf(pb)) = v.playback.as_mut() {
                pb.error = None;
                pb.loading_doc = true;
            }
            assert!(!v.pdf_minimap_visible());
            cx.notify();
        });
        let _ = window.draw(cx);

        iv.update(cx, |v, cx| {
            if let Some(Playback::Pdf(pb)) = v.playback.as_mut() {
                pb.loading_doc = false;
                pb.page_dims = vec![(612., 792.), (612., 792.)];
                pb.pages.clear();
                pb.rendering.insert((1, 800));
            }
            assert!(v.pdf_minimap_visible());
            cx.notify();
        });
        let _ = window.draw(cx);

        iv.update(cx, |v, cx| v.evict_assets(window, cx));
    });
    cx.run_until_parked();
    let _ = std::fs::remove_file(&path);
}

#[gpui::test]
fn viewer_transcript_states_and_image_viewer_keyboard_shortcuts_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Keystroke;
    use slackless_core::types::{FileId, TranscriptCue};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    // 1. Mount ImageViewer on a Video item and toggle the transcript drawer across empty,
    //    plain-text, and timed-cue states, then exercise copy/summarize/close on ViewerTranscript.
    let mut fx_base = crate::fixtures::load();
    fx_base.sample = false;
    let fx = Arc::new(fx_base);
    let video = ViewerVideo {
        file_id: "F_TR_VIEW".into(),
        url: "https://files.slack.com/pri/demo.mp4".into(),
        ext: "mp4".into(),
        vtt_url: None,
        inline_transcript: None,
        duration_ms: Some(12_000),
    };
    let vid_items = Rc::new(vec![ViewerImage {
        source: empty_placeholder_source(),
        name: "demo.mp4".into(),
        user: Some(fx.self_user.clone()),
        taken_at: None,
        download: None,
        media: ViewerMedia::Video(video),
    }]);
    let summarized = Rc::new(std::cell::Cell::new(false));
    let sum_cb = summarized.clone();
    let vid_slot = Rc::new(RefCell::new(None));
    let vid_slot_in = vid_slot.clone();
    let fx_v = fx.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(960.), gpui::px(700.)),
        move |window, cx| {
            let iv = ImageViewer::new(fx_v, "#eng".into(), vid_items, 0, window, cx);
            cx.subscribe(&iv, move |_, _, ev: &ViewerEvent, _| {
                if matches!(ev, ViewerEvent::SummarizeTranscript { .. }) {
                    sum_cb.set(true);
                }
            })
            .detach();
            *vid_slot_in.borrow_mut() = Some(iv.clone());
            gpui_kit::base::Root::new(iv, window, cx)
        },
    );
    let iv_vid = vid_slot.borrow_mut().take().expect("video ImageViewer");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // Toggle transcript drawer open (empty state -> renders "No transcript available yet." + Transcribe).
    vcx.update(|window, cx| {
        iv_vid.update(cx, |v, cx| v.toggle_transcript(window, cx));
        let _ = window.draw(cx);
        assert!(iv_vid.read(cx).transcript.is_some());
    });
    // Switch fixtures to include plain transcript -> renders selectable transcript text.
    vcx.update(|window, cx| {
        let mut fx_plain = crate::fixtures::load()
            .with_file_transcript(FileId::from("F_TR_VIEW"), "Plain summary transcript".into());
        fx_plain.sample = false;
        iv_vid.update(cx, |v, cx| v.set_fixtures(Arc::new(fx_plain), cx));
        let _ = window.draw(cx);
    });
    // Switch fixtures to include timed cues -> renders cue list rows, tracks playhead, and triggers copy/summarize!
    vcx.update(|window, cx| {
        let mut fx_cues = crate::fixtures::load().with_file_transcript_cues(
            FileId::from("F_TR_VIEW"),
            "Welcome to the walkthrough. Now let's review metrics.".into(),
            vec![
                TranscriptCue {
                    start_secs: 0.0,
                    end_secs: 4.5,
                    text: "Welcome to the walkthrough.".into(),
                },
                TranscriptCue {
                    start_secs: 4.5,
                    end_secs: 9.0,
                    text: "Now let's review metrics.".into(),
                },
            ],
        );
        fx_cues.sample = false;
        iv_vid.update(cx, |v, cx| v.set_fixtures(Arc::new(fx_cues), cx));
        let _ = window.draw(cx);
        let tr_ent = iv_vid
            .read(cx)
            .transcript
            .as_ref()
            .expect("mounted ViewerTranscript")
            .0
            .clone();
        tr_ent.update(cx, |t, cx| {
            t.set_playhead(5.0, true, cx);
            let pt = gpui::point(gpui::px(20.), gpui::px(20.));
            t.record_cue_mouse_down(1, 1, pt);
            assert!(t.take_cue_click(1, pt));
        });
        let _ = window.draw(cx);
    });
    // Click Copy and Summarize in the mounted ViewerTranscript drawer and assert both outcomes.
    let copy_pt = vcx
        .debug_bounds("viewer-transcript-copy")
        .expect("viewer-transcript-copy button")
        .center();
    vcx.simulate_click(copy_pt, gpui::Modifiers::default());
    let sum_pt = vcx
        .debug_bounds("viewer-transcript-summarize")
        .expect("viewer-transcript-summarize button")
        .center();
    vcx.simulate_click(sum_pt, gpui::Modifiers::default());
    vcx.run_until_parked();
    assert!(
        summarized.get(),
        "clicking Summarize in ViewerTranscript must emit ViewerEvent::SummarizeTranscript"
    );
    vcx.update(|window, cx| {
        let clip = cx
            .read_from_clipboard()
            .and_then(|c| c.text())
            .unwrap_or_default();
        assert!(
            clip.contains("Welcome to the walkthrough"),
            "clicking Copy must write transcript text to clipboard; got {clip:?}"
        );
        iv_vid.update(cx, |v, cx| v.toggle_transcript(window, cx));
        assert!(
            iv_vid.read(cx).transcript.is_none(),
            "toggling transcript off must unmount ViewerTranscript"
        );
    });

    // 2. ImageViewer keyboard shortcuts: next/prev image, zoom in/out/reset, escape, and close button.
    let items = Rc::new(vec![
        ViewerImage {
            source: empty_placeholder_source(),
            name: "first.png".into(),
            user: Some(fx.self_user.clone()),
            taken_at: None,
            download: None,
            media: ViewerMedia::Image,
        },
        ViewerImage {
            source: empty_placeholder_source(),
            name: "second.png".into(),
            user: None,
            taken_at: None,
            download: None,
            media: ViewerMedia::Image,
        },
    ]);
    let closed = Rc::new(std::cell::Cell::new(false));
    let closed_cb = closed.clone();
    let iv_slot = Rc::new(RefCell::new(None));
    let iv_slot_in = iv_slot.clone();
    let win2 = cx.open_window(
        gpui::size(gpui::px(900.), gpui::px(700.)),
        move |window, cx| {
            let iv = ImageViewer::new(fx, "#eng".into(), items, 0, window, cx);
            cx.subscribe(&iv, move |_, _, ev: &ViewerEvent, _| {
                if matches!(ev, ViewerEvent::Close) {
                    closed_cb.set(true);
                }
            })
            .detach();
            *iv_slot_in.borrow_mut() = Some(iv.clone());
            gpui_kit::base::Root::new(iv, window, cx)
        },
    );
    let iv = iv_slot.borrow_mut().take().expect("ImageViewer");
    let mut vcx2 = gpui_kit::VisualTestContext::from_window(win2.into(), cx);
    vcx2.update(|window, cx| {
        let _ = window.draw(cx);
        for (key, expected) in [
            ("right", ViewerKeyOutcome::Handled),
            ("left", ViewerKeyOutcome::Handled),
            ("+", ViewerKeyOutcome::Handled),
            ("-", ViewerKeyOutcome::Handled),
            ("0", ViewerKeyOutcome::Handled),
            ("escape", ViewerKeyOutcome::Close),
        ] {
            let ks = Keystroke::parse(key).unwrap();
            let outcome = iv.update(cx, |v, cx| v.handle_keystroke(&ks, window, cx));
            assert_eq!(outcome, expected, "key `{key}` outcome mismatch");
        }
        let _ = window.draw(cx);
    });
    let close_pt = vcx2
        .debug_bounds("viewer-close")
        .expect("viewer-close button")
        .center();
    vcx2.simulate_click(close_pt, gpui::Modifiers::default());
    vcx2.run_until_parked();
    assert!(
        closed.get(),
        "clicking viewer-close must emit ViewerEvent::Close"
    );
}
