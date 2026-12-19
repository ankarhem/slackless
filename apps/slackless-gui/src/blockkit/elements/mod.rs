//! Interactive Block Kit elements, pickers, inputs, image blocks, and action dispatch.

mod buttons;
mod inputs;
mod pickers;
mod selects;

use gpui_kit::component::menu::ContextMenuExt as _;

use super::*;

pub(super) use buttons::{button, overflow, workflow_button};
#[cfg(test)]
pub(super) use inputs::apply_file_input_selection;
pub(super) use inputs::{
    file_input_element, rich_text_input_value, text_input, validate_text_input,
};
pub(super) use pickers::{PickerSpec, datepicker, datetimepicker, picker, timepicker_slots};
pub(super) use selects::{
    SelectOptions, checkboxes, external_select, filtered_conversations, radios, select,
};
#[cfg(test)]
pub(super) use selects::{rich_options, select_button_label};

/// Fixture mode has no app to receive `block_actions`: log the interaction and toast it.
pub(super) fn log_action(key: &str, detail: &str, window: &mut Window, cx: &mut App) {
    tracing::warn!("slackless: block action {key}: {detail}");
    actions::notify("Block Kit action", format!("{detail} ({key})"), window, cx);
}

/// A button press nothing dispatches (fixture mode, or a message naming no app): log it.
pub(crate) fn log_button(action: &Json, window: &mut Window, cx: &mut App) {
    let label = plain_label(text_of(&action["text"]).unwrap_or("Button"), cx);
    let value = action["value"].as_str().unwrap_or_default();
    log_action(
        action["action_id"].as_str().unwrap_or_default(),
        &format!("pressed \u{201C}{label}\u{201D} (value {value})"),
        window,
        cx,
    );
}

