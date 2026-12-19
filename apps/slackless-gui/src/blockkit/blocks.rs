//! Block Kit container and modern block renderers (video, call, alert, card, plan, tables, etc.).

use gpui_kit::gpui::{
    AvailableSpace, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, LayoutId,
    Pixels, Style, point, relative, size,
};

use super::*;

/// Returns the trimmed URL when `url` is a non-empty, syntactically valid `http://` or `https://`
/// image URL that GPUI can decode, rejecting empty/whitespace strings, malformed authorities,
/// `javascript:` / `data:` URIs, relative paths (which GPUI would otherwise treat as
/// `Resource::Embedded` asset-cache lookups), and non-image media containers (such as `.mp4` or
/// `.pdf`). Extensionless CDN and favicon URLs are accepted.
pub(super) fn valid_http_image_url(url: &str) -> Option<&str> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let (scheme, rest) = trimmed.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || rest.is_empty()
        || rest.starts_with(['/', '\\'])
    {
        return None;
    }
    let parsed = gpui_kit::gpui::http_client::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.has_host()
        || !crate::files::is_decodable_image_url(trimmed)
    {
        return None;
    }
    Some(trimmed)
}

/// Slack's Block Kit `video` block: clickable title + thumbnail preview + description/provider.
pub(super) fn video_block(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let theme = cx.theme();
    let (border, muted, fg, bg) = (
        theme.border,
        theme.muted_foreground,
        theme.foreground,
        theme.muted,
    );
    let title = text_of(&raw["title"])
        .or_else(|| raw["title"].as_str())
        .unwrap_or("Video")
        .to_owned();
    let url = raw["title_url"]
        .as_str()
        .or_else(|| raw["video_url"].as_str())
        .map(str::to_owned);
    let description = text_of(&raw["description"])
        .or_else(|| raw["description"].as_str())
        .map(|s| plain_label(s, cx));
    let provider = raw["provider_name"]
        .as_str()
        .or_else(|| raw["author_name"].as_str())
        .map(str::to_owned);
    let thumb_url = raw["thumbnail_url"]
        .as_str()
        .and_then(valid_http_image_url)
        .map(str::to_owned);

    let title_el: AnyElement = match url.clone() {
        Some(href) => routed_link(
            format!("bk-video-{}-{ix}", kcx.ts.as_str()),
            plain_label(&title, cx),
            href,
            kcx,
            FontWeight::SEMIBOLD,
            cx,
        )
        .into_any_element(),
        None => div()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(fg)
            .child(plain_label(&title, cx))
            .into_any_element(),
    };

    let mut card = v_flex()
        .w_full()
        .max_w(px(440.))
        .gap_1p5()
        .p_2p5()
        .rounded_lg()
        .border_1()
        .border_color(border)
        .bg(bg);
    if let Some(prov) = provider {
        let icon_el: AnyElement = if let Some(icon_url) = raw["provider_icon_url"]
            .as_str()
            .and_then(valid_http_image_url)
        {
            div()
                .size(px(14.))
                .flex_none()
                .overflow_hidden()
                .rounded(px(3.))
                .child(
                    crate::media::Picture::new(ImageSource::from(SharedString::from(
                        icon_url.to_owned(),
                    )))
                    .fit(ObjectFit::Cover)
                    .radius(px(3.)),
                )
                .into_any_element()
        } else {
            Icon::new(IconName::Video)
                .size(px(12.))
                .text_color(muted)
                .into_any_element()
        };
        card = card.child(
            h_flex()
                .items_center()
                .gap_1p5()
                .text_xs()
                .text_color(muted)
                .child(icon_el)
                .child(prov),
        );
    }
    card = card.child(title_el);
    if let Some(desc) = description {
        card = card.child(div().text_xs().text_color(muted).child(desc));
    }
    let direct_video_url = raw["video_url"].as_str().map(str::to_owned);
    if let Some(thumb) = thumb_url {
        let vid_id = format!("bk-video-{}-{ix}", kcx.ts.as_str());
        if let Some(snap) = crate::media::inline_video_snapshot(&vid_id, cx) {
            let fg = crate::theme::media_overlay_foreground();
            let id_toggle = vid_id.clone();
            let id_rate = vid_id.clone();
            let id_mute = vid_id.clone();
            let id_close = vid_id.clone();
            let id_play = vid_id.clone();
            let poster = Some(ImageSource::from(SharedString::from(thumb)));
            card = card.child(
                div()
                    .id(SharedString::from(format!(
                        "bk-video-active-{}-{ix}",
                        kcx.ts.as_str()
                    )))
                    .relative()
                    .w_full()
                    .h(px(220.))
                    .rounded_md()
                    .overflow_hidden()
                    .bg(theme.secondary)
                    .cursor_pointer()
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        crate::media::toggle_inline_video_pause(&id_toggle, window, cx);
                    })
                    .child(crate::media::render_video_surface(
                        snap.surface,
                        poster,
                        px(6.),
                    ))
                    // The dock follows this card's visibility, as it does the file card's.
                    .child(crate::media::inline_video_visibility_probe(vid_id.clone()))
                    .child(
                        h_flex()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .items_center()
                            .justify_between()
                            .px_2()
                            .py_1()
                            .bg(crate::theme::media_overlay_scrim_strong())
                            .on_mouse_down(gpui_kit::gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation()
                            })
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "bk-video-play-{}-{ix}",
                                                kcx.ts.as_str()
                                            )))
                                            .cursor_pointer()
                                            .on_click(move |_, window, cx| {
                                                cx.stop_propagation();
                                                crate::media::toggle_inline_video_pause(
                                                    &id_play, window, cx,
                                                );
                                            })
                                            .child(
                                                Icon::new(if snap.playing {
                                                    IconName::Pause
                                                } else {
                                                    IconName::Play
                                                })
                                                .size(px(14.))
                                                .text_color(fg),
                                            ),
                                    )
                                    .child(div().text_size(px(10.)).text_color(fg).child(format!(
                                        "{} / {}",
                                        crate::media::format_video_time(snap.position_secs),
                                        crate::media::format_video_time(snap.duration_secs)
                                    ))),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "bk-video-rate-{}-{ix}",
                                                kcx.ts.as_str()
                                            )))
                                            .debug_selector(|| {
                                                format!("bk-video-rate-{}-{ix}", kcx.ts.as_str())
                                            })
                                            .px_1()
                                            .py(px(1.))
                                            .rounded_sm()
                                            .text_size(px(10.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(fg)
                                            .cursor_pointer()
                                            .on_click(move |_, window, cx| {
                                                cx.stop_propagation();
                                                crate::media::cycle_inline_video_rate(
                                                    &id_rate, window, cx,
                                                );
                                            })
                                            .child(crate::media::format_playback_rate(snap.rate)),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "bk-video-mute-{}-{ix}",
                                                kcx.ts.as_str()
                                            )))
                                            .debug_selector(|| {
                                                format!("bk-video-mute-{}-{ix}", kcx.ts.as_str())
                                            })
                                            .p_1()
                                            .cursor_pointer()
                                            .on_click(move |_, window, cx| {
                                                cx.stop_propagation();
                                                crate::media::toggle_inline_video_mute(
                                                    &id_mute, window, cx,
                                                );
                                            })
                                            .child(
                                                Icon::new(if snap.muted {
                                                    IconName::VolumeX
                                                } else {
                                                    IconName::Volume2
                                                })
                                                .size(px(14.))
                                                .text_color(fg),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "bk-video-close-{}-{ix}",
                                                kcx.ts.as_str()
                                            )))
                                            .debug_selector(|| {
                                                format!("bk-video-close-{}-{ix}", kcx.ts.as_str())
                                            })
                                            .p_1()
                                            .cursor_pointer()
                                            .on_click(move |_, window, cx| {
                                                cx.stop_propagation();
                                                crate::media::stop_inline_video(
                                                    &id_close, window, cx,
                                                );
                                            })
                                            .child(
                                                Icon::new(IconName::X).size(px(14.)).text_color(fg),
                                            ),
                                    ),
                            ),
                    ),
            );
        } else {
            let thumb_box = div()
                .relative()
                .w_full()
                .h(px(180.))
                .rounded_md()
                .overflow_hidden()
                .bg(theme.secondary)
                .child(
                    crate::media::Picture::new(ImageSource::from(SharedString::from(thumb)))
                        .fit(ObjectFit::Contain)
                        .radius(px(6.)),
                )
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .size(px(40.))
                                .rounded_full()
                                .bg(crate::theme::media_overlay_scrim_strong())
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(IconName::Play)
                                        .size(px(18.))
                                        .text_color(crate::theme::media_overlay_foreground()),
                                ),
                        ),
                );
            if let Some(href) = direct_video_url.clone().or(url) {
                let (is_direct_media, media_ext) = {
                    let path_part = href
                        .split(['?', '#'])
                        .next()
                        .unwrap_or(&href)
                        .to_ascii_lowercase();
                    let ext = if path_part.ends_with(".mov") {
                        "mov"
                    } else if path_part.ends_with(".webm") {
                        "webm"
                    } else {
                        "mp4"
                    };
                    let direct = path_part.ends_with(".mp4")
                        || path_part.ends_with(".mov")
                        || path_part.ends_with(".webm")
                        || crate::media::is_hls_url(&href)
                        || href.to_ascii_lowercase().contains("files.slack.com");
                    (direct, ext.to_owned())
                };
                let target = LinkTarget::Url(href.clone().into());
                let links = kcx.links.clone();
                card = card.child(
                    div()
                        .id(SharedString::from(format!(
                            "bk-video-thumb-{}-{ix}",
                            kcx.ts.as_str()
                        )))
                        .debug_selector(|| format!("bk-video-thumb-{}-{ix}", kcx.ts.as_str()))
                        .cursor_pointer()
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            if is_direct_media {
                                crate::media::play_inline_video(
                                    vid_id.clone(),
                                    href.clone(),
                                    media_ext.clone(),
                                    None,
                                    window,
                                    cx,
                                );
                            } else {
                                messages::route_link(links.as_ref(), target.clone(), window, cx);
                            }
                        })
                        .child(thumb_box),
                );
            } else {
                card = card.child(thumb_box);
            }
        }
    }
    card
}

