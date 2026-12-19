//! Slack's member profile hover card (`p-member_profile_hover_card`), shown on hovering an
//! @mention pill or a message author's name: avatar, name and presence, pronouns, title,
//! "View full profile", custom status, local time, and the Message / Set a status action.
//!
//! The card renders from [`card`]; the data it shows from [`derive`]. Triggers (mention
//! pills in [`crate::messages::SelectableParagraph`] and author-name chips) report hover
//! through the window-wide [`Router`] global, so every surface that renders message text
//! (transcript, thread panel, search results, pins) drives the card without its view
//! threading new events upward. The root `App` owns the dwell / grace lifecycle over
//! [`Lifecycle`] and mounts the card in its overlay layer.

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, Size as ButtonSize, h_flex, v_flex,
};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    Anchor, App, Bounds, Context, Div, Entity, FontWeight, Global, InteractiveElement as _,
    IntoElement as _, MouseDownEvent, ParentElement as _, Pixels, Point, SharedString, Size,
    Stateful, StatefulInteractiveElement as _, Styled as _, Task, WeakEntity, Window, WindowId,
    div, point, px,
};
use slackless_core::types::{Team, UserId};

use crate::app::App as Root;
use crate::fixtures::Fixtures;
use crate::profile::{DerivedStatus, derive_user_profile};
use crate::status::SelfState;

/// How long the pointer must rest on a trigger before the card shows, so sweeping the mouse
/// across a transcript never flashes popovers.
pub(crate) const DWELL_MS: u64 = 300;
/// How long the card lingers after the pointer leaves its trigger or the card itself, so the
/// pointer can cross the gap into the card to click "Message" or "View full profile" and the
/// card promptly disappears once neither is hovered.
pub(crate) const GRACE_MS: u64 = 250;

// ---------------------------------------------------------------------------
// Triggers and routing
// ---------------------------------------------------------------------------

/// One hover trigger under the pointer: who it points at, where the card anchors (window
/// coordinates) and the reporting element's key. The key lets a leave from an element the
/// pointer has already moved off be told apart from a newer trigger's enter.
#[derive(Clone, PartialEq)]
pub(crate) struct Trigger {
    pub key: SharedString,
    pub user: UserId,
    pub anchor: Bounds<Pixels>,
}

/// One link hover trigger under the pointer: the destination URL, where the card anchors
/// (window coordinates), the reporting element's key, and the link handler used when opening.
#[derive(Clone)]
pub(crate) struct LinkTrigger {
    pub key: SharedString,
    pub url: SharedString,
    pub anchor: Bounds<Pixels>,
    pub handler: Option<crate::messages::LinkHandler>,
}

impl PartialEq for LinkTrigger {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.url == other.url && self.anchor == other.anchor
    }
}

/// Window-wide routing of trigger hover reports into the root (installed by [`init`]);
/// reports from secondary/pop-out windows (different [`WindowId`]) or without an installed root
/// are no-ops so pop-out hovers never drive the primary window's hover cards.
struct Router {
    app: WeakEntity<Root>,
    window_id: WindowId,
}

impl Global for Router {}

/// Route hover reports from `window` to `app`'s lifecycle. Called once from `App::new`.
pub(crate) fn init(app: &Entity<Root>, window: &Window, cx: &mut App) {
    cx.set_global(Router {
        app: app.downgrade(),
        window_id: window.window_handle().window_id(),
    });
}

/// The pointer entered a profile hover trigger (an @mention pill or an author name).
pub(crate) fn entered(trigger: Trigger, window: &Window, cx: &mut App) {
    if crate::perf::is_actively_scrolling() {
        return;
    }
    update(window, cx, |app, cx| app.profile_hover_entered(trigger, cx));
}

/// The pointer left the trigger registered under `key`.
pub(crate) fn left(key: &SharedString, window: &Window, cx: &mut App) {
    update(window, cx, |app, cx| app.profile_hover_left(key, cx));
}

/// The pointer entered a URL link hover trigger in a message.
pub(crate) fn link_entered(trigger: LinkTrigger, window: &Window, cx: &mut App) {
    if crate::perf::is_actively_scrolling() {
        return;
    }
    update(window, cx, |app, cx| app.link_hover_entered(trigger, cx));
}

/// The pointer left the link hover trigger registered under `key`.
pub(crate) fn link_left(key: &SharedString, window: &Window, cx: &mut App) {
    update(window, cx, |app, cx| app.link_hover_left(key, cx));
}

/// Immediately dismiss any open link hover card (e.g. on right-click or click).
pub(crate) fn link_dismiss(window: &Window, cx: &mut App) {
    update(window, cx, |app, cx| app.close_link_hover_card(cx));
}

fn update(window: &Window, cx: &mut App, route: impl FnOnce(&mut Root, &mut Context<Root>)) {
    let window_id = window.window_handle().window_id();
    let Some(app) = cx
        .try_global::<Router>()
        .filter(|router| router.window_id == window_id)
        .and_then(|router| router.app.upgrade())
    else {
        return;
    };
    app.update(cx, route);
}

/// The root's member-hover-card lifecycle state: the trigger under the pointer, whether the
/// pointer is inside the open card, the card shown, and the pending dwell / grace timers
/// (dropping a timer cancels it).
#[derive(Default)]
pub(crate) struct Lifecycle {
    /// The trigger under the pointer (`None` once it reports a leave).
    pub trigger: Option<Trigger>,
    /// The pointer is inside the open card (the card's own hover).
    pub inside: bool,
    /// The card shown.
    pub card: Option<Trigger>,
    /// Pending dwell (enter -> show) and grace (leave -> close).
    pub dwell: Option<Task<()>>,
    pub grace: Option<Task<()>>,
}

/// The root's link-hover-card lifecycle state (dwell open, interactive grace close).
#[derive(Default)]
pub(crate) struct LinkLifecycle {
    pub trigger: Option<LinkTrigger>,
    pub inside: bool,
    pub card: Option<LinkTrigger>,
    pub dwell: Option<Task<()>>,
    pub grace: Option<Task<()>>,
}

/// Member hover card width in logical pixels.
const CARD_WIDTH: f32 = 340.;
/// Viewport margin used when clamping / right-aligning hover card anchors.
const VIEWPORT_MARGIN: f32 = 8.;