/// A legacy attachment action in fixture mode: log it with a toast.
pub(crate) fn log_attachment_action(action: &Json, window: &mut Window, cx: &mut App) {
    let label = plain_label(
        action["text"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("Action"),
        cx,
    );
    let key = action["name"].as_str().unwrap_or_default();
    let detail = if let Some(val) = action["selected_options"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|o| o["value"].as_str())
    {
        format!("selected \u{201C}{val}\u{201D} in \u{201C}{label}\u{201D}")
    } else {
        let value = action["value"].as_str().unwrap_or_default();
        format!("pressed \u{201C}{label}\u{201D} (value {value})")
    };
    tracing::warn!("slackless: attachment action {key}: {detail}");
    actions::notify("Attachment action", format!("{detail} ({key})"), window, cx);
}

/// A button press bound for `blocks.actions`: the app that posted the message and where the
/// element sits.
pub struct BlockDispatch {
    pub bot: BotId,
    pub app_id: String,
    pub team: Option<TeamId>,
    /// The element as the message declared it, plus its `block_id`.
    pub action: Json,
    pub container: ActionContainer,
}

impl BlockDispatch {
    /// For a button pressed in `message` of `channel` (inside the legacy attachment
    /// `attachment`); `None` when the message names no app to receive it.
    pub fn new(
        message: &Message,
        channel: &ChannelId,
        action: Json,
        attachment: Option<i64>,
    ) -> Option<Self> {
        let profile = message.bot_profile.as_ref()?;
        Some(Self {
            bot: message.bot_id.clone()?,
            app_id: profile.app_id.clone()?,
            team: profile.team_id.clone(),
            action,
            container: ActionContainer {
                channel: channel.clone(),
                message_ts: message.ts.clone(),
                attachment_id: attachment,
                is_ephemeral: message.is_ephemeral,
                view_id: None,
            },
        })
    }
}

/// A legacy attachment button/select interaction bound for `chat.attachmentAction`
/// (`F-COLLAB-654`). Unlike [`BlockDispatch`], legacy attachments do not require `app_id`.
pub struct AttachmentActionDispatch {
    pub service_id: BotId,
    pub payload: slackless_core::api::AttachmentActionPayload,
}

impl AttachmentActionDispatch {
    pub fn new(
        message: &Message,
        channel: &ChannelId,
        action: Json,
        attachment_id: String,
        callback_id: String,
    ) -> Self {
        let service_id = message
            .bot_id
            .clone()
            .filter(|b| !b.as_str().is_empty())
            .or_else(|| {
                message
                    .bot_profile
                    .as_ref()
                    .map(|p| p.id.clone())
                    .filter(|b| !b.as_str().is_empty())
            })
            .unwrap_or_else(|| BotId::from("B01"));
        Self {
            service_id,
            payload: slackless_core::api::AttachmentActionPayload {
                channel: channel.clone(),
                message_ts: message.ts.clone(),
                attachment_id,
                callback_id,
                is_ephemeral: message.is_ephemeral,
                action,
            },
        }
    }
}

/// Build a Slack `blocks.actions` payload from `element` + `block["block_id"]`.
pub(super) fn action_base(element: &Json, block: &Json) -> Json {
    let mut action = element.clone();
    if let Some(block_id) = block["block_id"].as_str() {
        action["block_id"] = block_id.into();
    }
    action
}

/// Run `proceed` immediately unless `confirm` is a Slack Block Kit or legacy attachment
/// confirmation dialog object (`F-COLLAB-765`, `F-COLLAB-766`, `F-COLLAB-654`), in which case
/// show an alert dialog with Slack's title, body, confirm/deny labels, and `danger`/`primary`
/// button variant first.
pub(in crate::blockkit) fn maybe_confirm(
    confirm: Option<&Json>,
    window: &mut Window,
    cx: &mut App,
    proceed: impl Fn(&mut Window, &mut App) + 'static,
) {
    let Some(obj) = confirm.filter(|v| v.is_object()) else {
        proceed(window, cx);
        return;
    };
    let title = plain_label(
        text_of(&obj["title"])
            .or_else(|| obj["title"].as_str())
            .unwrap_or("Are you sure?"),
        cx,
    );
    let body = plain_label(
        text_of(&obj["text"])
            .or_else(|| obj["text"].as_str())
            .unwrap_or_default(),
        cx,
    );
    let ok_label = plain_label(
        text_of(&obj["confirm"])
            .or_else(|| obj["confirm"].as_str())
            .or_else(|| obj["ok_text"].as_str())
            .unwrap_or("Confirm"),
        cx,
    );
    let cancel_label = plain_label(
        text_of(&obj["deny"])
            .or_else(|| obj["deny"].as_str())
            .or_else(|| obj["dismiss_text"].as_str())
            .unwrap_or("Cancel"),
        cx,
    );
    let ok_variant = match obj["style"].as_str() {
        Some("danger") => ButtonVariant::Danger,
        _ => ButtonVariant::Primary,
    };
    let proceed = Rc::new(proceed);
    window.open_alert_dialog(cx, move |alert, _, _| {
        let proceed = proceed.clone();
        alert
            .centered()
            .width(px(440.))
            .title(title.clone())
            .description(body.clone())
            .show_cancel(true)
            .cancel_text(cancel_label.clone())
            .ok_text(ok_label.clone())
            .ok_variant(ok_variant)
            .on_ok(move |_, window, cx| {
                proceed(window, cx);
                true
            })
    });
}

/// Dispatch `action` through the message's live `blocks.actions` handler when present, else log it.
pub(super) fn dispatch_action(
    action: Json,
    on_action: Option<&actions::ActionHandler>,
    attachment: Option<i64>,
    key: &str,
    detail: &str,
    window: &mut Window,
    cx: &mut App,
) {
    if let Some(on_action) = on_action {
        on_action(
            actions::MessageAction::BlockAction { action, attachment },
            window,
            cx,
        );
    } else {
        log_action(key, detail, window, cx);
    }
}

/// Active (non-deleted) workspace members selectable in `users_select` / `multi_users_select`.
pub(super) fn selectable_users(fixtures: &Fixtures) -> Vec<(String, String)> {
    fixtures
        .people()
        .filter(|user| !user.deleted)
        .map(|user| (user.display_name().to_owned(), user.id.to_string()))
        .collect()
}

/// One interactive (or image) element of `block` (its `actions`, accessory or `input`).
pub(super) fn block_element(
    element: &Json,
    block: &Json,
    key: String,
    kcx: &KitCx,
    cx: &App,
) -> AnyElement {
    let kind = element["type"].as_str().unwrap_or_default();
    match kind {
        "button" => button(element, block, key, kcx, cx).into_any_element(),
        "workflow_button" => workflow_button(element, block, key, kcx, cx).into_any_element(),
        "static_select" | "multi_static_select" => select(
            element,
            block,
            key,
            SelectOptions::Static(options(element)),
            kcx,
            cx,
        ),
        "external_select" | "multi_external_select" => {
            external_select(element, block, key, kcx, cx)
        }
        "users_select" | "multi_users_select" => select(
            element,
            block,
            key,
            SelectOptions::Users(Arc::clone(kcx.fixtures)),
            kcx,
            cx,
        ),
        "conversations_select"
        | "channels_select"
        | "multi_conversations_select"
        | "multi_channels_select" => select(
            element,
            block,
            key,
            SelectOptions::Conversations {
                filter: element.get("filter").filter(|v| v.is_object()).cloned(),
                public_only: matches!(kind, "channels_select" | "multi_channels_select"),
                fixtures: Arc::clone(kcx.fixtures),
            },
            kcx,
            cx,
        ),
        "feedback_buttons" => {
            let mut row = h_flex().items_center().gap_1p5();
            for (sub_ix, field) in ["positive_button", "negative_button"].iter().enumerate() {
                if let Some(btn) = element.get(*field).filter(|v| v.is_object()) {
                    let mut synthetic = btn.clone();
                    synthetic["type"] = "button".into();
                    if synthetic["action_id"].is_null() {
                        synthetic["action_id"] = element["action_id"].clone();
                    }
                    row = row.child(button(
                        &synthetic,
                        block,
                        format!("{key}-fb{sub_ix}"),
                        kcx,
                        cx,
                    ));
                }
            }
            row.into_any_element()
        }
        "icon_button" => {
            let mut synthetic = element.clone();
            synthetic["type"] = "button".into();
            if synthetic["text"].is_null() {
                let lbl = element["accessibility_label"]
                    .as_str()
                    .or_else(|| element["icon"].as_str())
                    .unwrap_or("Action");
                synthetic["text"] = serde_json::json!({ "type": "plain_text", "text": lbl });
            }
            button(&synthetic, block, key, kcx, cx).into_any_element()
        }
        "file_input" => file_input_element(element, &key, kcx, cx),
        "overflow" => overflow(element, block, key, kcx).into_any_element(),
        "datepicker" => datepicker(element, block, key, kcx, cx),
        "datetimepicker" => datetimepicker(element, block, key, kcx, cx),
        "timepicker" => picker(
            PickerSpec {
                element,
                block,
                key,
                initial_field: "initial_time",
                selected_field: "selected_time",
                icon: IconName::Clock,
                options: SelectOptions::TimeSlots,
            },
            kcx,
            cx,
        ),
        "checkboxes" => checkboxes(element, block, key, kcx, cx).into_any_element(),
        "radio_buttons" => radios(element, block, key, kcx, cx).into_any_element(),
        "image" => image_element(element, kcx, 20., cx),
        "tag" => tag_element(element, cx).into_any_element(),
        "citation" => citation_element(element, 0, kcx, cx),
        "color" => color_element(element, cx).into_any_element(),
        "file" => file_block(element, cx).into_any_element(),
        "canvas" | "canvas_unfurl" => canvas_element(element, 0, kcx, cx).into_any_element(),
        "list_record" | "slack_list_record" => {
            list_record_element(element, 0, kcx, cx).into_any_element()
        }
        "work_object" => work_object_element(element, 0, kcx, cx),
        "workflow" => workflow_link_element(element, 0, kcx, cx),
        "url_source" => url_source_element(element, 0, kcx, cx),
        kind if TEXT_INPUTS.contains(&kind) => text_input(element, block, &key, kcx, cx),
        other => div()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(format!("[{other}]"))
            .into_any_element(),
    }
}

/// The image at `url`: a decoded fixture image, or live, the remote image loaded through the
/// app's HTTP client; a framed placeholder carrying the alt text while there is none (or it
/// fails to load). Images at least [`OPENABLE_IMAGE`] open the viewer on click when the
/// transcript provides [`KitCx::image_open`].
pub(super) fn picture(
    url: Option<&str>,
    alt: &str,
    width: f32,
    height: f32,
    kcx: &KitCx,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let colors = (theme.border, theme.secondary, theme.muted_foreground);
    let placeholder = {
        let alt = alt.to_owned();
        move || picture_frame(&alt, width, height, colors).into_any_element()
    };
    let source = url.and_then(|url| match kcx.fixtures.block_images.get(url) {
        Some(image) => Some(ImageSource::Image(image.clone())),
        None if !kcx.fixtures.sample && url.starts_with("https://") => {
            Some(ImageSource::from(SharedString::from(url.to_owned())))
        }
        None => None,
    });
    let Some(source) = source else {
        return placeholder();
    };
    let source_for_menu = source.clone();
    let image = div().w(px(width)).h(px(height)).child(
        crate::media::Picture::new(source)
            .fit(ObjectFit::Contain)
            // GPUI clips rectangularly: the picture rounds itself (a rounded wrapper does not
            // round its children).
            .radius(px(8.))
            .fallback(placeholder),
    );
    if width >= OPENABLE_IMAGE {
        let link_url = url.map(str::to_owned);
        let label = if alt.trim().is_empty() {
            "Image".to_owned()
        } else {
            alt.to_owned()
        };
        if let (Some(url), Some(on_open)) = (url, kcx.image_open.clone()) {
            // Slack's `.p-file_image_thumbnail__wrapper`: 8px radius, a 1px border of the
            // foreground at 13%, and the zoom cursor.
            let origin = ImageOrigin::Url(url.to_owned());
            let selector = format!("img-{url}");
            return div()
                .id(SharedString::from(format!("img-{}", kcx.text_key())))
                .debug_selector(move || selector)
                // Hug the image: a column would stretch the frame to its width.
                .self_start()
                .cursor_pointer()
                .rounded_lg()
                .overflow_hidden()
                .border_1()
                .border_color(theme.foreground.opacity(0.13))
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    on_open(origin.clone(), window, cx);
                })
                .child(image)
                .context_menu(move |menu, _, _| {
                    crate::media::image_context_menu(
                        menu,
                        source_for_menu.clone(),
                        None,
                        link_url.clone(),
                        label.clone(),
                    )
                })
                .into_any_element();
        }
        return div()
            .id(SharedString::from(format!("img-{}", kcx.text_key())))
            .self_start()
            .child(image)
            .context_menu(move |menu, _, _| {
                crate::media::image_context_menu(
                    menu,
                    source_for_menu.clone(),
                    None,
                    link_url.clone(),
                    label.clone(),
                )
            })
            .into_any_element();
    }
    image.into_any_element()
}