/// Slack's Block Kit `call` block (third-party / legacy calls, `F-COLLAB-086..088`):
/// supports both inline `call` / `call.v1` JSON and hydrated `calls.info` updates with provider
/// badges, live participant list, Join / Open in browser / Copy link / Refresh actions, and
/// ended duration state.
pub(super) fn call_block(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let theme = cx.theme();
    let call_outer = raw.get("call").unwrap_or(raw);
    let call = call_outer
        .get("v1")
        .filter(|v| v.is_object())
        .unwrap_or(call_outer);
    let call_id = call["id"]
        .as_str()
        .or_else(|| raw["call_id"].as_str())
        .or_else(|| call_outer["id"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let hydrated = call_id
        .as_deref()
        .and_then(|id| kcx.kit.and_then(|kit| kit.read(cx).call_info(id).cloned()));

    let title = hydrated
        .as_ref()
        .and_then(|h| h.title.as_deref())
        .filter(|s| !s.is_empty())
        .or_else(|| call["title"].as_str().filter(|s| !s.is_empty()))
        .or_else(|| call["name"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("Call")
        .to_owned();
    let date_start = hydrated
        .as_ref()
        .and_then(|h| h.date_start)
        .or_else(|| call["date_start"].as_i64());
    let date_end = hydrated
        .as_ref()
        .and_then(|h| h.date_end)
        .or_else(|| call["date_end"].as_i64());
    let ended = date_end.is_some_and(|t| t > 0) || call["has_ended"].as_bool().unwrap_or(false);

    let participant_names: Vec<String> = if let Some(ref h) = hydrated {
        h.users
            .iter()
            .filter_map(|p| {
                p.slack_id
                    .as_deref()
                    .map(|uid| kcx.fixtures.user_name(&UserId::from(uid)).to_owned())
                    .or_else(|| p.display_name.clone())
            })
            .collect()
    } else {
        call["active_participants"]
            .as_array()
            .or_else(|| call["users"].as_array())
            .or_else(|| call["all_participants"].as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| {
                        p["slack_id"]
                            .as_str()
                            .map(|uid| kcx.fixtures.user_name(&UserId::from(uid)).to_owned())
                            .or_else(|| p["display_name"].as_str().map(str::to_owned))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let participants = participant_names.len();

    let web_join_url = hydrated
        .as_ref()
        .and_then(|h| h.join_url.clone())
        .or_else(|| call["join_url"].as_str().map(str::to_owned))
        .filter(|s| !s.is_empty());
    let desktop_join_url = hydrated
        .as_ref()
        .and_then(|h| h.desktop_app_join_url.clone())
        .or_else(|| call["desktop_app_join_url"].as_str().map(str::to_owned))
        .filter(|s| !s.is_empty());
    let primary_join_url = desktop_join_url.clone().or_else(|| web_join_url.clone());
    let copy_url = web_join_url.clone().or_else(|| desktop_join_url.clone());
    let provider = web_join_url
        .as_deref()
        .and_then(slackless_core::domain::calling::call_provider_for_url)
        .or_else(|| {
            desktop_join_url
                .as_deref()
                .and_then(slackless_core::domain::calling::call_provider_for_url)
        });

    let duration_label = match (date_start, date_end) {
        (Some(start), Some(end)) if end > start => {
            let mins = ((end - start) + 30) / 60;
            if mins >= 60 {
                Some(format!("{}h {}m", mins / 60, mins % 60))
            } else if mins >= 1 {
                Some(format!("{mins}m"))
            } else {
                Some("<1m".to_owned())
            }
        }
        _ => None,
    };

    let status = if ended {
        match (duration_label, participants) {
            (Some(dur), n) if n > 0 => format!(
                "Call ended · {dur} · {n} {}",
                if n == 1 {
                    "participant"
                } else {
                    "participants"
                }
            ),
            (Some(dur), _) => format!("Call ended · {dur}"),
            (None, n) if n > 0 => format!(
                "Call ended · {n} {}",
                if n == 1 {
                    "participant"
                } else {
                    "participants"
                }
            ),
            (None, _) => "Call ended".to_owned(),
        }
    } else if participants > 0 {
        let preview = if participants <= 3 {
            participant_names.join(", ")
        } else {
            format!(
                "{}, {} +{} more",
                participant_names[0],
                participant_names[1],
                participants - 2
            )
        };
        format!("Live · {preview}")
    } else {
        "Live call".to_owned()
    };

    let mut action_row = h_flex().flex_none().items_center().gap_1p5();
    if !ended && let Some(href) = primary_join_url {
        let target = LinkTarget::Url(href.into());
        let links = kcx.links.clone();
        action_row = action_row.child(
            Button::new(SharedString::from(format!(
                "bk-call-join-{}-{ix}",
                kcx.ts.as_str()
            )))
            .debug_selector(|| format!("bk-call-join-{}-{ix}", kcx.ts.as_str()))
            .primary()
            .with_size(Size::XSmall)
            .icon(IconName::Video)
            .label("Join")
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                messages::route_link(links.as_ref(), target.clone(), window, cx)
            }),
        );
    }
    if !ended
        && let (Some(desktop), Some(web)) = (&desktop_join_url, &web_join_url)
        && desktop != web
    {
        let target = LinkTarget::Url(web.clone().into());
        let links = kcx.links.clone();
        action_row = action_row.child(
            Button::new(SharedString::from(format!(
                "bk-call-web-{}-{ix}",
                kcx.ts.as_str()
            )))
            .outline()
            .with_size(Size::XSmall)
            .icon(IconName::ExternalLink)
            .tooltip("Join in browser")
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                messages::route_link(links.as_ref(), target.clone(), window, cx)
            }),
        );
    }
    if let Some(url) = copy_url {
        action_row = action_row.child(
            Button::new(SharedString::from(format!(
                "bk-call-copy-{}-{ix}",
                kcx.ts.as_str()
            )))
            .debug_selector(|| format!("bk-call-copy-{}-{ix}", kcx.ts.as_str()))
            .ghost()
            .with_size(Size::XSmall)
            .icon(IconName::Link)
            .tooltip("Copy call link")
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                cx.write_to_clipboard(gpui_kit::gpui::ClipboardItem::new_string(url.clone()));
                actions::notify(
                    "Call link copied",
                    "Copied meeting URL to clipboard.",
                    window,
                    cx,
                );
            }),
        );
    }
    if !ended && let (Some(id), Some(on_refresh)) = (call_id.clone(), kcx.on_call_refresh.clone()) {
        action_row = action_row.child(
            Button::new(SharedString::from(format!(
                "bk-call-refresh-{}-{ix}",
                kcx.ts.as_str()
            )))
            .ghost()
            .with_size(Size::XSmall)
            .icon(IconName::RefreshCw)
            .tooltip("Refresh call status")
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                on_refresh(id.clone(), cx);
            }),
        );
    }

    h_flex()
        .w_full()
        .max_w(px(500.))
        .items_center()
        .gap_3()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(if ended {
            theme.border
        } else {
            theme.success.opacity(0.45)
        })
        .bg(theme.muted)
        .child(
            div()
                .flex_none()
                .size(px(36.))
                .rounded_md()
                .bg(if ended {
                    theme.secondary
                } else {
                    theme.success.opacity(0.18)
                })
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Icon::new(if ended {
                        IconName::PhoneOff
                    } else if provider.is_some() {
                        IconName::Video
                    } else {
                        IconName::Headphones
                    })
                    .size(px(16.))
                    .text_color(if ended {
                        theme.muted_foreground
                    } else {
                        theme.success
                    }),
                ),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(plain_label(&title, cx)),
                        )
                        .when_some(provider, |hdr, prov| {
                            hdr.child(
                                div()
                                    .flex_none()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded_sm()
                                    .bg(theme.secondary)
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.muted_foreground)
                                    .child(prov),
                            )
                        }),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .when(!ended, |r| {
                            r.child(div().size(px(6.)).rounded_full().bg(theme.success))
                        })
                        .child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(status),
                        ),
                ),
        )
        .child(action_row)
}

/// Modern Block Kit `alert` / `callout` block (`F-COLLAB-713`): tinted left-accent banner.
pub(super) fn alert_block(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let theme = cx.theme();
    let accent = match raw["style"]
        .as_str()
        .or_else(|| raw["severity"].as_str())
        .or_else(|| raw["variant"].as_str())
        .unwrap_or("info")
    {
        "danger" | "error" | "critical" => theme.danger,
        "warning" | "warn" => theme.warning,
        "success" | "positive" => theme.success,
        _ => theme.link,
    };
    let mut body = v_flex().flex_1().min_w_0().gap_1();
    if let Some(title) = text_of(&raw["title"]).or_else(|| raw["title"].as_str()) {
        body = body.child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(plain_label(title, cx)),
        );
    }
    if let Some(el) = text_object(&raw["text"], kcx, false, cx)
        .or_else(|| text_object(&raw["body"], kcx, false, cx))
        .or_else(|| {
            raw["message"]
                .as_str()
                .or_else(|| raw["text"].as_str())
                .map(|s| messages::mrkdwn(s, kcx, false, cx).into_any_element())
        })
    {
        body = body.child(el);
    }
    if let Some(nested) = raw["blocks"].as_array() {
        for (n, child) in nested.iter().enumerate() {
            let kind = child["type"].as_str().unwrap_or_default();
            if let Some(el) = block(kind, child, ix * 31 + n, kcx, cx) {
                body = body.child(el);
            }
        }
    }
    h_flex()
        .w_full()
        .max_w(px(640.))
        .items_stretch()
        .gap_2p5()
        .p_2p5()
        .rounded_md()
        .border_1()
        .border_color(accent.opacity(0.35))
        .bg(accent.opacity(0.08))
        .child(div().flex_none().w(px(3.)).rounded_full().bg(accent))
        .child(body)
}

