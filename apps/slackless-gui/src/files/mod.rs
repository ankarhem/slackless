//! File attachments under a message body: image thumbnails rendered from in-memory bytes
//! (gpui-kit-guide section 9) or, live, loaded from Slack's thumbnail URL through the app's
//! HTTP client, and Slack-style file cards (type tile, name, type and size) for the rest.
//! Several images show as Slack's gallery ([`Gallery`]); every image preview has Slack's
//! hover Download button.

mod cards;
mod gallery;
mod media_cards;
mod meta;
mod snippet;

#[cfg(test)]
mod tests;

use gpui_kit::component::v_flex;
use gpui_kit::gpui::{App, Div, ParentElement as _, SharedString, Styled as _, div};
use slackless_core::types::{ChannelId, Message};

use crate::fixtures::Fixtures;
use crate::image_viewer::ImageClick;

use cards::{external_file_card_with_links, file_card, pdf_card};
use gallery::{Gallery, GalleryImage, fixture_thumbnail, has_thumbnail, image_attachment};
use media_cards::{audio_card, video_card};
use meta::{inline_allowed, is_audio, is_external_file, is_snippet};
use snippet::SnippetCard;

#[cfg(test)]
pub(crate) use media_cards::set_clip_transcript_expanded;
pub(crate) use media_cards::{clip_transcript_status, fetch_clip_vtt_if_needed};
pub use meta::ImageSurface;
pub(crate) use meta::{
    clip_vtt_url, download_url, file_ext, file_icon, fit, human_size, inline_clip_transcript,
    is_decodable_image_url, is_pdf, is_video, media_duration_ms, pdf_thumb_url, video_playback_url,
    video_poster_url,
};
#[allow(unused_imports)]
pub(crate) use snippet::clear_snippet_store;

/// The message's attachments, or `None` when it has no files. `on_open` makes image
/// attachments open the viewer on click (the transcript and thread panel provide it; static
/// cards do not). Two or more images and nothing else show as Slack's [`Gallery`].
#[cfg(test)]
pub fn attachments(
    fixtures: &Fixtures,
    message: &Message,
    on_open: Option<&ImageClick>,
    cx: &App,
) -> Option<Div> {
    attachments_for_surface(
        fixtures,
        None,
        message,
        ImageSurface::Channel,
        on_open,
        None,
        cx,
    )
}

/// Same as [`attachments`], additionally tagging inline video cards with their source `channel`
/// so the floating mini-player / picture-in-picture dock can jump straight back to the message.
pub fn attachments_in_channel(
    fixtures: &Fixtures,
    channel: Option<&ChannelId>,
    message: &Message,
    on_open: Option<&ImageClick>,
    links: Option<&crate::messages::LinkHandler>,
    cx: &App,
) -> Option<Div> {
    attachments_for_surface(
        fixtures,
        channel,
        message,
        ImageSurface::Channel,
        on_open,
        links,
        cx,
    )
}

/// Same as [`attachments_in_channel`], with an explicit [`ImageSurface`] (`Channel` vs `Thread`)
/// controlling Slack's single-image thumbnail height breakpoint.
pub fn attachments_for_surface(
    fixtures: &Fixtures,
    channel: Option<&ChannelId>,
    message: &Message,
    surface: ImageSurface,
    on_open: Option<&ImageClick>,
    links: Option<&crate::messages::LinkHandler>,
    cx: &App,
) -> Option<Div> {
    if message.files.is_empty() {
        return None;
    }
    let show_large = crate::preferences::display_prefs(cx).large_files;
    let mut column = v_flex().gap_2().pt_1();
    let images: Vec<GalleryImage> = message
        .files
        .iter()
        .enumerate()
        .filter_map(|(ix, file)| {
            if is_audio(file)
                || is_video(file)
                || is_pdf(file)
                || is_snippet(file)
                || !inline_allowed(file, show_large)
            {
                return None;
            }
            if !has_thumbnail(fixtures, file) {
                return None;
            }
            Some(GalleryImage {
                ix,
                fixture: fixture_thumbnail(fixtures, file),
                file: file.clone(),
            })
        })
        .collect();
    if images.len() >= 2 && images.len() == message.files.len() {
        return Some(column.child(Gallery {
            id: SharedString::from(format!("gallery-{}", message.ts.as_str())),
            images,
            on_open: on_open.cloned(),
        }));
    }
    for (ix, file) in message.files.iter().enumerate() {
        // Reserve a disjoint selection document-order slice per file after the message body.
        let order_base =
            crate::messages::message_order(&message.ts) + 512_000 + (ix as u64) * 65_536;
        column = column.child(if is_audio(file) {
            audio_card(fixtures, file, order_base, cx)
        } else if is_video(file) {
            video_card(
                fixtures,
                file,
                ix,
                channel.cloned(),
                Some(message.ts.clone()),
                message.user.clone(),
                message.ts.secs(),
                order_base,
                on_open,
                cx,
            )
        } else if is_pdf(file) {
            pdf_card(fixtures, file, ix, on_open)
        } else if is_snippet(file) {
            div().child(SnippetCard {
                file: file.clone(),
                order_base,
            })
        } else if inline_allowed(file, show_large) && has_thumbnail(fixtures, file) {
            div().child(image_attachment(
                file,
                ix,
                fixture_thumbnail(fixtures, file),
                surface,
                on_open,
            ))
        } else if is_external_file(file) {
            external_file_card_with_links(file, links, cx)
        } else {
            file_card(file, cx)
        });
    }
    Some(column)
}