/// Where the card anchors for a trigger: above one in the lower half of the viewport (the
/// card's bottom edge at the trigger), below one in the upper half, with Slack's small gap.
/// Flips to right-alignment when anchoring at `trigger.origin.x` would overflow the viewport's
/// right edge (e.g. mentions inside the right-hand thread pane).
pub(crate) fn anchor_for(
    trigger: &Bounds<Pixels>,
    viewport: Size<Pixels>,
) -> (Anchor, Point<Pixels>) {
    /// The gap between trigger and card.
    const GAP: f32 = 4.;
    let margin = px(VIEWPORT_MARGIN);
    let max_y = (viewport.height - margin).max(margin);
    let middle = trigger.origin.y + trigger.size.height / 2.;
    let open_above = middle > viewport.height / 2.;
    let y = if open_above {
        (trigger.origin.y - px(GAP)).clamp(margin, max_y)
    } else {
        (trigger.bottom() + px(GAP)).clamp(margin, max_y)
    };
    let right_overflow = trigger.origin.x + px(CARD_WIDTH + VIEWPORT_MARGIN) > viewport.width;
    let fits_right_aligned = trigger.right() >= px(CARD_WIDTH + VIEWPORT_MARGIN);
    if right_overflow && fits_right_aligned {
        let max_x = (viewport.width - margin).max(margin);
        let x = trigger.right().clamp(margin, max_x);
        let anchor = if open_above {
            Anchor::BottomRight
        } else {
            Anchor::TopRight
        };
        (anchor, point(x, y))
    } else {
        let max_x = (viewport.width - px(CARD_WIDTH + VIEWPORT_MARGIN)).max(margin);
        let x = trigger.origin.x.min(max_x).max(margin);
        let anchor = if open_above {
            Anchor::BottomLeft
        } else {
            Anchor::TopLeft
        };
        (anchor, point(x, y))
    }
}

/// Where Slack's link hover card anchors: prefers directly above the hovered link (matching
/// Slack desktop), flipping below only when too close to the top of the viewport.
pub(crate) fn link_anchor_for(trigger: &Bounds<Pixels>) -> (Anchor, Point<Pixels>) {
    const GAP: f32 = 6.;
    let margin = px(VIEWPORT_MARGIN);
    let x = trigger.origin.x.max(margin);
    if trigger.origin.y > px(130.) {
        (Anchor::BottomLeft, point(x, trigger.origin.y - px(GAP)))
    } else {
        (
            Anchor::TopLeft,
            point(x, (trigger.bottom() + px(GAP)).max(margin)),
        )
    }
}

/// Whether `url` is a valid, safe URL with an allowed protocol scheme (`https`, `http`, `mailto`,
/// `slack`) and may be opened directly from the link hover card.
pub(crate) fn is_safe_link_url(url: &str) -> bool {
    crate::profile::safe_profile_url(url).is_some()
}

// ---------------------------------------------------------------------------
// Card data
// ---------------------------------------------------------------------------

/// What the card shows for one user (see [`derive`]).
pub(crate) struct Profile {
    /// The headline name (the raw id while an external user is still resolving).
    pub name: String,
    pub pronouns: Option<String>,
    /// The job title line, when the profile carries one.
    pub title: Option<String>,
    /// Presence dot: `Some(active)` renders green / hollow; `None` while the record is
    /// missing (resolving) or the account is deactivated.
    pub active: Option<bool>,
    pub status: Option<Status>,
    /// `4:12 PM local time` on the user's clock, when their zone is known.
    pub local_time: Option<String>,
    /// Optional relative offset (`"2 hours ahead"`, `"5h 30m ahead"`), when different from local.
    pub local_time_relative: Option<String>,
    /// The signed-in user ("Set a status" instead of "Message").
    pub is_self: bool,
    /// Bot or app user (`F-COLLAB-495`).
    pub is_bot: bool,
    /// Deactivated workspace account (`user.deleted`).
    pub is_deleted: bool,
    /// False while the user record has not yet resolved in `fixtures`.
    pub is_resolved: bool,
    /// Another, undeleted member with a resolved record: the "Message" button.
    pub can_message: bool,
    /// True when the member belongs to an external Slack Connect organization (`F-COLLAB-800`).
    pub is_external: bool,
    /// Resolved external organization record when available.
    pub external_team: Option<Team>,
}

/// A custom status line: emoji shortcode (colons trimmed) and text.
pub(crate) type Status = DerivedStatus;

/// Derive the card for `user_id` via the shared [`derive_user_profile`] helper: the signed-in
/// user reads their status and presence from `self_state`; anyone else from their profile
/// (`status_expiration` respected, like the author line's emoji) and the workspace's presence map.
pub(crate) fn derive(fixtures: &Fixtures, self_state: &SelfState, user_id: &UserId) -> Profile {
    let derived = derive_user_profile(fixtures, self_state, user_id, None);
    let (local_time, local_time_relative) = match derived.local_time {
        Some((time, rel)) => (Some(time), rel),
        None => (None, None),
    };
    Profile {
        name: derived.name,
        pronouns: derived.pronouns,
        title: derived.title,
        active: derived.active,
        status: derived.status,
        local_time,
        local_time_relative,
        is_self: derived.is_self,
        is_bot: derived.is_bot,
        is_deleted: derived.is_deleted,
        is_resolved: derived.is_resolved,
        can_message: derived.can_message,
        is_external: derived.is_external,
        external_team: derived.external_team,
    }
}

// ---------------------------------------------------------------------------
// The card
// ---------------------------------------------------------------------------

/// What the card does (the root wires each to its own methods).
pub(crate) struct CardActions {
    /// The name or "View full profile" was clicked: open the full profile panel.
    pub open_profile: CardAction,
    /// "Message" was clicked: open the DM.
    pub message: CardAction,
    /// "Set a status" was clicked (the signed-in user).
    pub set_status: CardAction,
    /// The pointer entered / left the card (the grace's "still open" leg).
    pub hovered: CardHoverAction,
    /// A press landed outside the card.
    pub dismiss: CardAction,
}

/// One card action, wired by the root to one of its methods.
type CardAction = Rc<dyn Fn(&mut Window, &mut App)>;

/// The card's own hover report (enter / leave).
type CardHoverAction = Rc<dyn Fn(bool, &mut Window, &mut App)>;