/// Modern Block Kit `card` / `container` block (`F-COLLAB-714`, `F-COLLAB-716`): bordered
/// structured card with optional title, subtitle, fields, nested blocks, and actions.
pub(super) fn card_block(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let theme = cx.theme();
    let mut card = v_flex()
        .w_full()
        .max_w(px(560.))
        .gap_2()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted);
    if let Some(title) = text_of(&raw["title"]).or_else(|| raw["title"].as_str()) {
        let slack_icon: Option<AnyElement> = raw["icon_url"]
            .as_str()
            .and_then(valid_http_image_url)
            .or_else(|| {
                raw["slack_icon"]["url"]
                    .as_str()
                    .and_then(valid_http_image_url)
            })
            .map(|u| {
                div()
                    .size(px(18.))
                    .flex_none()
                    .overflow_hidden()
                    .rounded(px(4.))
                    .child(
                        crate::media::Picture::new(ImageSource::from(SharedString::from(
                            u.to_owned(),
                        )))
                        .fit(ObjectFit::Cover)
                        .radius(px(4.)),
                    )
                    .into_any_element()
            })
            .or_else(|| {
                raw["slack_icon"]
                    .as_str()
                    .or_else(|| raw["icon"].as_str())
                    .map(|name| {
                        let icon = match name {
                            "canvas" | "document" => IconName::FileText,
                            "list" | "checklist" => IconName::ListChecks,
                            "workflow" | "lightning" => IconName::Zap,
                            "calendar" => IconName::Calendar,
                            "warning" | "alert" => IconName::TriangleAlert,
                            _ => IconName::Sparkles,
                        };
                        Icon::new(icon)
                            .size(px(15.))
                            .text_color(theme.link)
                            .into_any_element()
                    })
            });
        let title_el: AnyElement = match raw["title_url"].as_str().or_else(|| raw["url"].as_str()) {
            Some(href) => routed_link(
                format!("bk-card-title-{}-{ix}", kcx.ts.as_str()),
                plain_label(title, cx),
                href.to_owned(),
                kcx,
                FontWeight::SEMIBOLD,
                cx,
            )
            .into_any_element(),
            None => div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(plain_label(title, cx))
                .into_any_element(),
        };
        card = card.child(
            h_flex()
                .items_center()
                .gap_2()
                .children(slack_icon)
                .child(title_el),
        );
    }
    if let Some(sub) = text_of(&raw["subtitle"]).or_else(|| raw["subtitle"].as_str()) {
        card = card.child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(plain_label(sub, cx)),
        );
    }
    if let Some(el) = text_object(&raw["body"], kcx, false, cx)
        .or_else(|| text_object(&raw["text"], kcx, false, cx))
    {
        card = card.child(el);
    }
    if let Some(fields) = raw["fields"].as_array() {
        for pair in fields.chunks(2) {
            card = card.child(
                h_flex()
                    .items_start()
                    .gap_4()
                    .children(pair.iter().map(|field| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .children(text_object(field, kcx, false, cx))
                    })),
            );
        }
    }
    for key in ["blocks", "elements"] {
        if let Some(children) = raw[key].as_array() {
            for (n, child) in children.iter().enumerate() {
                let kind = child["type"].as_str().unwrap_or_default();
                if let Some(el) = block(kind, child, ix * 37 + n, kcx, cx) {
                    card = card.child(el);
                }
            }
        }
    }
    if let Some(actions) = raw["actions"].as_array() {
        card = card.child(h_flex().flex_wrap().items_center().gap_2().children(
            actions.iter().enumerate().map(|(n, element)| {
                let key = control_key(kcx.ts, raw, ix, element, n);
                block_element(element, raw, key, kcx, cx)
            }),
        ));
    }
    card
}

/// Modern Block Kit `context_actions` block (`F-COLLAB-717`): compact strip of inline
/// feedback buttons (`positive_button` / `negative_button`), icon buttons, or action elements.
pub(super) fn context_actions_block(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let mut row = h_flex().flex_wrap().items_center().gap_1p5();
    if let Some(elements) = raw["elements"].as_array() {
        for (n, element) in elements.iter().enumerate() {
            match element["type"].as_str().unwrap_or_default() {
                "feedback_buttons" => {
                    for (sub_ix, field) in ["positive_button", "negative_button"].iter().enumerate()
                    {
                        if let Some(btn) = element.get(*field).filter(|v| v.is_object()) {
                            let mut synthetic = btn.clone();
                            synthetic["type"] = "button".into();
                            if synthetic["action_id"].is_null() {
                                synthetic["action_id"] = element["action_id"].clone();
                            }
                            let key = format!(
                                "{}-fb{sub_ix}",
                                control_key(kcx.ts, raw, ix, &synthetic, n)
                            );
                            row = row.child(block_element(&synthetic, raw, key, kcx, cx));
                        }
                    }
                }
                "icon_button" => {
                    let key = control_key(kcx.ts, raw, ix, element, n);
                    row = row.child(block_element(element, raw, key, kcx, cx));
                }
                _ => {
                    let key = control_key(kcx.ts, raw, ix, element, n);
                    row = row.child(block_element(element, raw, key, kcx, cx));
                }
            }
        }
    }
    row
}

/// Modern Block Kit `task_card` block (`F-COLLAB-732`): structured status card for agent and
/// workflow steps with status badge, title, optional details/output, sources, and actions.
pub(super) fn task_card_block(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let theme = cx.theme();
    let status = raw["status"].as_str().unwrap_or("pending");
    let (status_icon, status_label, status_color) = match status {
        "complete" | "completed" | "done" | "success" => {
            (IconName::Check, "Complete", theme.success)
        }
        "in_progress" | "running" => (IconName::Clock, "In progress", theme.link),
        "error" | "failed" => (IconName::X, "Error", theme.danger),
        _ => (IconName::CircleDot, "Pending", theme.muted_foreground),
    };
    let title = text_of(&raw["title"])
        .or_else(|| raw["title"].as_str())
        .unwrap_or("Task");

    let mut card = v_flex()
        .w_full()
        .max_w(px(580.))
        .gap_1p5()
        .p_2p5()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted)
        .child(
            h_flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_none()
                                .size(px(20.))
                                .rounded_full()
                                .bg(status_color.opacity(0.16))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(status_icon)
                                        .size(px(12.))
                                        .text_color(status_color),
                                ),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(plain_label(title, cx)),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .px_1p5()
                        .py(px(1.))
                        .rounded_sm()
                        .bg(status_color.opacity(0.14))
                        .text_xs()
                        .text_color(status_color)
                        .child(status_label),
                ),
        );

    for key in ["details", "output"] {
        let field = &raw[key];
        if field.is_null() {
            continue;
        }
        if field["type"].as_str() == Some("rich_text")
            && let Some(parsed) = parse_cached_rich_text_block(field)
        {
            card = card.child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .pl(px(28.))
                    .children(messages::render_block(&parsed, 0, kcx, false, cx)),
            );
            continue;
        }
        if let Some(el) = text_object(field, kcx, false, cx).or_else(|| {
            field
                .as_str()
                .map(|s| messages::mrkdwn(s, kcx, false, cx).into_any_element())
        }) {
            card = card.child(div().pl(px(28.)).child(el));
        }
    }

    if let Some(sources) = raw["sources"].as_array().filter(|s| !s.is_empty()) {
        let mut src_row = h_flex().flex_wrap().items_center().gap_2().pl(px(28.));
        for (n, src) in sources.iter().enumerate() {
            if let Some(url) = src["url"].as_str() {
                let label = src["text"]
                    .as_str()
                    .or_else(|| text_of(&src["text"]))
                    .unwrap_or(url);
                src_row = src_row.child(routed_link(
                    format!("bk-task-src-{}-{ix}-{n}", kcx.ts.as_str()),
                    plain_label(label, cx),
                    url.to_owned(),
                    kcx,
                    FontWeight::NORMAL,
                    cx,
                ));
            }
        }
        card = card.child(src_row);
    }

    if let Some(actions) = raw["actions"].as_array().filter(|a| !a.is_empty()) {
        card = card.child(
            h_flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .pl(px(28.))
                .children(actions.iter().enumerate().map(|(n, element)| {
                    let key = control_key(kcx.ts, raw, ix, element, n);
                    block_element(element, raw, key, kcx, cx)
                })),
        );
    }

    card
}

/// Modern Block Kit `plan` block (`F-COLLAB-728`): titled group of `task_card` steps with
/// completion progress summary.
pub(super) fn plan_block(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let theme = cx.theme();
    let title = text_of(&raw["title"])
        .or_else(|| raw["title"].as_str())
        .unwrap_or("Plan");
    let tasks = raw["tasks"]
        .as_array()
        .or_else(|| raw["blocks"].as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let completed = tasks
        .iter()
        .filter(|t| {
            matches!(
                t["status"].as_str().unwrap_or_default(),
                "complete" | "completed" | "done" | "success"
            )
        })
        .count();

    let mut container = v_flex()
        .w_full()
        .max_w(px(600.))
        .gap_2()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .child(
            h_flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::ListChecks)
                                .size(px(15.))
                                .text_color(theme.link),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(plain_label(title, cx)),
                        ),
                )
                .when(!tasks.is_empty(), |hdr| {
                    hdr.child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{completed} of {} complete", tasks.len())),
                    )
                }),
        );
    for (n, task) in tasks.iter().enumerate() {
        container = container.child(task_card_block(task, ix * 43 + n, kcx, cx));
    }
    container
}