/// Images at least this large (image blocks, unfurl thumbs, attachment previews) open the
/// viewer on click; the small context/accessory icons stay static.
const OPENABLE_IMAGE: f32 = 48.;

/// The framed stand-in for a missing image: an image glyph over the alt text.
pub(super) fn picture_frame(
    alt: &str,
    width: f32,
    height: f32,
    (border, bg, fg): (Hsla, Hsla, Hsla),
) -> Div {
    v_flex()
        .w(px(width))
        .h(px(height))
        .items_center()
        .justify_center()
        .gap_1()
        .rounded_md()
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_xs()
        .text_color(fg)
        .child(Icon::new(IconName::Image).text_color(fg).size(px(16.)))
        .when(height >= 48., |frame| frame.child(alt.to_owned()))
}

/// Resolve an image URL from either `image_url` or modern `slack_file.url` (`F-COLLAB-767`).
pub(super) fn image_url_of(raw: &Json) -> Option<&str> {
    raw["image_url"]
        .as_str()
        .or_else(|| raw["slack_file"]["url"].as_str())
}

/// An `image` element (context, accessory) at `size` px square.
pub(super) fn image_element(element: &Json, kcx: &KitCx, size: f32, cx: &App) -> AnyElement {
    let alt = element["alt_text"].as_str().unwrap_or_default();
    picture(image_url_of(element), alt, size, size, kcx, cx)
}