/// The hover card (`p-member_profile_hover_card`): 340px wide, 56px avatar with the
/// external badge, name + pronouns + presence dot, title, "View full profile", custom
/// status and local time, and the full-width action (Message / Set a status).
pub(crate) fn card(
    fixtures: &Fixtures,
    self_state: &SelfState,
    user_id: &UserId,
    actions: &CardActions,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let (popover, border, muted, link, success) = (
        theme.popover,
        theme.border,
        theme.muted_foreground,
        theme.link,
        theme.success,
    );
    let profile = derive(fixtures, self_state, user_id);
    let avatar = crate::avatars::with_external_badge(
        fixtures,
        Some(user_id),
        crate::avatars::user_chip(fixtures, user_id, 56.),
        56.,
        popover,
    );
    let presence = if profile.is_deleted || profile.is_bot || !profile.is_resolved {
        None
    } else if profile.is_external {
        Some(
            div()
                .flex_none()
                .size(px(10.))
                .rounded(px(2.5))
                .border_1()
                .border_color(muted),
        )
    } else {
        profile.active.map(|active| {
            div()
                .flex_none()
                .size(px(10.))
                .rounded_full()
                .when(active, |dot| dot.bg(success))
                .when(!active, |dot| dot.border_1().border_color(muted))
        })
    };
    let open_profile = actions.open_profile.clone();
    let name_row = h_flex()
        .items_center()
        .gap_1p5()
        .min_w_0()
        .child(
            div()
                .id("member-hover-name")
                .min_w_0()
                .truncate()
                .cursor_pointer()
                .text_size(px(16.))
                .font_weight(FontWeight::BOLD)
                .child(profile.name)
                .on_click(move |_, window, cx| open_profile(window, cx)),
        )
        .when(profile.is_bot, |row| {
            row.child(
                div()
                    .flex_none()
                    .px_1()
                    .py(px(1.))
                    .rounded(px(2.))
                    .bg(theme.secondary)
                    .text_size(px(10.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(muted)
                    .child("APP"),
            )
        })
        .children(profile.pronouns.map(|pronouns| {
            div()
                .flex_none()
                .text_size(px(12.))
                .text_color(muted)
                .child(pronouns)
        }))
        .children(presence);
    let open_profile = actions.open_profile.clone();
    let external_badge = profile.is_external.then(|| {
        let label = profile
            .external_team
            .as_ref()
            .map(|t| format!("External · {}", t.name))
            .unwrap_or_else(|| "External organization".to_owned());
        h_flex()
            .min_w_0()
            .items_center()
            .gap_1()
            .mt_0p5()
            .px_1p5()
            .py(px(1.))
            .rounded_sm()
            .border_1()
            .border_color(border)
            .bg(theme.secondary.opacity(0.6))
            .child(if let Some(ref team) = profile.external_team {
                div()
                    .flex_none()
                    .child(crate::channel_details::org_chip(team, 13.))
                    .into_any_element()
            } else {
                Icon::new(IconName::Building2)
                    .flex_none()
                    .size(px(12.))
                    .text_color(muted)
                    .into_any_element()
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(muted)
                    .child(label),
            )
            .when(
                profile
                    .external_team
                    .as_ref()
                    .is_some_and(|t| t.is_verified),
                |chip| {
                    chip.child(
                        Icon::new(IconName::Check)
                            .flex_none()
                            .size(px(10.))
                            .text_color(link),
                    )
                },
            )
    });
    let identity = v_flex()
        .flex_1()
        .min_w_0()
        .gap_0p5()
        .child(name_row)
        .children(external_badge)
        .when(profile.is_deleted, |col| {
            col.child(
                div()
                    .debug_selector(|| "member-hover-deactivated".to_owned())
                    .text_xs()
                    .text_color(muted)
                    .child("Deactivated account"),
            )
        })
        .when(!profile.is_resolved, |col| {
            col.child(
                div()
                    .debug_selector(|| "member-hover-resolving".to_owned())
                    .text_xs()
                    .text_color(muted)
                    .child("Loading profile\u{2026}"),
            )
        })
        .children(profile.title.map(|title| {
            div()
                .min_w_0()
                .truncate()
                .text_size(px(13.))
                .text_color(muted)
                .child(title)
        }))
        .child(
            div()
                .id("member-hover-profile-link")
                .debug_selector(|| "member-hover-profile-link".to_owned())
                .cursor_pointer()
                .text_size(px(12.5))
                .text_color(link)
                .hover(|link| link.underline())
                .child("View full profile")
                .on_click(move |_, window, cx| open_profile(window, cx)),
        );
    let local_time_relative = profile.local_time_relative;
    let is_self = profile.is_self;
    let details = (profile.status.is_some() || profile.local_time.is_some() || profile.is_external)
        .then(|| {
            v_flex()
                .gap_1p5()
                .mt_3()
                .when(profile.is_external, |col| {
                    col.child(
                        div().text_xs().text_color(muted).child(
                            "External person · Profile details managed by their organization",
                        ),
                    )
                })
                .children(profile.status.map(|status| {
                    let emoji = status.emoji.trim().trim_matches(':').trim();
                    let status_meta = match (
                        status.source.badge_label(),
                        status
                            .expiration
                            .map(|ts| format!("Until {}", crate::messages::clock(ts, None))),
                    ) {
                        (Some(src), Some(exp)) => Some(format!("{src} \u{b7} {exp}")),
                        (Some(src), None) => Some(src.to_owned()),
                        (None, Some(exp)) => Some(exp),
                        (None, None) => None,
                    };
                    v_flex()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .debug_selector(|| "member-hover-status-row".to_owned())
                                .items_center()
                                .gap_1p5()
                                .when(!emoji.is_empty(), |row| {
                                    let glyph = if is_self {
                                        crate::status::resolve_status_emoji(emoji, fixtures)
                                            .element(px(20.))
                                    } else {
                                        crate::emoji::emoji_element(emoji, fixtures, px(20.))
                                    };
                                    row.child(
                                        div()
                                            .debug_selector(|| {
                                                "member-hover-status-emoji".to_owned()
                                            })
                                            .flex_none()
                                            .child(glyph),
                                    )
                                })
                                .when(!status.text.is_empty(), |row| {
                                    row.child(
                                        div()
                                            .debug_selector(|| {
                                                "member-hover-status-text".to_owned()
                                            })
                                            .min_w_0()
                                            .flex_1()
                                            .truncate()
                                            .text_size(px(13.))
                                            .child(status.text),
                                    )
                                }),
                        )
                        .when_some(status_meta, |col, meta| {
                            col.child(
                                div()
                                    .debug_selector(|| "member-hover-status-expiry".to_owned())
                                    .text_xs()
                                    .text_color(muted)
                                    .child(meta),
                            )
                        })
                }))
                .children(profile.local_time.map(|time| {
                    let display = match local_time_relative {
                        Some(rel) => format!("{time} \u{b7} {rel}"),
                        None => time,
                    };
                    h_flex()
                        .debug_selector(|| "member-hover-local-time".to_owned())
                        .items_center()
                        .gap_1p5()
                        .child(Icon::new(IconName::Clock).text_color(muted).size(px(14.)))
                        .child(div().text_size(px(13.)).child(display))
                }))
        });
    let action = if profile.is_self {
        let set_status = actions.set_status.clone();
        Some(
            Button::new("member-hover-status")
                .debug_selector(|| "member-hover-status".to_owned())
                .outline()
                .label("Set a status")
                .icon(IconName::FaceGrinning)
                .w_full()
                .on_click(move |_, window, cx| set_status(window, cx)),
        )
    } else if profile.can_message {
        let message = actions.message.clone();
        Some(
            Button::new("member-hover-message")
                .debug_selector(|| "member-hover-message".to_owned())
                .outline()
                .label("Message")
                .icon(IconName::MessageSquare)
                .w_full()
                .on_click(move |_, window, cx| message(window, cx)),
        )
    } else {
        None
    };
    let (hovered, dismiss) = (actions.hovered.clone(), actions.dismiss.clone());
    div()
        .id("member-hover-card")
        .block_mouse_except_scroll()
        .w(px(CARD_WIDTH))
        .rounded(px(8.))
        .border_1()
        .border_color(border)
        .bg(popover)
        .shadow_lg()
        .p_4()
        .on_hover(move |inside: &bool, window, cx| hovered(*inside, window, cx))
        .on_mouse_down_out(move |_: &MouseDownEvent, window, cx| dismiss(window, cx))
        .child(h_flex().items_start().gap_3().child(avatar).child(identity))
        .children(details)
        .children(action.map(|button| div().mt_3().child(button)))
}

/// Actions wired onto Slack's link hover card.
pub(crate) struct LinkCardActions {
    /// Open the link destination.
    pub open: CardAction,
    /// Copy the link destination URL to the clipboard.
    pub copy: CardAction,
    /// The pointer entered / left the open card.
    pub hovered: CardHoverAction,
    /// A press landed outside the card.
    pub dismiss: CardAction,
}

/// Insert zero-width break opportunities after URL delimiters so long paths and query strings
/// wrap cleanly inside the fixed-width hover card without clipping.
fn wrappable_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len() + 16);
    for ch in url.chars() {
        out.push(ch);
        if matches!(ch, '/' | '-' | '_' | '?' | '&' | '=' | '.') {
            out.push('\u{200B}');
        }
    }
    out
}