/// Modern Block Kit `carousel` block (`F-COLLAB-715`): horizontal scrollable strip of cards.
pub(super) fn carousel_block(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let items = raw["elements"]
        .as_array()
        .or_else(|| raw["cards"].as_array())
        .or_else(|| raw["blocks"].as_array());
    let mut strip = h_flex().gap_3().items_stretch();
    if let Some(items) = items {
        for (n, item) in items.iter().enumerate() {
            let kind = item["type"].as_str().unwrap_or("card");
            if let Some(el) = block(kind, item, ix * 41 + n, kcx, cx) {
                strip = strip.child(div().w(px(280.)).flex_none().child(el));
            }
        }
    }
    div().w_full().min_w_0().child(
        div()
            .id(SharedString::from(format!(
                "bk-carousel-{}-{ix}",
                kcx.ts.as_str()
            )))
            .w_full()
            .overflow_x_scroll()
            .pb_1()
            .child(strip),
    )
}

/// Slack's Block Kit `file` block/element (`F-COLLAB-750`): compact card for an embedded remote file.
pub(super) fn file_block(raw: &Json, cx: &App) -> Div {
    let theme = cx.theme();
    let label = raw["title"]
        .as_str()
        .or_else(|| text_of(&raw["title"]))
        .or_else(|| raw["name"].as_str())
        .or_else(|| raw["external_id"].as_str())
        .or_else(|| raw["file_id"].as_str())
        .unwrap_or("Attached file");
    let kind = raw["filetype"]
        .as_str()
        .or_else(|| raw["mimetype"].as_str())
        .map(str::to_uppercase);
    h_flex()
        .items_center()
        .gap_2()
        .px_2p5()
        .py_1p5()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted)
        .text_xs()
        .text_color(theme.foreground)
        .child(
            Icon::new(IconName::File)
                .size(px(14.))
                .text_color(theme.muted_foreground),
        )
        .child(plain_label(label, cx))
        .when_some(kind, |row, k| {
            row.child(
                div()
                    .text_color(theme.muted_foreground)
                    .child(format!("· {k}")),
            )
        })
}

/// Block Kit `data_visualization` / `chart` block (`F-COLLAB-720`): compact horizontal bar chart
/// & summary table for bot/app numeric series (`data`, `points`, or `series`).
pub(super) fn data_visualization_block(raw: &Json, cx: &App) -> Div {
    let theme = cx.theme();
    let title = text_of(&raw["title"])
        .or_else(|| raw["title"].as_str())
        .unwrap_or("Chart");
    let subtitle = text_of(&raw["subtitle"]).or_else(|| raw["subtitle"].as_str());
    let mut rows: Vec<(String, f64)> = Vec::new();
    let source = raw["data"]
        .as_array()
        .or_else(|| raw["points"].as_array())
        .or_else(|| {
            raw["series"]
                .as_array()
                .and_then(|s| s.first())
                .and_then(|first| {
                    first["data"]
                        .as_array()
                        .or_else(|| first["points"].as_array())
                })
        });
    if let Some(items) = source {
        for (idx, item) in items.iter().take(12).enumerate() {
            let label = item["label"]
                .as_str()
                .or_else(|| item["name"].as_str())
                .or_else(|| item["x"].as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Item {}", idx + 1));
            let val = item["value"]
                .as_f64()
                .or_else(|| item["y"].as_f64())
                .or_else(|| item.as_f64())
                .unwrap_or(0.0);
            rows.push((label, val));
        }
    }
    let max_val = rows.iter().map(|(_, v)| v.abs()).fold(1.0f64, f64::max);

    let mut card = v_flex()
        .debug_selector(|| format!("bk-dataviz-{title}"))
        .w_full()
        .max_w(px(520.))
        .gap_2()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted)
        .child(
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    Icon::new(IconName::Activity)
                        .size(px(14.))
                        .text_color(theme.link),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(plain_label(title, cx)),
                ),
        )
        .when_some(subtitle, |col, sub| {
            col.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(plain_label(sub, cx)),
            )
        });
    if rows.is_empty() {
        card = card.child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("No data points provided."),
        );
    } else {
        for (label, val) in rows {
            let pct = ((val.abs() / max_val) * 180.0).clamp(6.0, 180.0) as f32;
            let formatted = if (val.fract()).abs() < 1e-6 {
                format!("{}", val as i64)
            } else {
                format!("{val:.2}")
            };
            card = card.child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .child(
                        div()
                            .w(px(110.))
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(plain_label(&label, cx)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .h(px(10.))
                            .rounded_full()
                            .bg(theme.secondary)
                            .overflow_hidden()
                            .child(div().h_full().w(px(pct)).rounded_full().bg(theme.primary)),
                    )
                    .child(
                        div()
                            .w(px(54.))
                            .text_right()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(formatted),
                    ),
            );
        }
    }
    card
}

/// Block Kit `layout` / `columns` block (`F-COLLAB-726`): renders multi-column child blocks side by side.
pub(super) fn layout_block(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let columns = raw["columns"]
        .as_array()
        .or_else(|| raw["elements"].as_array())
        .or_else(|| raw["blocks"].as_array());
    let mut row = h_flex().w_full().min_w_0().items_start().gap_3();
    if let Some(cols) = columns {
        for (c_ix, col) in cols.iter().enumerate() {
            if let Some(nested) = col["blocks"]
                .as_array()
                .or_else(|| col["elements"].as_array())
            {
                let mut col_box = v_flex().flex_1().min_w_0().gap_1p5();
                for (b_ix, child) in nested.iter().enumerate() {
                    let kind = child["type"].as_str().unwrap_or_default();
                    if let Some(el) = block(kind, child, ix * 53 + c_ix * 11 + b_ix, kcx, cx) {
                        col_box = col_box.child(el);
                    }
                }
                row = row.child(col_box);
            } else {
                let kind = col["type"].as_str().unwrap_or("section");
                if let Some(el) = block(kind, col, ix * 53 + c_ix, kcx, cx) {
                    row = row.child(div().flex_1().min_w_0().child(el));
                }
            }
        }
    }
    row
}

/// Block Kit `canvas` / `canvas_unfurl` element (`F-COLLAB-737`, `F-COLLAB-738`).
pub(super) fn canvas_element(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let theme = cx.theme();
    let title = text_of(&raw["title"])
        .or_else(|| raw["title"].as_str())
        .or_else(|| raw["canvas_title"].as_str())
        .unwrap_or("Canvas");
    let preview = text_of(&raw["preview"])
        .or_else(|| raw["preview"].as_str())
        .or_else(|| raw["excerpt"].as_str())
        .or_else(|| text_of(&raw["text"]));
    let url = raw["url"]
        .as_str()
        .or_else(|| raw["permalink"].as_str())
        .map(str::to_owned);
    let title_el: AnyElement = match url {
        Some(href) => routed_link(
            format!("bk-canvas-{}-{ix}", kcx.ts.as_str()),
            plain_label(title, cx),
            href,
            kcx,
            FontWeight::SEMIBOLD,
            cx,
        )
        .into_any_element(),
        None => div()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.foreground)
            .child(plain_label(title, cx))
            .into_any_element(),
    };
    v_flex()
        .w_full()
        .max_w(px(480.))
        .gap_1()
        .p_2p5()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted)
        .child(
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    Icon::new(IconName::FileText)
                        .size(px(14.))
                        .text_color(theme.link),
                )
                .child(title_el)
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Canvas"),
                ),
        )
        .when_some(preview, |col, p| {
            col.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(plain_label(p, cx)),
            )
        })
}

/// Block Kit `list_record` element (`F-COLLAB-755`): structured Slack List item card.
pub(super) fn list_record_element(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let theme = cx.theme();
    let title = text_of(&raw["title"])
        .or_else(|| raw["title"].as_str())
        .or_else(|| raw["record_title"].as_str())
        .or_else(|| raw["name"].as_str())
        .unwrap_or("List item");
    let list_name = raw["list_title"]
        .as_str()
        .or_else(|| raw["list_name"].as_str());
    let status = raw["status"].as_str();
    let url = raw["url"]
        .as_str()
        .or_else(|| raw["permalink"].as_str())
        .map(str::to_owned);
    let title_el: AnyElement = match url {
        Some(href) => routed_link(
            format!("bk-listrec-{}-{ix}", kcx.ts.as_str()),
            plain_label(title, cx),
            href,
            kcx,
            FontWeight::SEMIBOLD,
            cx,
        )
        .into_any_element(),
        None => div()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.foreground)
            .child(plain_label(title, cx))
            .into_any_element(),
    };
    h_flex()
        .w_full()
        .max_w(px(480.))
        .items_center()
        .justify_between()
        .gap_2()
        .p_2p5()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted)
        .child(
            h_flex()
                .min_w_0()
                .items_center()
                .gap_2()
                .child(
                    Icon::new(IconName::ListChecks)
                        .size(px(14.))
                        .text_color(theme.link),
                )
                .child(
                    v_flex()
                        .min_w_0()
                        .child(title_el)
                        .when_some(list_name, |col, ln| {
                            col.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(plain_label(ln, cx)),
                            )
                        }),
                ),
        )
        .when_some(status, |row, st| {
            row.child(
                div()
                    .flex_none()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(theme.secondary)
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(plain_label(st, cx)),
            )
        })
}

/// Parse `#RGB` or `#RRGGBB` hex string into GPUI `Hsla` for Block Kit `color` elements (`F-COLLAB-743`).
pub(super) fn parse_hex_color(raw: &str) -> Option<Hsla> {
    let hex = raw.trim().trim_start_matches('#');
    if hex.len() == 3 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut expanded = [0u8; 6];
        for (i, b) in hex.bytes().enumerate() {
            expanded[i * 2] = b;
            expanded[i * 2 + 1] = b;
        }
        return std::str::from_utf8(&expanded)
            .ok()
            .and_then(crate::messages::hex_color);
    }
    crate::messages::hex_color(hex)
}