pub(super) fn image_block(raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Div {
    let alt = raw["alt_text"].as_str().unwrap_or_default();
    let key = match raw["block_id"].as_str().filter(|id| !id.is_empty()) {
        Some(block_id) => format!("{}-img-{ix}-{block_id}", kcx.ts.as_str()),
        None => format!("{}-img-{ix}", kcx.ts.as_str()),
    };
    let collapsed = kcx
        .kit
        .is_some_and(|kit| kit.read(cx).collapsed.contains(&key));
    let theme = cx.theme();
    // Slack pads an image block 4px above and below.
    v_flex()
        .gap_1()
        .py_1()
        .when_some(text_of(&raw["title"]), |column, title| {
            // Slack's title row: the muted title and a blue caret, which collapses the image
            // (and then points right).
            let title_id = format!("img-title-{key}");
            let selector = title_id.clone();
            let row = h_flex()
                .id(SharedString::from(title_id))
                .debug_selector(move || selector)
                .gap(px(6.5))
                .items_center()
                .text_size(px(13.))
                .text_color(theme.muted_foreground)
                .child(plain_label(title, cx))
                .child(div().text_xs().text_color(theme.link).child(if collapsed {
                    "\u{25B8}"
                } else {
                    "\u{25BE}"
                }));
            column.child(match kcx.kit.cloned() {
                Some(kit) => row.cursor_pointer().on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    kit.update(cx, |state, cx| {
                        if !state.collapsed.remove(&key) {
                            state.collapsed.insert(key.clone());
                        }
                        cx.notify();
                    });
                }),
                None => row,
            })
        })
        // Slack shows the image at its own size (scaled into the thumbnail box), left-aligned.
        .when(!collapsed, |column| {
            let (width, height) =
                crate::files::fit(raw["image_width"].as_i64(), raw["image_height"].as_i64());
            column.child(picture(image_url_of(raw), alt, width, height, kcx, cx))
        })
}