/// Slack's interactive link hover card: header with link icon, "Link" title, Open & Copy icon
/// buttons, and the full destination URL wrapped cleanly beneath.
pub(crate) fn link_card(url: &SharedString, actions: &LinkCardActions, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    let (popover, border, fg, muted) = (
        theme.popover,
        theme.border,
        theme.foreground,
        theme.muted_foreground,
    );
    let (open, copy, hovered, dismiss) = (
        actions.open.clone(),
        actions.copy.clone(),
        actions.hovered.clone(),
        actions.dismiss.clone(),
    );
    let open_allowed = is_safe_link_url(url.as_ref());
    let display_url = wrappable_url(url.as_ref());
    v_flex()
        .id("link-hover-card")
        .block_mouse_except_scroll()
        .w(px(360.))
        .rounded(px(10.))
        .border_1()
        .border_color(border)
        .bg(popover)
        .shadow_lg()
        .px_3p5()
        .py_3()
        .gap_2()
        .on_hover(move |inside: &bool, window, cx| hovered(*inside, window, cx))
        .on_mouse_down_out(move |_: &MouseDownEvent, window, cx| dismiss(window, cx))
        .child(
            h_flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(Icon::new(IconName::Link).size(px(15.)).text_color(fg))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(fg)
                                .child("Link"),
                        ),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .when(open_allowed, |row| {
                            row.child(
                                Button::new("link-hover-open")
                                    .debug_selector(|| "link-hover-open".to_owned())
                                    .ghost()
                                    .with_size(ButtonSize::XSmall)
                                    .icon(IconName::ExternalLink)
                                    .tooltip("Open link")
                                    .on_click(move |_, window, cx| open(window, cx)),
                            )
                        })
                        .when(!open_allowed, |row| {
                            row.child(
                                div()
                                    .debug_selector(|| "link-hover-blocked".to_owned())
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded_sm()
                                    .bg(theme.secondary)
                                    .text_xs()
                                    .text_color(muted)
                                    .child("Blocked scheme"),
                            )
                        })
                        .child(
                            Button::new("link-hover-copy")
                                .debug_selector(|| "link-hover-copy".to_owned())
                                .ghost()
                                .with_size(ButtonSize::XSmall)
                                .icon(IconName::Copy)
                                .tooltip("Copy link")
                                .on_click(move |_, window, cx| copy(window, cx)),
                        ),
                ),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .text_size(px(13.))
                .line_height(px(19.))
                .text_color(fg.opacity(0.85))
                .child(display_url),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::UserStatus;
    use gpui_kit::gpui::size;
    use slackless_core::types::{Profile as UserProfile, User};

    #[test]
    fn self_and_other_users_derive_their_actions() {
        let fixtures = crate::fixtures::load();
        let self_state = SelfState {
            away: true,
            ..SelfState::default()
        };
        let mine = derive(&fixtures, &self_state, &fixtures.self_user);
        assert!(mine.is_self);
        assert!(!mine.can_message, "the signed-in user gets Set a status");
        assert_eq!(
            mine.active,
            Some(false),
            "self away reads as the hollow dot"
        );
        let peer = fixtures
            .dms
            .iter()
            .find_map(|dm| dm.user.clone())
            .expect("the sample workspace has a DM peer");
        let theirs = derive(&fixtures, &self_state, &peer);
        assert!(!theirs.is_self);
        assert!(theirs.can_message);
    }

    #[test]
    fn status_follows_self_state_and_expires_for_others() {
        let mut fixtures = crate::fixtures::load();
        let self_state = SelfState {
            status: Some(UserStatus {
                emoji: "coffee".to_owned(),
                text: "Brewing".to_owned(),
                clear_after: 0,
                pause: false,
                expiration: None,
                source: crate::status::StatusSource::Manual,
            }),
            ..SelfState::default()
        };
        let mine = derive(&fixtures, &self_state, &fixtures.self_user);
        assert_eq!(
            mine.status
                .as_ref()
                .map(|status| (status.emoji.as_str(), status.text.as_str())),
            Some(("coffee", "Brewing"))
        );
        let expired = UserProfile {
            status_text: Some("Expired".to_owned()),
            status_emoji: Some(":books:".to_owned()),
            status_expiration: Some(1),
            ..Default::default()
        };
        let current = UserProfile {
            status_text: Some("Reading".to_owned()),
            status_emoji: Some(":books:".to_owned()),
            ..Default::default()
        };
        fixtures.users_mut().push(User {
            id: UserId::from("U0EXPIRED"),
            profile: expired,
            ..Default::default()
        });
        fixtures.users_mut().push(User {
            id: UserId::from("U0CURRENT"),
            profile: current,
            ..Default::default()
        });
        assert_eq!(
            derive(&fixtures, &SelfState::default(), &UserId::from("U0EXPIRED")).status,
            None,
            "an expired status drops"
        );
        let live = derive(&fixtures, &SelfState::default(), &UserId::from("U0CURRENT"));
        assert_eq!(
            live.status.map(|status| (status.emoji, status.text)),
            Some(("books".to_owned(), "Reading".to_owned())),
            "the shortcode trims its colons"
        );
    }

    #[test]
    fn local_time_reads_the_users_zone() {
        let mut fixtures = crate::fixtures::load();
        fixtures.users_mut().push(User {
            id: UserId::from("U0TZ"),
            tz_offset: Some(3_600),
            ..Default::default()
        });
        let card = derive(&fixtures, &SelfState::default(), &UserId::from("U0TZ"));
        let expected = format!(
            "{} local time",
            crate::messages::clock(crate::messages::now_secs(), Some(3_600))
        );
        assert_eq!(card.local_time.as_deref(), Some(expected.as_str()));
        let zoneless = User {
            id: UserId::from("U0NOTZ"),
            ..Default::default()
        };
        fixtures.users_mut().push(zoneless);
        assert_eq!(
            derive(&fixtures, &SelfState::default(), &UserId::from("U0NOTZ")).local_time,
            None
        );
    }

    #[test]
    fn an_unresolved_user_shows_a_pending_card() {
        let fixtures = crate::fixtures::load();
        let card = derive(
            &fixtures,
            &SelfState::default(),
            &UserId::from("U0EXTERNAL"),
        );
        assert_eq!(card.name, "U0EXTERNAL", "the id stands in while resolving");
        assert_eq!(card.active, None);
        assert_eq!(card.status, None);
        assert_eq!(card.local_time, None);
        assert!(!card.can_message, "no Message until the record resolves");
    }

    #[test]
    fn the_card_opens_away_from_the_viewports_busy_half() {
        let viewport = size(px(1000.), px(800.));
        let low = Bounds::new(point(px(100.), px(700.)), size(px(40.), px(20.)));
        let (anchor, position) = anchor_for(&low, viewport);
        assert_eq!(anchor, Anchor::BottomLeft);
        assert_eq!(position, point(px(100.), px(700. - 4.)));
        let high = Bounds::new(point(px(100.), px(100.)), size(px(40.), px(20.)));
        let (anchor, position) = anchor_for(&high, viewport);
        assert_eq!(anchor, Anchor::TopLeft);
        assert_eq!(position, point(px(100.), px(100. + 20. + 4.)));
    }

    #[test]
    fn external_user_profile_derives_external_flag_and_organization() {
        let fixtures = crate::fixtures::load();
        let ext = derive(&fixtures, &SelfState::default(), &UserId::from("U0KLA1"));
        assert!(ext.is_external);
        assert_eq!(
            ext.external_team.as_ref().map(|t| t.name.as_str()),
            Some("Klarna")
        );
        assert!(ext.external_team.as_ref().is_some_and(|t| t.is_verified));

        let own = derive(&fixtures, &SelfState::default(), &fixtures.self_user);
        assert!(!own.is_external);
        assert!(own.external_team.is_none());
    }

    #[test]
    fn link_card_anchors_above_unless_near_top_and_inserts_wrap_points() {
        let mid = Bounds::new(point(px(120.), px(300.)), size(px(80.), px(20.)));
        let (anchor, pos) = link_anchor_for(&mid);
        assert_eq!(anchor, Anchor::BottomLeft);
        assert_eq!(pos, point(px(120.), px(300. - 6.)));

        let top = Bounds::new(point(px(120.), px(80.)), size(px(80.), px(20.)));
        let (anchor, pos) = link_anchor_for(&top);
        assert_eq!(anchor, Anchor::TopLeft);
        assert_eq!(pos, point(px(120.), px(80. + 20. + 6.)));

        let url = "https://dev.azure.com/org/repo/pullrequest/2506";
        let wrapped = wrappable_url(url);
        assert!(wrapped.contains("/\u{200B}"));
        assert_eq!(wrapped.replace('\u{200B}', ""), url);
    }

    #[gpui_kit::gpui::test]
    fn member_and_link_hover_cards_render_and_dispatch_click_actions(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{AppContext as _, Context, IntoElement, Render, Window};
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fixtures = crate::fixtures::load();
        let ext_bot = UserId::from("U0EXT_BOT_HC");
        let ext_unknown = UserId::from("U0EXT_UNK_HC");
        fixtures.users_mut().extend([
            User {
                id: ext_bot.clone(),
                name: "klarna-bot".into(),
                real_name: Some("Klarna Bot".into()),
                is_bot: true,
                team_id: Some(slackless_core::types::TeamId::from("T0KLARNA")),
                profile: UserProfile {
                    title: Some("Integration".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            User {
                id: ext_unknown.clone(),
                name: "guest-ext".into(),
                real_name: Some("Guest External".into()),
                team_id: Some(slackless_core::types::TeamId::from("T0UNKNOWN_ORG")),
                ..Default::default()
            },
        ]);
        let peer = fixtures
            .dms
            .iter()
            .find_map(|dm| dm.user.clone())
            .filter(|u| *u != fixtures.self_user)
            .expect("peer user");
        let self_user = fixtures.self_user.clone();
        let fired: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));

        struct CardsHost {
            fixtures: Fixtures,
            self_state: SelfState,
            active_member: UserId,
            fired: Rc<RefCell<Vec<&'static str>>>,
        }
        impl Render for CardsHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let mk = |tag: &'static str| -> CardAction {
                    let f = self.fired.clone();
                    Rc::new(move |_, _| f.borrow_mut().push(tag))
                };
                let member_actions = CardActions {
                    open_profile: mk("open_profile"),
                    message: mk("peer_msg"),
                    set_status: mk("set_status"),
                    hovered: Rc::new(|_, _, _| {}),
                    dismiss: mk("dismiss"),
                };
                let link_actions = LinkCardActions {
                    open: mk("link_open"),
                    copy: mk("link_copy"),
                    hovered: Rc::new(|_, _, _| {}),
                    dismiss: mk("dismiss"),
                };
                v_flex()
                    .gap_2()
                    .child(card(
                        &self.fixtures,
                        &self.self_state,
                        &self.active_member,
                        &member_actions,
                        cx,
                    ))
                    .child(link_card(
                        &SharedString::from("https://github.com/ankarhem/slackless/pulls"),
                        &link_actions,
                        cx,
                    ))
            }
        }

        let mut self_state = SelfState::default();
        self_state.set_status(Some(UserStatus {
            emoji: "rocket".into(),
            text: "Shipping".into(),
            clear_after: 1,
            pause: false,
            expiration: Some(2_000_000_000),
            source: crate::status::StatusSource::Manual,
        }));
        let fired_in = fired.clone();
        let host_slot: Rc<RefCell<Option<gpui_kit::Entity<CardsHost>>>> =
            Rc::new(RefCell::new(None));
        let host_in = host_slot.clone();
        let win = cx.open_window(size(px(800.), px(1200.)), move |window, cx| {
            let host = cx.new(|_| CardsHost {
                fixtures,
                self_state,
                active_member: self_user,
                fired: fired_in,
            });
            *host_in.borrow_mut() = Some(host.clone());
            gpui_kit::base::Root::new(host, window, cx)
        });
        let host = host_slot.borrow_mut().take().expect("CardsHost");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        for (selector, expected) in [
            ("member-hover-status", "set_status"),
            ("link-hover-open", "link_open"),
            ("link-hover-copy", "link_copy"),
        ] {
            let pt = vcx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("hover card button {selector:?} must render"))
                .center();
            vcx.simulate_click(pt, gpui_kit::Modifiers::default());
            vcx.run_until_parked();
            assert!(
                fired.borrow().contains(&expected),
                "clicking {selector:?} must invoke {expected:?}, got {:?}",
                fired.borrow()
            );
        }

        // Peer card exposes Message; external verified bot and unknown-org cards render external badges and open profile.
        for (uid, expect_ext, expect_bot, expect_team, extra_btn) in [
            (
                peer,
                false,
                false,
                None,
                Some(("member-hover-message", "peer_msg")),
            ),
            (ext_bot, true, true, Some("Klarna"), None),
            (ext_unknown, true, false, None, None),
        ] {
            fired.borrow_mut().clear();
            vcx.update(|window, cx| {
                host.update(cx, |h, cx| {
                    let derived = derive(&h.fixtures, &h.self_state, &uid);
                    assert_eq!(derived.is_external, expect_ext);
                    assert_eq!(derived.is_bot, expect_bot);
                    assert_eq!(
                        derived.external_team.as_ref().map(|t| t.name.as_str()),
                        expect_team
                    );
                    h.active_member = uid.clone();
                    cx.notify();
                });
                let _ = window.draw(cx);
            });
            if let Some((selector, expected)) = extra_btn {
                let pt = vcx
                    .debug_bounds(selector)
                    .unwrap_or_else(|| panic!("{selector:?} must render"))
                    .center();
                vcx.simulate_click(pt, gpui_kit::Modifiers::default());
                vcx.run_until_parked();
                assert!(fired.borrow().contains(&expected));
            }
            let prof_pt = vcx
                .debug_bounds("member-hover-profile-link")
                .expect("member-hover-profile-link")
                .center();
            vcx.simulate_click(prof_pt, gpui_kit::Modifiers::default());
            vcx.run_until_parked();
            assert!(
                fired.borrow().contains(&"open_profile"),
                "clicking View full profile must fire open_profile callback; got {:?}",
                fired.borrow()
            );
        }
    }

    #[gpui_kit::gpui::test]
    fn hover_card_text_only_status_draws_no_emoji(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{AppContext as _, Context, IntoElement, Render, Window};
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let cases = [
            ("U0HC_EMOJI", Some(":books:"), "Reading", Some("books")),
            ("U0HC_TEXT_NONE", None, "In focus", None),
            ("U0HC_TEXT_EMPTY", Some(""), "Heads down", None),
            ("U0HC_TEXT_COLONS", Some("::"), "Deep work", None),
        ];
        let mut fixtures = crate::fixtures::load();
        for (id, emoji, text, _) in cases {
            fixtures.users_mut().push(User {
                id: UserId::from(id),
                name: id.to_ascii_lowercase(),
                profile: UserProfile {
                    status_emoji: emoji.map(str::to_owned),
                    status_text: Some(text.to_owned()),
                    ..Default::default()
                },
                ..Default::default()
            });
        }

        struct StatusCardHost {
            fixtures: Fixtures,
            self_state: SelfState,
            active_member: UserId,
        }
        impl Render for StatusCardHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let noop: CardAction = Rc::new(|_, _| {});
                let actions = CardActions {
                    open_profile: noop.clone(),
                    message: noop.clone(),
                    set_status: noop.clone(),
                    hovered: Rc::new(|_, _, _| {}),
                    dismiss: noop,
                };
                card(
                    &self.fixtures,
                    &self.self_state,
                    &self.active_member,
                    &actions,
                    cx,
                )
            }
        }

        let host_slot: Rc<RefCell<Option<gpui_kit::Entity<StatusCardHost>>>> =
            Rc::new(RefCell::new(None));
        let host_in = host_slot.clone();
        let initial = UserId::from(cases[0].0);
        let win = cx.open_window(size(px(500.), px(500.)), move |window, cx| {
            let host = cx.new(|_| StatusCardHost {
                fixtures,
                self_state: SelfState::default(),
                active_member: initial,
            });
            *host_in.borrow_mut() = Some(host.clone());
            gpui_kit::base::Root::new(host, window, cx)
        });
        let host = host_slot.borrow_mut().take().expect("StatusCardHost");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        for (id, _, text, expected_emoji) in cases {
            let uid = UserId::from(id);
            vcx.update(|window, cx| {
                host.update(cx, |h, cx| {
                    let derived = derive(&h.fixtures, &h.self_state, &uid);
                    let status = derived.status.expect("peer status must derive");
                    assert_eq!(status.text, text, "{id}");
                    assert_eq!(status.emoji, expected_emoji.unwrap_or(""), "{id}");
                    h.active_member = uid.clone();
                    cx.notify();
                });
                let _ = window.draw(cx);
            });
            let row = vcx
                .debug_bounds("member-hover-status-row")
                .unwrap_or_else(|| panic!("{id}: status row must render"));
            let text_bounds = vcx
                .debug_bounds("member-hover-status-text")
                .unwrap_or_else(|| panic!("{id}: status text must render"));
            let emoji_bounds = vcx.debug_bounds("member-hover-status-emoji");
            if expected_emoji.is_some() {
                assert!(
                    emoji_bounds.is_some(),
                    "{id}: status with emoji must render its emoji"
                );
                assert!(
                    text_bounds.origin.x > row.origin.x,
                    "{id}: status text must follow the rendered emoji"
                );
            } else {
                assert!(
                    emoji_bounds.is_none(),
                    "{id}: text-only status must draw no emoji (no literal \"::\")"
                );
                assert_eq!(
                    text_bounds.origin.x, row.origin.x,
                    "{id}: text-only status must start flush at the row's left edge with no emoji slot"
                );
            }
        }
    }

    #[gpui_kit::gpui::test]
    fn router_ignores_hover_events_from_secondary_windows(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{AppContext as _, Context, IntoElement, Render, Window};
        use std::cell::RefCell;
        use std::sync::Arc;

        struct EmptyView;
        impl Render for EmptyView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fixtures = crate::fixtures::load();
        let peer = fixtures
            .people()
            .find(|u| u.id != fixtures.self_user && !u.is_bot)
            .expect("peer user")
            .id
            .clone();

        let app_slot: Rc<RefCell<Option<Entity<Root>>>> = Rc::new(RefCell::new(None));
        let app_in = app_slot.clone();
        let primary = cx.open_window(size(px(800.), px(600.)), move |window, cx| {
            let app = Root::new(
                Arc::new(fixtures),
                crate::bridge::CoreBridge::offline(),
                window,
                cx,
            );
            init(&app, window, cx);
            *app_in.borrow_mut() = Some(app.clone());
            gpui_kit::base::Root::new(app, window, cx)
        });
        let app = app_slot.borrow_mut().take().expect("Root");

        let secondary = cx.open_window(size(px(400.), px(300.)), |window, cx| {
            let view = cx.new(|_| EmptyView);
            gpui_kit::base::Root::new(view, window, cx)
        });

        let profile_trigger = Trigger {
            key: SharedString::from("popout-mention"),
            user: peer,
            anchor: Bounds::default(),
        };
        let link_trigger = LinkTrigger {
            key: SharedString::from("popout-link"),
            url: SharedString::from("https://example.com/popout"),
            anchor: Bounds::default(),
            handler: None,
        };

        // Hover events originating in a secondary (pop-out) window must be ignored.
        secondary
            .update(cx, |_, window, cx| {
                entered(profile_trigger.clone(), window, cx);
                link_entered(link_trigger.clone(), window, cx);
            })
            .expect("update secondary window");
        cx.update(|cx| {
            assert_eq!(
                app.read(cx).hover_state_for_test(),
                (false, false, false, false),
                "secondary window hover events must not route to primary Router"
            );
        });

        // Hover events from the primary window route normally, and secondary leaves/dismisses
        // cannot clear them.
        primary
            .update(cx, |_, window, cx| {
                entered(profile_trigger.clone(), window, cx);
            })
            .expect("update primary window");
        cx.update(|cx| {
            assert_eq!(
                app.read(cx).hover_state_for_test(),
                (true, false, false, false)
            );
        });

        secondary
            .update(cx, |_, window, cx| {
                left(&profile_trigger.key, window, cx);
            })
            .expect("update secondary window");
        cx.update(|cx| {
            assert_eq!(
                app.read(cx).hover_state_for_test(),
                (true, false, false, false),
                "secondary window leave must not clear primary window hover trigger"
            );
        });

        primary
            .update(cx, |_, window, cx| {
                link_entered(link_trigger.clone(), window, cx);
            })
            .expect("update primary window");
        cx.update(|cx| {
            assert_eq!(
                app.read(cx).hover_state_for_test(),
                (false, false, true, false)
            );
        });

        secondary
            .update(cx, |_, window, cx| {
                link_left(&link_trigger.key, window, cx);
                link_dismiss(window, cx);
            })
            .expect("update secondary window");
        cx.update(|cx| {
            assert_eq!(
                app.read(cx).hover_state_for_test(),
                (false, false, true, false),
                "secondary window link_left/link_dismiss must not affect primary window"
            );
        });

        primary
            .update(cx, |_, window, cx| {
                link_left(&link_trigger.key, window, cx);
            })
            .expect("update primary window");
        cx.update(|cx| {
            assert_eq!(
                app.read(cx).hover_state_for_test(),
                (false, false, false, false)
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn router_skips_hover_card_dwell_while_actively_scrolling(cx: &mut gpui_kit::TestAppContext) {
        use std::cell::RefCell;
        use std::sync::Arc;

        crate::perf::reset_for_test();
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fixtures = crate::fixtures::load();
        let peer = fixtures
            .people()
            .find(|u| u.id != fixtures.self_user && !u.is_bot)
            .expect("peer user")
            .id
            .clone();

        let app_slot: Rc<RefCell<Option<Entity<Root>>>> = Rc::new(RefCell::new(None));
        let app_in = app_slot.clone();
        let primary = cx.open_window(size(px(800.), px(600.)), move |window, cx| {
            let app = Root::new(
                Arc::new(fixtures),
                crate::bridge::CoreBridge::offline(),
                window,
                cx,
            );
            init(&app, window, cx);
            *app_in.borrow_mut() = Some(app.clone());
            gpui_kit::base::Root::new(app, window, cx)
        });
        let app = app_slot.borrow_mut().take().expect("Root");

        let profile_trigger = Trigger {
            key: SharedString::from("scroll-mention"),
            user: peer,
            anchor: Bounds::default(),
        };
        let link_trigger = LinkTrigger {
            key: SharedString::from("scroll-link"),
            url: SharedString::from("https://example.com/scroll"),
            anchor: Bounds::default(),
            handler: None,
        };

        // Active scrolling skips starting hover-card dwell timers completely.
        crate::perf::record_scroll_activity();
        primary
            .update(cx, |_, window, cx| {
                entered(profile_trigger.clone(), window, cx);
                link_entered(link_trigger.clone(), window, cx);
            })
            .expect("update primary window");
        cx.update(|cx| {
            assert_eq!(
                app.read(cx).hover_state_for_test(),
                (false, false, false, false),
                "hover card enters must be skipped while actively scrolling"
            );
        });

        // Once scrolling settles, triggers arm normally.
        crate::perf::reset_for_test();
        primary
            .update(cx, |_, window, cx| {
                entered(profile_trigger, window, cx);
            })
            .expect("update primary window");
        cx.update(|cx| {
            assert_eq!(
                app.read(cx).hover_state_for_test(),
                (true, false, false, false),
                "hover card enter must arm normally once not scrolling"
            );
        });
        crate::perf::reset_for_test();
    }

    #[test]
    fn anchor_positioning_handles_right_edge_flip_and_negative_bounds_and_link_schemes() {
        let viewport = size(px(1000.), px(800.));

        // Near right edge (e.g. thread panel on right): flips to BottomRight / TopRight.
        let right_low = Bounds::new(point(px(850.), px(700.)), size(px(80.), px(20.)));
        let (anchor, pos) = anchor_for(&right_low, viewport);
        assert_eq!(anchor, Anchor::BottomRight);
        assert_eq!(pos, point(px(930.), px(696.)));

        let right_high = Bounds::new(point(px(850.), px(100.)), size(px(80.), px(20.)));
        let (anchor, pos) = anchor_for(&right_high, viewport);
        assert_eq!(anchor, Anchor::TopRight);
        assert_eq!(pos, point(px(930.), px(124.)));

        // Partially scrolled off top-left edge clamps inside viewport margin.
        let off_left = Bounds::new(point(px(-20.), px(-30.)), size(px(40.), px(20.)));
        let (anchor, pos) = anchor_for(&off_left, viewport);
        assert_eq!(anchor, Anchor::TopLeft);
        assert_eq!(pos, point(px(8.), px(8.)));

        // Narrow viewport where neither left-aligned nor right-aligned fits directly at trigger:
        // clamps left edge so the 340px card never clips past the right viewport margin.
        let narrow = size(px(500.), px(600.));
        let mid_narrow = Bounds::new(point(px(200.), px(100.)), size(px(100.), px(20.)));
        let (anchor, pos) = anchor_for(&mid_narrow, narrow);
        assert_eq!(anchor, Anchor::TopLeft);
        assert!(
            pos.x + px(CARD_WIDTH + VIEWPORT_MARGIN) <= narrow.width,
            "narrow viewport hover card must not clip past right edge: {pos:?}"
        );
        assert_eq!(pos.x, px(500. - CARD_WIDTH - VIEWPORT_MARGIN));

        let link_off_left = Bounds::new(point(px(-15.), px(-20.)), size(px(50.), px(10.)));
        let (anchor, pos) = link_anchor_for(&link_off_left);
        assert_eq!(anchor, Anchor::TopLeft);
        assert_eq!(pos, point(px(8.), px(8.)));

        // Safe vs blocked URL schemes for link hover card.
        for ok in [
            "https://example.com/a",
            "http://example.com/b",
            "mailto:dev@example.com",
            "slack://channel?id=C1",
        ] {
            assert!(is_safe_link_url(ok), "{ok} must be allowed");
        }
        for bad in [
            "",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "smb://evil/share",
            "data:text/html,hi",
            "https ://example.com",
            "https\t:javascript:alert(1)",
            "https:",
            "https://",
            "https://example.com\r\nfoo",
        ] {
            assert!(!is_safe_link_url(bad), "{bad} must be blocked");
        }
    }

    #[gpui_kit::gpui::test]
    fn hover_card_renders_status_expiry_deactivated_resolving_and_blocks_unsafe_link_open(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{AppContext as _, Context, IntoElement, Render, Window};
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fixtures = crate::fixtures::load();
        let active_exp = UserId::from("U0HC_EXP");
        let deactivated = UserId::from("U0HC_DEL");
        let unresolved = UserId::from("U0HC_MISSING");
        let future = crate::messages::now_secs() + 3_600;
        fixtures.users_mut().extend([
            User {
                id: active_exp.clone(),
                name: "exp_user".into(),
                real_name: Some("Expiry User".into()),
                tz_offset: Some(19_800),
                profile: UserProfile {
                    status_emoji: Some(":calendar:".into()),
                    status_text: Some("In a meeting".into()),
                    status_expiration: Some(future),
                    ..Default::default()
                },
                ..Default::default()
            },
            User {
                id: deactivated.clone(),
                name: "del_user".into(),
                real_name: Some("Deleted User".into()),
                deleted: true,
                tz_offset: Some(3_600),
                profile: UserProfile {
                    status_emoji: Some(":coffee:".into()),
                    status_text: Some("Stale".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        ]);

        struct ParityHost {
            fixtures: Fixtures,
            self_state: SelfState,
            member: UserId,
            url: SharedString,
        }
        impl Render for ParityHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let noop: CardAction = Rc::new(|_, _| {});
                let member_actions = CardActions {
                    open_profile: noop.clone(),
                    message: noop.clone(),
                    set_status: noop.clone(),
                    hovered: Rc::new(|_, _, _| {}),
                    dismiss: noop.clone(),
                };
                let link_actions = LinkCardActions {
                    open: noop.clone(),
                    copy: noop.clone(),
                    hovered: Rc::new(|_, _, _| {}),
                    dismiss: noop,
                };
                v_flex()
                    .gap_2()
                    .child(card(
                        &self.fixtures,
                        &self.self_state,
                        &self.member,
                        &member_actions,
                        cx,
                    ))
                    .child(link_card(&self.url, &link_actions, cx))
            }
        }

        let slot: Rc<RefCell<Option<Entity<ParityHost>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let initial_member = active_exp.clone();
        let win = cx.open_window(size(px(500.), px(700.)), move |window, cx| {
            let host = cx.new(|_| ParityHost {
                fixtures,
                self_state: SelfState::default(),
                member: initial_member,
                url: SharedString::from("javascript:alert(1)"),
            });
            *slot_in.borrow_mut() = Some(host.clone());
            gpui_kit::base::Root::new(host, window, cx)
        });
        let host = slot.borrow_mut().take().expect("ParityHost");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        // 1. Active user with future status expiration renders expiry + local time;
        //    unsafe `javascript:` link card blocks Open button while keeping Copy button.
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("member-hover-status-expiry").is_some());
        assert!(vcx.debug_bounds("member-hover-local-time").is_some());
        assert!(vcx.debug_bounds("member-hover-deactivated").is_none());
        assert!(
            vcx.debug_bounds("link-hover-open").is_none(),
            "unsafe javascript: scheme must not render Open link button"
        );
        assert!(vcx.debug_bounds("link-hover-blocked").is_some());
        assert!(vcx.debug_bounds("link-hover-copy").is_some());

        // 2. Deactivated user renders deactivated label and drops stale status/local time/Message.
        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.member = deactivated.clone();
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("member-hover-deactivated").is_some());
        assert!(vcx.debug_bounds("member-hover-status-row").is_none());
        assert!(vcx.debug_bounds("member-hover-local-time").is_none());
        assert!(vcx.debug_bounds("member-hover-message").is_none());

        // 3. Unresolved user renders resolving hint cleanly.
        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.member = unresolved.clone();
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("member-hover-resolving").is_some());
        assert!(vcx.debug_bounds("member-hover-message").is_none());
    }
}