/// Block Kit `color` element (`F-COLLAB-743`): inline swatch pill with parsed color dot + hex label.
pub(super) fn color_element(raw: &Json, cx: &App) -> Div {
    let theme = cx.theme();
    let hex = raw["value"]
        .as_str()
        .or_else(|| raw["color"].as_str())
        .unwrap_or("#888888");
    let swatch = parse_hex_color(hex).unwrap_or(theme.primary);
    h_flex()
        .items_center()
        .gap_1p5()
        .px_2()
        .py_0p5()
        .rounded_full()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .child(
            div()
                .size(px(10.))
                .rounded_full()
                .bg(swatch)
                .border_1()
                .border_color(theme.foreground.opacity(0.2)),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.foreground)
                .child(hex.to_owned()),
        )
}

/// Block Kit `work_object` mention link (`F-COLLAB-772`).
pub(super) fn work_object_element(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let label = raw["title"]
        .as_str()
        .or_else(|| text_of(&raw["title"]))
        .or_else(|| raw["entity_type"].as_str())
        .unwrap_or("Work object");
    let url = raw["url"]
        .as_str()
        .or_else(|| raw["external_ref"]["url"].as_str());
    let inner: AnyElement = match url {
        Some(href) => routed_link(
            format!("bk-wo-{}-{ix}", kcx.ts.as_str()),
            plain_label(label, cx),
            href.to_owned(),
            kcx,
            FontWeight::MEDIUM,
            cx,
        )
        .into_any_element(),
        None => div()
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .child(plain_label(label, cx))
            .into_any_element(),
    };
    h_flex()
        .items_center()
        .gap_1()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .child(
            Icon::new(IconName::Briefcase)
                .size(px(12.))
                .text_color(theme.link),
        )
        .child(inner)
        .into_any_element()
}

/// Block Kit `workflow` mention link (`F-COLLAB-409`, `F-COLLAB-432`, `F-COLLAB-773`):
/// shows workflow title link plus compact details & copy-URL triggers when a trigger URL/ID is present.
pub(super) fn workflow_link_element(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let label = raw["title"]
        .as_str()
        .or_else(|| text_of(&raw["title"]))
        .or_else(|| raw["name"].as_str())
        .unwrap_or("Workflow");
    let url = raw["trigger"]["url"]
        .as_str()
        .or_else(|| raw["url"].as_str())
        .map(str::to_owned);
    let trigger_id = raw["trigger"]["id"]
        .as_str()
        .or_else(|| raw["trigger_id"].as_str())
        .map(str::to_owned)
        .or_else(|| {
            url.as_deref()
                .and_then(slackless_core::api::extract_workflow_trigger_id)
        });
    let inner: AnyElement = match url.as_deref() {
        Some(href) => routed_link(
            format!("bk-wf-{}-{ix}", kcx.ts.as_str()),
            plain_label(label, cx),
            href.to_owned(),
            kcx,
            FontWeight::MEDIUM,
            cx,
        )
        .into_any_element(),
        None => div()
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .child(plain_label(label, cx))
            .into_any_element(),
    };
    let on_details = kcx.on_workflow_details.clone();
    let details_req = (trigger_id.is_some() || url.is_some()).then(|| WorkflowDetailsRequest {
        trigger_id,
        url: url.clone(),
        title: plain_label(label, cx),
    });
    h_flex()
        .items_center()
        .gap_1()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .child(
            Icon::new(IconName::Zap)
                .size(px(12.))
                .text_color(theme.link),
        )
        .child(inner)
        .when_some(on_details.zip(details_req), |row, (handler, req)| {
            row.child(
                Button::new(SharedString::from(format!(
                    "bk-wf-info-{}-{ix}",
                    kcx.ts.as_str()
                )))
                .debug_selector(|| format!("bk-wf-info-{}-{ix}", kcx.ts.as_str()))
                .ghost()
                .with_size(Size::XSmall)
                .icon(IconName::Info)
                .tooltip("View workflow details")
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    handler(req.clone(), window, cx);
                }),
            )
        })
        .when_some(url, |row, href| {
            row.child(
                Button::new(SharedString::from(format!(
                    "bk-wf-copy-{}-{ix}",
                    kcx.ts.as_str()
                )))
                .debug_selector(|| format!("bk-wf-copy-{}-{ix}", kcx.ts.as_str()))
                .ghost()
                .with_size(Size::XSmall)
                .icon(IconName::Link)
                .tooltip("Copy workflow URL")
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    cx.write_to_clipboard(gpui_kit::gpui::ClipboardItem::new_string(href.clone()));
                    actions::notify(
                        "Workflow link copied",
                        "Copied workflow URL to clipboard.",
                        window,
                        cx,
                    );
                }),
            )
        })
        .into_any_element()
}

/// Block Kit `url_source` attribution chip (`F-COLLAB-792`).
pub(super) fn url_source_element(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let url = raw["url"].as_str().unwrap_or_default();
    let label = raw["text"]
        .as_str()
        .or_else(|| text_of(&raw["text"]))
        .or_else(|| raw["title"].as_str())
        .unwrap_or(url);
    let inner: AnyElement = if !url.is_empty() {
        routed_link(
            format!("bk-urlsrc-{}-{ix}", kcx.ts.as_str()),
            plain_label(label, cx),
            url.to_owned(),
            kcx,
            FontWeight::NORMAL,
            cx,
        )
        .into_any_element()
    } else {
        div()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(plain_label(label, cx))
            .into_any_element()
    };
    h_flex()
        .items_center()
        .gap_1()
        .px_1p5()
        .py_0p5()
        .rounded_full()
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted)
        .child(
            Icon::new(IconName::Globe)
                .size(px(11.))
                .text_color(theme.muted_foreground),
        )
        .child(inner)
        .into_any_element()
}

/// Modern Block Kit `data_table` block (`F-COLLAB-719`): structured column headers + rows
/// rendered from a pre-parsed [`ParsedDataTable`] (zero JSON hashing on scroll frames).
pub(crate) fn render_parsed_data_table_block(
    parsed: &Rc<ParsedDataTable>,
    ix: usize,
    kcx: &KitCx,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let (border, header_bg, fg, muted) = (
        theme.border,
        theme.secondary,
        theme.foreground,
        theme.muted_foreground,
    );

    let mut table = v_flex()
        .debug_selector(|| format!("bk-table-{}-{ix}", kcx.ts.as_str()))
        .w_full()
        .max_w(px(760.))
        .my_1()
        .rounded_md()
        .border_1()
        .border_color(border)
        .overflow_hidden();

    if !parsed.headers.is_empty() {
        let mut hdr = h_flex()
            .w_full()
            .bg(header_bg)
            .font_weight(FontWeight::SEMIBOLD);
        for (c_ix, label) in parsed.headers.iter().enumerate() {
            hdr = hdr.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px_2p5()
                    .py_1p5()
                    .text_xs()
                    .text_color(fg)
                    .when(c_ix > 0, |c| c.border_l_1().border_color(border))
                    .child(plain_label(label.as_ref(), cx)),
            );
        }
        table = table.child(hdr);
    }

    for (r_ix, cells) in parsed.rows.iter().enumerate() {
        let mut row_el = h_flex()
            .w_full()
            .items_start()
            .border_t_1()
            .border_color(border);
        for (c_ix, cell) in cells.iter().enumerate() {
            let cell_body: AnyElement = match cell {
                ParsedDataTableCell::TextObjectMrkdwn { text, verbatim } => {
                    messages::mrkdwn_with_verbatim(text.as_ref(), kcx, false, *verbatim, cx)
                        .into_any_element()
                }
                ParsedDataTableCell::TextObjectPlain(text) => div()
                    .child(plain_label(text.as_ref(), cx))
                    .into_any_element(),
                ParsedDataTableCell::Plain(text) => div()
                    .text_xs()
                    .text_color(fg)
                    .child(plain_label(text.as_ref(), cx))
                    .into_any_element(),
                ParsedDataTableCell::Literal(text) => div()
                    .text_xs()
                    .text_color(fg)
                    .child(text.clone())
                    .into_any_element(),
                ParsedDataTableCell::Empty => div()
                    .text_xs()
                    .text_color(muted)
                    .child("—")
                    .into_any_element(),
            };
            row_el = row_el.child(
                div()
                    .id(SharedString::from(format!(
                        "bk-dt-{}-{ix}-{r_ix}-{c_ix}",
                        kcx.ts.as_str()
                    )))
                    .flex_1()
                    .min_w_0()
                    .px_2p5()
                    .py_1p5()
                    .when(c_ix > 0, |c| c.border_l_1().border_color(border))
                    .child(cell_body),
            );
        }
        table = table.child(row_el);
    }
    table
}

/// Modern Block Kit `data_table` block (`F-COLLAB-719`): structured column headers + rows
/// (accepts row objects keyed by column `key`/`id` or positional cell arrays).
pub(super) fn data_table_block(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let parsed = parse_cached_data_table_block(raw);
    render_parsed_data_table_block(&parsed, ix, kcx, cx)
}

/// Compact colored `tag` badge element (`F-COLLAB-787`).
pub(super) fn tag_element(element: &Json, cx: &App) -> Div {
    let theme = cx.theme();
    let label = text_of(&element["text"])
        .or_else(|| element["label"].as_str())
        .or_else(|| element["text"].as_str())
        .unwrap_or("Tag");
    let color = match element["color"]
        .as_str()
        .or_else(|| element["style"].as_str())
        .unwrap_or_default()
    {
        "green" | "success" | "positive" => theme.success,
        "red" | "danger" | "error" => theme.danger,
        "yellow" | "warning" => theme.warning,
        "blue" | "primary" | "info" => theme.link,
        _ => theme.muted_foreground,
    };
    div()
        .px_2()
        .py(px(1.))
        .rounded_full()
        .bg(color.opacity(0.16))
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child(plain_label(label, cx))
}

/// Clickable `citation` pill element (`F-COLLAB-742`).
pub(super) fn citation_element(element: &Json, ix: usize, kcx: &KitCx, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let label = text_of(&element["title"])
        .or_else(|| element["label"].as_str())
        .or_else(|| element["title"].as_str())
        .or_else(|| element["url"].as_str())
        .unwrap_or("Source");
    let url = element["url"].as_str().map(str::to_owned);
    let links = kcx.links.clone();
    let mut chip = h_flex()
        .id(SharedString::from(format!(
            "bk-cite-{}-{ix}",
            kcx.ts.as_str()
        )))
        .items_center()
        .gap_1()
        .px_1p5()
        .py(px(1.))
        .rounded_sm()
        .bg(theme.link.opacity(0.12))
        .text_xs()
        .text_color(theme.link)
        .child(
            Icon::new(IconName::Link2)
                .size(px(11.))
                .text_color(theme.link),
        )
        .child(plain_label(label, cx));
    if let Some(href) = url {
        chip = chip
            .cursor_pointer()
            .hover(|c| c.underline())
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                messages::route_link(
                    links.as_ref(),
                    LinkTarget::Url(href.clone().into()),
                    window,
                    cx,
                )
            });
    }
    chip.into_any_element()
}

/// Tables with more rows than this threshold render through [`VirtualTableElement`] so scroll
/// frames only build, lay out, and paint rows intersecting the current viewport mask.
const VIRTUAL_TABLE_ROW_THRESHOLD: usize = 6;

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct VirtualTableTelemetry {
    pub(crate) measured_rows: usize,
    pub(crate) prepainted_rows: Vec<usize>,
    pub(crate) painted_rows: usize,
    pub(crate) last_bounds: Option<Bounds<Pixels>>,
    pub(crate) row_heights: Vec<Pixels>,
}

#[cfg(test)]
thread_local! {
    pub(super) static VIRTUAL_TABLE_TELEMETRY: RefCell<VirtualTableTelemetry> =
        RefCell::new(VirtualTableTelemetry::default());
}

#[cfg(test)]
pub(crate) fn reset_virtual_table_telemetry() {
    VIRTUAL_TABLE_TELEMETRY.with(|t| {
        *t.borrow_mut() = VirtualTableTelemetry::default();
    });
}

#[cfg(test)]
pub(crate) fn virtual_table_telemetry_snapshot() -> VirtualTableTelemetry {
    VIRTUAL_TABLE_TELEMETRY.with(|t| t.borrow().clone())
}

fn render_table_row(
    parsed: &ParsedTable,
    r_ix: usize,
    ix: usize,
    kcx: &KitCx,
    border: Hsla,
    header_bg: Hsla,
    cx: &App,
) -> Div {
    let is_header = r_ix == 0;
    let mut row_el = h_flex()
        .w_full()
        .items_stretch()
        .when(is_header, |r| {
            r.bg(header_bg).font_weight(FontWeight::SEMIBOLD)
        })
        .when(r_ix > 0, |r| r.border_t_1().border_color(border));
    let Some(cells) = parsed.rows.get(r_ix) else {
        return row_el;
    };
    for (c_ix, cell) in cells.iter().enumerate() {
        let align = parsed
            .alignments
            .get(c_ix)
            .copied()
            .unwrap_or(TableAlign::Left);
        let content: AnyElement = match cell {
            ParsedTableCell::RichText(block) => {
                let cell_ts = Ts::new(format!("{}-t{ix}r{r_ix}c{c_ix}", kcx.ts.as_str()));
                let nested = kcx.nested(kcx.fixtures, kcx.kit, &cell_ts);
                v_flex()
                    .min_w_0()
                    .children(messages::render_block(block, 0, &nested, false, cx))
                    .into_any_element()
            }
            ParsedTableCell::Plain(text) => div()
                .child(plain_label(text.as_ref(), cx))
                .into_any_element(),
        };
        row_el = row_el.child(
            div()
                .flex_1()
                .min_w_0()
                .px_2p5()
                .py_1p5()
                .when(c_ix > 0, |c| c.border_l_1().border_color(border))
                .when(align == TableAlign::Right, |c| c.flex().justify_end())
                .when(align == TableAlign::Center, |c| c.flex().justify_center())
                .child(content),
        );
    }
    row_el
}

const VIRTUAL_TABLE_HEIGHT_CACHE_CAP: usize = 128;

type VirtualTableCacheKey = (usize, Ts, usize);

struct VirtualTableEnv {
    rem_size: Pixels,
    scale_factor: f32,
    emoji_text_mode: bool,
    clock_24h: bool,
    tz_gen: u64,
    font_family: SharedString,
    mono_font_family: SharedString,
}

impl VirtualTableEnv {
    fn capture(window: &Window, cx: &App) -> Self {
        let prefs = crate::preferences::display_prefs(cx);
        let theme = cx.theme();
        Self {
            rem_size: window.rem_size(),
            scale_factor: window.scale_factor(),
            emoji_text_mode: prefs.emoji_text_mode,
            clock_24h: prefs.clock_24h,
            tz_gen: messages::timezone_generation(),
            font_family: theme.font_family.clone(),
            mono_font_family: theme.mono_font_family.clone(),
        }
    }
}

#[derive(Clone)]
struct VirtualTableState {
    parsed: Rc<ParsedTable>,
    fixtures: Arc<Fixtures>,
    measured_width: Pixels,
    rem_size: Pixels,
    scale_factor: f32,
    emoji_text_mode: bool,
    clock_24h: bool,
    tz_gen: u64,
    font_family: SharedString,
    mono_font_family: SharedString,
    row_heights: Rc<Vec<Pixels>>,
    total_height: Pixels,
}

impl VirtualTableState {
    fn empty(parsed: Rc<ParsedTable>, fixtures: Arc<Fixtures>, env: &VirtualTableEnv) -> Self {
        Self {
            parsed,
            fixtures,
            measured_width: px(0.),
            rem_size: env.rem_size,
            scale_factor: env.scale_factor,
            emoji_text_mode: env.emoji_text_mode,
            clock_24h: env.clock_24h,
            tz_gen: env.tz_gen,
            font_family: env.font_family.clone(),
            mono_font_family: env.mono_font_family.clone(),
            row_heights: Rc::new(Vec::new()),
            total_height: px(0.),
        }
    }

    fn measured(
        parsed: Rc<ParsedTable>,
        fixtures: Arc<Fixtures>,
        measured_width: Pixels,
        env: &VirtualTableEnv,
        row_heights: Rc<Vec<Pixels>>,
        total_height: Pixels,
    ) -> Self {
        Self {
            parsed,
            fixtures,
            measured_width,
            rem_size: env.rem_size,
            scale_factor: env.scale_factor,
            emoji_text_mode: env.emoji_text_mode,
            clock_24h: env.clock_24h,
            tz_gen: env.tz_gen,
            font_family: env.font_family.clone(),
            mono_font_family: env.mono_font_family.clone(),
            row_heights,
            total_height,
        }
    }

    fn matches_content(
        &self,
        parsed: &Rc<ParsedTable>,
        fixtures: &Arc<Fixtures>,
        env: &VirtualTableEnv,
    ) -> bool {
        Rc::ptr_eq(&self.parsed, parsed)
            && self.fixtures.shares_data(fixtures)
            && self.row_heights.len() == parsed.rows.len()
            && (self.rem_size - env.rem_size).abs() <= px(0.01)
            && (self.scale_factor - env.scale_factor).abs() <= 0.001
            && self.emoji_text_mode == env.emoji_text_mode
            && self.clock_24h == env.clock_24h
            && self.tz_gen == env.tz_gen
            && self.font_family == env.font_family
            && self.mono_font_family == env.mono_font_family
    }

    fn matches_width(&self, width: Pixels) -> bool {
        (self.measured_width - width).abs() <= px(0.5)
    }
}

struct CachedVirtualTableState {
    state: VirtualTableState,
    last_used: u64,
}

#[derive(Default)]
struct VirtualTableHeightCache {
    entries: HashMap<VirtualTableCacheKey, CachedVirtualTableState>,
    tick: u64,
}

impl VirtualTableHeightCache {
    fn lookup(
        &mut self,
        key: &VirtualTableCacheKey,
        parsed: &Rc<ParsedTable>,
        fixtures: &Arc<Fixtures>,
        env: &VirtualTableEnv,
    ) -> Result<VirtualTableState, Option<Pixels>> {
        let Some(entry) = self.entries.get_mut(key) else {
            return Err(None);
        };
        if !Rc::ptr_eq(&entry.state.parsed, parsed) {
            return Err(None);
        }
        if entry.state.matches_content(parsed, fixtures, env) {
            self.tick += 1;
            entry.last_used = self.tick;
            Ok(entry.state.clone())
        } else {
            let prev_width =
                (entry.state.measured_width > px(0.)).then_some(entry.state.measured_width);
            Err(prev_width)
        }
    }

    fn insert(&mut self, key: VirtualTableCacheKey, state: VirtualTableState) {
        self.tick += 1;
        let now = self.tick;
        if !self.entries.contains_key(&key) {
            super::evict_lru_map(&mut self.entries, VIRTUAL_TABLE_HEIGHT_CACHE_CAP, |e| {
                e.last_used
            });
        }
        self.entries.insert(
            key,
            CachedVirtualTableState {
                state,
                last_used: now,
            },
        );
    }
}

thread_local! {
    /// Bounded LRU cache of measured [`VirtualTableState`] snapshots keyed by
    /// `(Rc::as_ptr(&parsed), ts, block_ix)` so tables remounted after `List` off-screen
    /// eviction resume in O(1) at their last measured width without a 1-frame height jump.
    static VIRTUAL_TABLE_HEIGHT_CACHE: RefCell<VirtualTableHeightCache> =
        RefCell::new(VirtualTableHeightCache::default());
}

#[cfg(test)]
pub(crate) fn clear_virtual_table_height_cache() {
    VIRTUAL_TABLE_HEIGHT_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.entries.clear();
        cache.tick = 0;
    });
}

/// Row-virtualized GPUI element for large Block Kit `table` blocks (`rows.len() > 6`): caches
/// per-row heights in element state (and a bounded LRU across `List` evictions) so steady-state
/// `request_layout` is O(1) and `prepaint`/`paint` only build and lay out the rows intersecting
/// the viewport mask (or all rows while text selection is active).
struct VirtualTableElement {
    id: ElementId,
    parsed: Rc<ParsedTable>,
    kit: OwnedKitCx,
    ix: usize,
    table_order_base: u64,
    border: Hsla,
    header_bg: Hsla,
}

impl VirtualTableElement {
    fn cache_key(&self) -> VirtualTableCacheKey {
        (
            Rc::as_ptr(&self.parsed) as usize,
            self.kit.ts.clone(),
            self.ix,
        )
    }

    fn render_row(&self, r_ix: usize, cx: &App) -> AnyElement {
        let rich_before = self.parsed.row_rich_prefix.get(r_ix).copied().unwrap_or(0);
        let row_order_base = self.table_order_base + rich_before * THEME_ORDER_STRIDE;
        let kcx = self.kit.as_kit_cx(row_order_base);
        render_table_row(
            &self.parsed,
            r_ix,
            self.ix,
            &kcx,
            self.border,
            self.header_bg,
            cx,
        )
        .id(r_ix)
        .into_any_element()
    }

    fn measure_all_rows(
        &self,
        width: Pixels,
        window: &mut Window,
        cx: &mut App,
    ) -> (Vec<Pixels>, Pixels) {
        let row_count = self.parsed.rows.len();
        let mut row_heights = Vec::with_capacity(row_count);
        let mut total_height = px(0.);
        let available = size(AvailableSpace::Definite(width), AvailableSpace::MinContent);
        for r_ix in 0..row_count {
            #[cfg(test)]
            VIRTUAL_TABLE_TELEMETRY.with(|t| t.borrow_mut().measured_rows += 1);
            let mut row_el = self.render_row(r_ix, cx);
            let h = row_el.layout_as_root(available, window, cx).height;
            row_heights.push(h);
            total_height += h;
        }
        (row_heights, total_height)
    }
}

impl Element for VirtualTableElement {
    type RequestLayoutState = ();
    type PrepaintState = Vec<AnyElement>;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let global_id = global_id.expect("VirtualTableElement must have a stable element id");
        let env = VirtualTableEnv::capture(window, cx);

        let cached: Result<Pixels, Option<Pixels>> =
            window.with_element_state(global_id, |state: Option<VirtualTableState>, _window| {
                if let Some(state) = state {
                    if state.matches_content(&self.parsed, &self.kit.fixtures, &env) {
                        let total = state.total_height;
                        (Ok(total), state)
                    } else {
                        let prev_width =
                            (state.measured_width > px(0.)).then_some(state.measured_width);
                        (Err(prev_width), state)
                    }
                } else {
                    let key = self.cache_key();
                    let lru = VIRTUAL_TABLE_HEIGHT_CACHE.with(|cache| {
                        cache
                            .borrow_mut()
                            .lookup(&key, &self.parsed, &self.kit.fixtures, &env)
                    });
                    match lru {
                        Ok(state) => {
                            let total = state.total_height;
                            (Ok(total), state)
                        }
                        Err(prev_width) => (
                            Err(prev_width),
                            VirtualTableState::empty(
                                Rc::clone(&self.parsed),
                                Arc::clone(&self.kit.fixtures),
                                &env,
                            ),
                        ),
                    }
                }
            });

        let total_height = match cached {
            Ok(total) => total,
            Err(prev_width) => {
                // Initial estimate matches outer `max_w(px(760.))` minus `border_1()` (2px)
                // clamped to the viewport width; `prepaint` reconciles immediately if actual
                // bounds differ (e.g. narrow thread panel or window resize).
                let width = prev_width.unwrap_or_else(|| {
                    (window.viewport_size().width - px(2.)).clamp(px(160.), px(758.))
                });
                let (row_heights, total_height) = self.measure_all_rows(width, window, cx);
                let new_state = VirtualTableState::measured(
                    Rc::clone(&self.parsed),
                    Arc::clone(&self.kit.fixtures),
                    width,
                    &env,
                    Rc::new(row_heights),
                    total_height,
                );
                let key = self.cache_key();
                VIRTUAL_TABLE_HEIGHT_CACHE.with(|cache| {
                    cache.borrow_mut().insert(key, new_state.clone());
                });
                window.with_element_state(global_id, |_: Option<VirtualTableState>, _window| {
                    ((), new_state)
                });
                total_height
            }
        };

        let style = Style {
            size: size(relative(1.).into(), total_height.into()),
            ..Default::default()
        };
        (
            window.request_layout(style, std::iter::empty::<LayoutId>(), cx),
            (),
        )
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        #[cfg(test)]
        VIRTUAL_TABLE_TELEMETRY.with(|t| t.borrow_mut().last_bounds = Some(bounds));

        if bounds.size.width <= px(0.) {
            return Vec::new();
        }
        let global_id = global_id.expect("VirtualTableElement must have a stable element id");
        let env = VirtualTableEnv::capture(window, cx);

        let mask = window.content_mask().bounds;
        let selection_active = gpui_kit::base::TextSelection::has_selection(window, cx);
        let table_visible = bounds.intersects(&mask);

        let cached_heights: Option<Rc<Vec<Pixels>>> =
            window.with_element_state(global_id, |state: Option<VirtualTableState>, _window| {
                if let Some(state) = state {
                    let hit = state.matches_content(&self.parsed, &self.kit.fixtures, &env)
                        && state.matches_width(bounds.size.width);
                    let heights = hit.then(|| Rc::clone(&state.row_heights));
                    (heights, state)
                } else {
                    (
                        None,
                        VirtualTableState::empty(
                            Rc::clone(&self.parsed),
                            Arc::clone(&self.kit.fixtures),
                            &env,
                        ),
                    )
                }
            });

        let available = size(
            AvailableSpace::Definite(bounds.size.width),
            AvailableSpace::MinContent,
        );

        let Some(row_heights) = cached_heights else {
            let row_count = self.parsed.rows.len();
            let mut row_heights = Vec::with_capacity(row_count);
            let mut total_height = px(0.);
            let mut painted_rows = Vec::new();
            let mut y = bounds.origin.y;
            for r_ix in 0..row_count {
                #[cfg(test)]
                VIRTUAL_TABLE_TELEMETRY.with(|t| t.borrow_mut().measured_rows += 1);
                let mut row_el = self.render_row(r_ix, cx);
                let h = row_el.layout_as_root(available, window, cx).height;
                row_heights.push(h);
                total_height += h;
                if (table_visible || selection_active)
                    && (selection_active || (y + h >= mask.top() && y <= mask.bottom()))
                {
                    #[cfg(test)]
                    VIRTUAL_TABLE_TELEMETRY.with(|t| t.borrow_mut().prepainted_rows.push(r_ix));
                    row_el.prepaint_at(point(bounds.origin.x, y), window, cx);
                    painted_rows.push(row_el);
                }
                y += h;
            }
            #[cfg(test)]
            VIRTUAL_TABLE_TELEMETRY.with(|t| t.borrow_mut().row_heights = row_heights.clone());
            let new_state = VirtualTableState::measured(
                Rc::clone(&self.parsed),
                Arc::clone(&self.kit.fixtures),
                bounds.size.width,
                &env,
                Rc::new(row_heights),
                total_height,
            );
            let key = self.cache_key();
            VIRTUAL_TABLE_HEIGHT_CACHE.with(|cache| {
                cache.borrow_mut().insert(key, new_state.clone());
            });
            window.with_element_state(global_id, |_: Option<VirtualTableState>, _window| {
                ((), new_state)
            });
            if (total_height - bounds.size.height).abs() > px(0.5) {
                window.refresh();
            }
            return painted_rows;
        };

        #[cfg(test)]
        VIRTUAL_TABLE_TELEMETRY.with(|t| t.borrow_mut().row_heights = row_heights.as_ref().clone());

        if !table_visible && !selection_active {
            return Vec::new();
        }

        let mut painted_rows = Vec::new();
        let mut y = bounds.origin.y;
        for (r_ix, &h) in row_heights.iter().enumerate() {
            if selection_active || (y + h >= mask.top() && y <= mask.bottom()) {
                #[cfg(test)]
                VIRTUAL_TABLE_TELEMETRY.with(|t| t.borrow_mut().prepainted_rows.push(r_ix));
                let mut row_el = self.render_row(r_ix, cx);
                row_el.layout_as_root(available, window, cx);
                row_el.prepaint_at(point(bounds.origin.x, y), window, cx);
                painted_rows.push(row_el);
            }
            y += h;
        }
        painted_rows
    }

    fn paint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        #[cfg(test)]
        VIRTUAL_TABLE_TELEMETRY.with(|t| t.borrow_mut().painted_rows += prepaint.len());
        for row_el in prepaint.iter_mut() {
            row_el.paint(window, cx);
        }
    }
}

/// Slack's Block Kit `table` block rendered from a pre-parsed [`ParsedTable`]: first row tinted
/// as a header, column alignment from `column_settings`, each cell either `raw_text` or nested
/// `rich_text`. Large tables (`> VIRTUAL_TABLE_ROW_THRESHOLD` rows) virtualize their rows through
/// [`VirtualTableElement`].
pub(crate) fn render_parsed_table_block(
    parsed: &Rc<ParsedTable>,
    ix: usize,
    kcx: &KitCx,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let (border, header_bg, fg) = (theme.border, theme.secondary, theme.foreground);
    let mut table = v_flex()
        .debug_selector(|| format!("bk-table-{}-{ix}", kcx.ts.as_str()))
        .w_full()
        .max_w(px(760.))
        .my_1()
        .rounded_md()
        .border_1()
        .border_color(border)
        .overflow_hidden()
        .text_xs()
        .text_color(fg);
    if parsed.rows.len() <= VIRTUAL_TABLE_ROW_THRESHOLD {
        for r_ix in 0..parsed.rows.len() {
            table = table.child(render_table_row(
                parsed, r_ix, ix, kcx, border, header_bg, cx,
            ));
        }
        return table;
    }
    let total_rich_cells = parsed.row_rich_prefix.last().copied().unwrap_or(0);
    let table_order_base = kcx.reserve_order_slots(total_rich_cells);
    table.child(VirtualTableElement {
        id: ElementId::Name(SharedString::from(format!(
            "bk-vtable-{}-{ix}",
            kcx.ts.as_str()
        ))),
        parsed: Rc::clone(parsed),
        kit: kcx.snapshot_owned(),
        ix,
        table_order_base,
        border,
        header_bg,
    })
}

pub(super) fn table_block(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let parsed = parse_cached_table_block(raw);
    render_parsed_table_block(&parsed, ix, kcx, cx)
}

pub(super) fn section(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let mut text = v_flex().flex_1().min_w_0().gap_2();
    if let Some(body) = text_object(&raw["text"], kcx, false, cx) {
        text = text.child(body);
    }
    if let Some(fields) = raw["fields"].as_array() {
        // Slack lays fields out in two columns.
        for pair in fields.chunks(2) {
            text = text.child(
                h_flex()
                    .items_start()
                    .gap_4()
                    .children(pair.iter().map(|field| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .children(text_object(field, kcx, false, cx))
                    })),
            );
        }
    }
    let accessory = raw.get("accessory").map(|element| {
        let key = control_key(kcx.ts, raw, ix, element, 0);
        let rendered = if element["type"].as_str() == Some("image") {
            image_element(element, kcx, 72., cx)
        } else {
            block_element(element, raw, key, kcx, cx)
        };
        div().flex_none().child(rendered)
    });
    h_flex()
        .w_full()
        .min_w_0()
        .items_start()
        .gap_3()
        .child(text)
        .children(accessory)
}

pub(super) fn input_block(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let theme = cx.theme();
    let (muted, danger) = (theme.muted_foreground, theme.danger);
    let element = &raw["element"];
    let key = control_key(kcx.ts, raw, ix, element, 0);
    let block_id = raw["block_id"]
        .as_str()
        .map_or_else(|| ix.to_string(), str::to_owned);
    let inline_error = kcx
        .kit
        .and_then(|kit| kit.read(cx).block_error(&block_id).map(str::to_owned));
    v_flex()
        .w_full()
        .max_w(px(520.))
        .gap_1()
        .child(
            h_flex()
                .gap_1()
                .items_baseline()
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(plain_label(text_of(&raw["label"]).unwrap_or_default(), cx)),
                )
                .when(raw["optional"].as_bool().unwrap_or(false), |label| {
                    label.child(div().text_xs().text_color(muted).child("(optional)"))
                }),
        )
        .child(block_element(element, raw, key, kcx, cx))
        .when_some(inline_error, |column, err| {
            column.child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .text_xs()
                    .text_color(danger)
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(12.))
                            .text_color(danger),
                    )
                    .child(err),
            )
        })
        .when_some(text_of(&raw["hint"]), |column, hint| {
            column.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(plain_label(hint, cx)),
            )
        })
}

/// `(label, value)` of an element's `options` and `option_groups` (preserving group headings, `F-COLLAB-762`).
pub(super) fn options(element: &Json) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = element["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|option| {
            Some((
                text_of(&option["text"])?.to_owned(),
                option["value"].as_str()?.to_owned(),
            ))
        })
        .collect();
    if let Some(groups) = element["option_groups"].as_array() {
        for group in groups {
            let group_label = text_of(&group["label"]).unwrap_or_default().trim();
            for option in group["options"].as_array().into_iter().flatten() {
                if let (Some(text), Some(value)) =
                    (text_of(&option["text"]), option["value"].as_str())
                {
                    let display = if group_label.is_empty() {
                        text.to_owned()
                    } else {
                        format!("{group_label} · {text}")
                    };
                    out.push((display, value.to_owned()));
                }
            }
        }
    }
    out
}

pub(super) fn choice(kcx: &KitCx, key: &str, cx: &App) -> Option<String> {
    kcx.kit
        .and_then(|kit| kit.read(cx).choices.get(key).cloned())
}

/// What Slack shows of a long attachment text until "Show more": its first five lines, at
/// most 700 characters, cut at a word.
pub(super) fn collapsed(text: &str) -> String {
    let lines = text
        .match_indices('\n')
        .nth(4)
        .map_or(text, |(end, _)| &text[..end]);
    let head = match lines.char_indices().nth(700) {
        Some((end, _)) => {
            let cut = &lines[..end];
            cut.rfind(char::is_whitespace)
                .map_or(cut, |word| &cut[..word])
        }
        None => lines,
    };
    format!("{}…", head.trim_end())
}

pub(super) fn set_choice(
    kit: Option<&Entity<BlockKitState>>,
    key: &str,
    value: &str,
    cx: &mut App,
) {
    if let Some(kit) = kit {
        kit.update(cx, |state, cx| {
            state.choices.insert(key.to_owned(), value.to_owned());
            if let Some(block_id) = key.split('/').nth(1) {
                state.clear_block_error(block_id);
            }
            cx.notify();
        });
    }
}

#[cfg(test)]
mod url_validation_tests {
    use super::*;
    use gpui_kit::gpui::{self, Context, Render, Resource, SharedUri};
    use serde_json::json;

    #[test]
    fn valid_http_image_url_gates_invalid_and_allows_http_images() {
        assert_eq!(
            valid_http_image_url("https://example.com/icon.png"),
            Some("https://example.com/icon.png")
        );
        assert_eq!(
            valid_http_image_url("http://example.com/favicon.ico"),
            Some("http://example.com/favicon.ico")
        );
        assert_eq!(
            valid_http_image_url("https://avatars.slack-edge.com/T1-U1-abc-72"),
            Some("https://avatars.slack-edge.com/T1-U1-abc-72")
        );
        assert_eq!(
            valid_http_image_url("  https://example.com/favicon?v=2  "),
            Some("https://example.com/favicon?v=2")
        );
        assert_eq!(
            valid_http_image_url("HTTPS://example.com/a.png"),
            Some("HTTPS://example.com/a.png")
        );

        for invalid in [
            "",
            "   ",
            "javascript:alert(1)",
            "data:image/png;base64,iVBORw0KGgo=",
            "/icons/bot.png",
            "relative.png",
            "file:///etc/passwd",
            "https://",
            "http://",
            "https:///missing-host.png",
            "https:example.com/no-slashes.png",
            "https://[bad",
            "https://host:badport/a.png",
            "https://example.com/icon with space.png",
            "https://example.com/clip.mp4",
            "https://example.com/doc.pdf",
        ] {
            assert_eq!(
                valid_http_image_url(invalid),
                None,
                "invalid URL must be rejected: {invalid:?}"
            );
        }
    }

    #[gpui::test]
    fn video_and_card_blocks_ignore_invalid_icon_and_thumb_urls(cx: &mut gpui::TestAppContext) {
        struct BlockUrlHost {
            fixtures: Arc<Fixtures>,
            cache: Entity<crate::media::BoundedImageCache>,
            blocks: Vec<Json>,
        }
        impl Render for BlockUrlHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let ts = Ts::from("1700000001.000200");
                let kcx = KitCx::new(&self.fixtures, None, &ts);
                div()
                    .size_full()
                    .image_cache(self.cache.clone())
                    .child(render_raw_blocks(&self.blocks, &kcx, cx))
            }
        }

        let cache = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
            cx.set_http_client(Arc::new(crate::media::OfflineHttp));
            let cache = crate::media::BoundedImageCache::new(
                crate::media::DEFAULT_MEDIA_IMAGE_CACHE_BYTES,
                cx,
            );
            crate::media::set_default_image_cache(cache.clone(), cx);
            cache
        });

        let invalid_blocks = vec![
            json!({
                "type": "video",
                "title": { "type": "plain_text", "text": "Bad URLs 1" },
                "provider_name": "Loom",
                "provider_icon_url": "",
                "thumbnail_url": "javascript:alert(1)"
            }),
            json!({
                "type": "video",
                "title": { "type": "plain_text", "text": "Bad URLs 2" },
                "provider_name": "Vimeo",
                "provider_icon_url": "/relative/icon.png",
                "thumbnail_url": "https://example.com/not-an-image.mp4"
            }),
            json!({
                "type": "card",
                "title": "Bad Card Icon",
                "icon_url": "   ",
                "slack_icon": { "url": "data:image/png;base64,AAAA" }
            }),
        ];

        let host_cache = cache.clone();
        let (view, vcx) = cx.add_window_view(move |_, _| BlockUrlHost {
            fixtures: Arc::new(crate::fixtures::load()),
            cache: host_cache,
            blocks: invalid_blocks,
        });
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(
                cache.read(cx).len(),
                0,
                "invalid icon/thumb URLs must not submit any image resource to cache"
            );
        });

        // Valid HTTP image URLs still load normally through the cache.
        let valid_provider = "https://example.invalid/valid-provider.png";
        let valid_thumb = "https://example.invalid/valid-thumb.png";
        let valid_card_icon = "https://example.invalid/valid-card-icon";
        vcx.update(|window, cx| {
            view.update(cx, |host, cx| {
                host.blocks = vec![
                    json!({
                        "type": "video",
                        "title": { "type": "plain_text", "text": "Valid Video" },
                        "provider_name": "Loom",
                        "provider_icon_url": valid_provider,
                        "thumbnail_url": valid_thumb
                    }),
                    json!({
                        "type": "card",
                        "title": "Valid Card",
                        "icon_url": "",
                        "slack_icon": { "url": valid_card_icon }
                    }),
                ];
                cx.notify();
            });
            let _ = window.draw(cx);
            let c = cache.read(cx);
            assert!(c.contains(&Resource::Uri(SharedUri::from(valid_provider))));
            assert!(c.contains(&Resource::Uri(SharedUri::from(valid_thumb))));
            assert!(c.contains(&Resource::Uri(SharedUri::from(valid_card_icon))));
            cache.update(cx, |c, cx| c.clear(Some(window), cx));
        });
    }
}
