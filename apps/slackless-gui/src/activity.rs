//! The Activity page (the rail's Activity destination): Slack's own Activity inbox
//! (`activity.feed`, hydrated through `messages.list`), rendered full-width beside the rail
//! like the official app - a title, the All / DMs / Mentions / Threads tabs (client-side
//! filters over the loaded page), the Unreads toggle, day-grouped rows (avatar, author +
//! time, the message body through the shared mrkdwn renderer, a context line) with rose
//! unread pills and a hover action bar, newest first.
//!
//! Data: live mode asks the core for Slack's feed ([`slackless_core::Command::FetchActivity`],
//! answered by [`slackless_core::Event::ActivityView`]); the boot fetch fills the rail and
//! dock badges before the page is ever opened. Fixture mode (no session) derives the rows
//! from the workspace fixtures in the same layout:
//! - mentions: messages by others that @-mention the signed-in user; unread when newer than
//!   the conversation's `last_read`;
//! - reactions: the signed-in user's messages that others reacted to; the newest two unread;
//! - threads: threads the signed-in user started or replied in whose latest reply is by
//!   someone else; unread.
//!
//! `ActivityFeed::new(Arc<Fixtures>, &mut App) -> Entity<ActivityFeed>` emits
//! `ActivityEvent::Open { channel, thread_ts }` (thread rows open their thread),
//! `ActivityEvent::Mark { entries, read }` (the read toggles) and `ActivityEvent::Retry`.

use std::collections::HashSet;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FontWeight, Hsla, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};
use slackless_core::api::{ActivityEntry, ActivityFeed as SlackFeed, ActivityItem, ActivityKind};
use slackless_core::types::{ChannelId, Message, Ts, UserId};

use crate::avatars::{author_avatar, user_chip};
use crate::emoji;
use crate::fixtures::Fixtures;
use crate::messages::{day_label, list_stamp, memoized_preview, render_preview};
use crate::sidebar::mentions_user;

/// Rows kept beyond Slack's page are dropped (bounded memory; a page holds ~50 and the
/// fixture workspace fewer still).
const MAX_ITEMS: usize = 200;

/// Reaction items marked unread in fixture mode (the newest ones).
const UNREAD_REACTIONS: usize = 2;

/// Where a live fetch stands; the rows stay visible across refreshes, so the states only
/// matter before the first page lands.
#[derive(Default)]
enum Load {
    #[default]
    Idle,
    Loading,
    Failed(String),
}

/// The page's tabs; each filters the loaded page client-side (`F-SHELL-046`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Filter {
    All,
    Dms,
    Mentions,
    Threads,
    Reactions,
    Apps,
    Vips,
}

impl Filter {
    const ALL: [Filter; 7] = [
        Filter::All,
        Filter::Dms,
        Filter::Mentions,
        Filter::Threads,
        Filter::Reactions,
        Filter::Apps,
        Filter::Vips,
    ];

    fn label(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::Dms => "DMs",
            Filter::Mentions => "Mentions",
            Filter::Threads => "Threads",
            Filter::Reactions => "Reactions",
            Filter::Apps => "Apps",
            Filter::Vips => "VIPs",
        }
    }

    /// Whether a row of `kind` shows under this tab.
    fn admits(self, kind: ActivityKind) -> bool {
        matches!(
            (self, kind),
            (Filter::All | Filter::Vips, _)
                | (Filter::Dms, ActivityKind::Dm | ActivityKind::App)
                | (Filter::Mentions, ActivityKind::Mention)
                | (Filter::Threads, ActivityKind::Thread)
                | (Filter::Reactions, ActivityKind::Reaction)
                | (Filter::Apps, ActivityKind::App)
        )
    }
}

/// The context line under a row's body.
#[derive(Clone)]
enum RowContext {
    /// "@ Mention in # eng-order-public thread".
    Mention { label: String, thread: bool },
    /// "Thread in # channel".
    Thread { label: String },
    /// "Reacted {reaction chip} to: …".
    Reaction,
    /// "Direct message".
    Dm,
    /// "App".
    App,
    /// "# channel".
    Channel { label: String },
}

/// One row, live or fixture-derived; every field the page renders.
#[derive(Clone)]
struct Item {
    kind: ActivityKind,
    channel: ChannelId,
    /// Thread root, for thread rows (opens the thread panel).
    thread_ts: Option<Ts>,
    /// When the row's message happened (the stamp).
    ts: Ts,
    /// When the activity entry landed in the feed (sorting and day grouping).
    feed_ts: Ts,
    /// The `activity.markRead` handles; `None` for fixture rows (nothing to mark).
    entry: Option<ActivityEntry>,
    /// Who the row is about (the mentioning author, the reactor).
    actor: Option<UserId>,
    /// Display name when no profile resolves (fixture mode joins several names).
    actor_label: String,
    /// The reaction shortcode, for the context chip.
    reaction: Option<String>,
    context: RowContext,
    /// The body, as mrkdwn.
    text: String,
    unread: bool,
    /// The unread pill's count (0 renders a dot).
    count: u32,
    /// The message the row points at: the avatar/name source, and the live body.
    message: Option<Message>,
}

/// Stable per-row identity so rows sharing `(channel, ts, thread_ts)` (e.g. multiple reactions
/// on the same message, or a mention + thread reply) never collide on click or mark-read.
#[derive(Clone, PartialEq, Eq)]
struct ItemId {
    entry_key: Option<String>,
    kind: ActivityKind,
    channel: ChannelId,
    ts: Ts,
    thread_ts: Option<Ts>,
    actor: Option<UserId>,
    reaction: Option<String>,
}

impl Item {
    fn id(&self) -> ItemId {
        ItemId {
            entry_key: self.entry.as_ref().map(|e| e.key.clone()),
            kind: self.kind,
            channel: self.channel.clone(),
            ts: self.ts.clone(),
            thread_ts: self.thread_ts.clone(),
            actor: self.actor.clone(),
            reaction: self.reaction.clone(),
        }
    }

    /// The body text rendered for the row (live rows store it on `message.text`, fixture rows
    /// on `text`).
    fn body(&self) -> &str {
        self.message
            .as_ref()
            .filter(|message| !message.text.is_empty())
            .map_or(self.text.as_str(), |message| message.text.as_str())
    }

    /// The user responsible for this activity row. For reactions, `message.user` is the author of
    /// the reacted-to message (typically self), so the reactor (`self.actor`) must take priority.
    fn actor_user(&self) -> Option<&UserId> {
        if self.kind == ActivityKind::Reaction {
            self.actor.as_ref()
        } else {
            self.message
                .as_ref()
                .and_then(|message| message.user.as_ref())
                .or(self.actor.as_ref())
        }
    }
}

pub enum ActivityEvent {
    /// A row was clicked: open its conversation (its thread for thread rows).
    Open {
        channel: ChannelId,
        thread_ts: Option<Ts>,
    },
    /// A row's read state was toggled; live mode forwards this to the core.
    Mark {
        entries: Vec<ActivityEntry>,
        read: bool,
    },
    /// The error state's Retry: fetch the page again.
    Retry,
    /// Open the Activity feed in a standalone pop-out window (`F-SHELL-149`).
    PopOut,
}

pub struct ActivityFeed {
    fixtures: Arc<Fixtures>,
    items: Vec<Item>,
    filter: Filter,
    unreads_only: bool,
    vips: Vips,
    load: Load,
    /// Keyboard-selected visible row index (`Up` / `Down` / `Enter` in Activity).
    selected: Option<usize>,
}

impl EventEmitter<ActivityEvent> for ActivityFeed {}

impl ActivityFeed {
    pub fn new(fixtures: Arc<Fixtures>, cx: &mut App) -> Entity<ActivityFeed> {
        cx.new(|_| ActivityFeed {
            // Live mode starts empty (the boot fetch and the page's own fetch bring Slack's
            // rows); the fixture workspace derives its rows right away.
            items: if fixtures.sample {
                fixture_items(&fixtures)
            } else {
                Vec::new()
            },
            fixtures,
            filter: Filter::All,
            unreads_only: false,
            vips: Vips::default(),
            load: Load::Idle,
            selected: None,
        })
    }

    /// Update the configured VIP list used by the `VIPs` filter tab (`F-SHELL-061`).
    pub fn set_vip_users(&mut self, vip_users: String, cx: &mut Context<Self>) {
        let vips = Vips::parse(&vip_users);
        if self.vips != vips {
            self.vips = vips;
            self.clamp_selection();
            cx.notify();
        }
    }

    fn clamp_selection(&mut self) {
        let count = self.visible().len();
        self.selected = if count == 0 {
            None
        } else {
            self.selected.map(|pos| pos.min(count - 1))
        };
    }

    /// Snapshot of currently visible items for a popped-out Activity window (`F-SHELL-149`).
    pub fn snapshot_for_popout(&self) -> Vec<crate::popout::PopoutActivityRow> {
        self.visible()
            .into_iter()
            .map(|ix| {
                let item = &self.items[ix];
                let title = self.actor_name(item).to_string();
                let body_text = item.body();
                let body = match &item.reaction {
                    Some(emoji) if body_text.is_empty() => format!(":{emoji}:"),
                    Some(emoji) => format!(":{emoji}: {body_text}"),
                    None => body_text.to_owned(),
                };
                let place = self
                    .fixtures
                    .conversation(&item.channel)
                    .map(|c| self.fixtures.conversation_label(c))
                    .unwrap_or_else(|| item.channel.to_string());
                crate::popout::PopoutActivityRow {
                    channel: item.channel.clone(),
                    thread_ts: item.thread_ts.clone(),
                    title,
                    body,
                    context: format!("{place} · {}", list_stamp(&item.ts)),
                    unread: item.unread,
                }
            })
            .collect()
    }

    /// Move keyboard selection up or down across visible Activity items (`F-SHELL-276`).
    pub fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let vis = self.visible();
        if vis.is_empty() {
            self.selected = None;
            return;
        }
        let last = vis.len() - 1;
        let next = match self.selected.map(|pos| pos.min(last)) {
            Some(pos) if forward => (pos + 1).min(last),
            Some(pos) => pos.saturating_sub(1),
            None => 0,
        };
        self.selected = Some(next);
        cx.notify();
    }

    /// Open the currently keyboard-selected Activity item (`Enter`).
    pub fn open_selected(&mut self, cx: &mut Context<Self>) {
        let vis = self.visible();
        if vis.is_empty() {
            self.selected = None;
            return;
        }
        if let Some(pos) = self.selected.map(|pos| pos.min(vis.len() - 1))
            && let Some(&ix) = vis.get(pos)
        {
            self.open(ix, cx);
        }
    }

    /// Snapshot refresh: the fixture workspace rebuilds its rows; a live snapshot keeps
    /// Slack's feed and refreshes channel labels (e.g. once a newly-arrived group DM hydrates).
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        if self.fixtures.sample {
            self.items = fixture_items(&self.fixtures);
            self.clamp_selection();
        } else {
            for item in &mut self.items {
                match &mut item.context {
                    RowContext::Mention { label, .. }
                    | RowContext::Thread { label }
                    | RowContext::Channel { label } => {
                        *label = channel_label(&self.fixtures, &item.channel);
                    }
                    RowContext::Reaction | RowContext::Dm | RowContext::App => {}
                }
            }
        }
        cx.notify();
    }

    /// Drop cached live activity rows when switching to another workspace so the outgoing
    /// workspace's feed and unread badge never leak into the incoming workspace.
    pub fn clear_for_workspace(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        self.load = Load::Idle;
        self.selected = None;
        if self.fixtures.sample {
            self.items = fixture_items(&self.fixtures);
        } else {
            self.items.clear();
        }
        cx.notify();
    }

    /// A live fetch started; only the first page shows a loading state (refreshes keep the
    /// rows visible, while clearing any prior failure banner on Retry).
    pub fn start_loading(&mut self, cx: &mut Context<Self>) {
        if self.items.is_empty() {
            self.load = Load::Loading;
            cx.notify();
        } else if matches!(self.load, Load::Failed(_)) {
            self.load = Load::Idle;
            cx.notify();
        }
    }

    /// Slack's page landed ([`slackless_core::Event::ActivityView`]).
    pub fn show_remote(&mut self, feed: SlackFeed, cx: &mut Context<Self>) {
        self.items = feed
            .items
            .into_iter()
            .map(|item| from_remote(item, &self.fixtures))
            .collect();
        // Sort newest-first by feed timestamp (so fresh reactions on older messages surface at the
        // top instead of getting buried or truncated), breaking ties by message timestamp.
        self.items
            .sort_by(|a, b| b.feed_ts.cmp(&a.feed_ts).then_with(|| b.ts.cmp(&a.ts)));
        self.items.truncate(MAX_ITEMS);
        self.load = Load::Idle;
        self.clamp_selection();
        cx.notify();
    }

    /// A live fetch failed; the rows stay and the error shows until Retry.
    pub fn show_error(&mut self, text: &str, cx: &mut Context<Self>) {
        self.load = Load::Failed(text.to_owned());
        cx.notify();
    }

    /// Unread rows across every tab (the rail and dock badges).
    pub fn unread_count(&self) -> u32 {
        self.items.iter().filter(|item| item.unread).count() as u32
    }

    /// The rows the current tab and Unreads toggle show, in `items` order.
    fn visible(&self) -> Vec<usize> {
        let mut rows = visible(&self.items, self.filter, self.unreads_only);
        if self.filter == Filter::Vips {
            rows.retain(|&ix| {
                let item = &self.items[ix];
                item.actor_user()
                    .is_some_and(|user| self.vips.includes(user, &self.fixtures))
            });
        }
        rows
    }

    fn item_index(&self, target: &ItemId) -> Option<usize> {
        if let Some(key) = &target.entry_key {
            return self
                .items
                .iter()
                .position(|item| item.entry.as_ref().is_some_and(|e| e.key == *key));
        }
        self.items.iter().position(|item| item.id() == *target)
    }

    fn toggle_read_by_id(&mut self, target: &ItemId, cx: &mut Context<Self>) {
        if let Some(ix) = self.item_index(target) {
            self.toggle_read(ix, cx);
        }
    }

    fn open_by_id(&mut self, target: &ItemId, cx: &mut Context<Self>) {
        if let Some(ix) = self.item_index(target) {
            self.open(ix, cx);
        }
    }

    fn toggle_read(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(item) = self.items.get_mut(ix) else {
            return;
        };
        item.unread = !item.unread;
        let read = !item.unread;
        if let Some(entry) = item.entry.clone() {
            cx.emit(ActivityEvent::Mark {
                entries: vec![entry],
                read,
            });
        }
        self.clamp_selection();
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn toggle_read_for_test(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.toggle_read(ix, cx);
    }

    fn open(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(item) = self.items.get_mut(ix) else {
            return;
        };
        let was_unread = item.unread;
        item.unread = false;
        let channel = item.channel.clone();
        let thread_ts = item.thread_ts.clone();
        if was_unread && let Some(entry) = item.entry.clone() {
            cx.emit(ActivityEvent::Mark {
                entries: vec![entry],
                read: true,
            });
        }
        cx.emit(ActivityEvent::Open { channel, thread_ts });
        self.clamp_selection();
        cx.notify();
    }

    /// The row's display name: for reactions, the reactor's label/profile; otherwise the bot's
    /// label, the author's profile, the actor, or the fixture-provided label.
    fn actor_name<'a>(&'a self, item: &'a Item) -> SharedString {
        if item.kind == ActivityKind::Reaction {
            if !item.actor_label.is_empty() {
                return SharedString::from(item.actor_label.clone());
            }
            if let Some(user) = item.actor.as_ref() {
                return SharedString::from(self.fixtures.user_name(user).to_owned());
            }
            return SharedString::from(String::new());
        }
        if let Some(name) = item.message.as_ref().and_then(|m| m.username.as_deref())
            && !name.is_empty()
        {
            return SharedString::from(name.to_owned());
        }
        if let Some(user) = item.actor_user() {
            return SharedString::from(self.fixtures.user_name(user).to_owned());
        }
        SharedString::from(item.actor_label.clone())
    }

    /// Row `ix` of the feed; `is_selected` draws the keyboard selection.
    fn row(
        &self,
        ix: usize,
        is_selected: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let item = &self.items[ix];
        let theme = cx.theme();
        let (dim, hover, fg, border) = (
            theme.muted_foreground,
            theme.accent,
            theme.foreground,
            theme.border,
        );
        let unread = item.unread;
        let name = self.actor_name(item);
        let avatar_key = item
            .actor
            .as_ref()
            .map(|user| user.as_str().to_owned())
            .unwrap_or_else(|| item.channel.to_string());
        let fallback = Message::default();
        let avatar = if item.kind == ActivityKind::Reaction {
            if let Some(actor) = item.actor.as_ref() {
                user_chip(&self.fixtures, actor, 36.)
            } else {
                author_avatar(&self.fixtures, &fallback, &avatar_key, &name, 36.)
            }
        } else {
            author_avatar(
                &self.fixtures,
                item.message.as_ref().unwrap_or(&fallback),
                &avatar_key,
                &name,
                36.,
            )
        };
        let body = item.body();
        let row_id = item.id();
        let group = SharedString::from(format!("activity-group-{ix}"));
        let ring = cx.theme().ring;
        h_flex()
            .id(("activity-row", ix))
            .group(group.clone())
            .items_start()
            .gap_3()
            .px_4()
            .py_2()
            // Slack separates the items with hairlines.
            .border_b_1()
            .border_color(border)
            .when(is_selected, |row| {
                row.bg(hover).border_l_2().border_color(ring)
            })
            .cursor_pointer()
            .hover(|row| row.bg(hover))
            .child(avatar)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_baseline()
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(if unread {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .child(name),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(dim)
                                    .child(list_stamp(&item.ts)),
                            ),
                    )
                    // Slack shows the first two lines of the message.
                    .child(
                        div()
                            .min_w_0()
                            .line_clamp(2)
                            // Inline link chips split the paragraph, so cap the height as well.
                            .max_h(px(40.))
                            .overflow_hidden()
                            .child(render_preview(
                                &memoized_preview(body, &self.fixtures, cx),
                                fg,
                                format!("activity-{ix}"),
                                cx,
                            )),
                    )
                    .child(context_line(item, dim, cx)),
            )
            .child(self.row_edge(ix, unread, cx))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_by_id(&row_id, cx);
            }))
    }

    /// The row's right edge: the unread pill (or dot) and the hover action bar.
    fn row_edge(&self, ix: usize, unread: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let (badge_bg, badge_fg) = crate::theme::mention_badge(cx);
        // Slack counts an unread item as at least one; read items never show the unread pill.
        let item = &self.items[ix];
        let row_id = item.id();
        let count = unread_badge_count(unread, item.count);
        v_flex()
            .flex_none()
            .items_end()
            .gap_1()
            .child(div().mt_1().when(count > 0, |pill| {
                pill.min_w(px(18.))
                    .h(px(18.))
                    .px_1()
                    .rounded_full()
                    .bg(badge_bg)
                    .text_color(badge_fg)
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(count.to_string())
            }))
            .child(
                div()
                    .opacity(0.)
                    .group_hover(SharedString::from(format!("activity-group-{ix}")), |el| {
                        el.opacity(1.)
                    })
                    .child(
                        Button::new(("activity-read", ix))
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(if unread {
                                IconName::Check
                            } else {
                                IconName::Dot
                            })
                            .tooltip(if unread {
                                "Mark as read"
                            } else {
                                "Mark as unread"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_read_by_id(&row_id, cx);
                            })),
                    ),
            )
    }

    fn tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (fg, dim, accent, border) = (
            theme.foreground,
            theme.muted_foreground,
            theme.accent,
            theme.border,
        );
        let (badge_bg, _) = crate::theme::mention_badge(cx);
        h_flex()
            .gap_1()
            .px_2()
            .border_b_1()
            .border_color(border)
            .children(Filter::ALL.map(|filter| {
                let active = filter == self.filter;
                h_flex()
                    .id(SharedString::from(format!(
                        "activity-tab-{}",
                        filter.label()
                    )))
                    .items_center()
                    .gap_1p5()
                    .px_3()
                    .py_2()
                    .text_sm()
                    .cursor_pointer()
                    .text_color(if active { fg } else { dim })
                    .border_b_2()
                    .border_color(if active { accent } else { border })
                    .hover(|tab| tab.text_color(fg))
                    .child(filter.label())
                    .when(filter == Filter::All && self.unread_count() > 0, |tab| {
                        tab.child(div().size(px(6.)).rounded_full().bg(badge_bg))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.filter = filter;
                        this.selected = None;
                        cx.notify();
                    }))
            }))
    }

    /// The toolbar row under the tabs; of Slack's select / filter / search controls only
    /// the Unreads toggle does something real here, so it is the only one rendered.
    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (fg, dim, border) = (theme.foreground, theme.muted_foreground, theme.border);
        let on = self.unreads_only;
        h_flex().gap_2().px_4().py_2().child(
            h_flex()
                .id("activity-unreads")
                .items_center()
                .gap_1p5()
                .px_2p5()
                .py_1()
                .rounded_md()
                .text_sm()
                .cursor_pointer()
                .border_1()
                .border_color(if on { fg } else { border })
                .text_color(if on { fg } else { dim })
                .when(on, |chip| chip.bg(theme.accent.opacity(0.35)))
                .child(Icon::new(IconName::Inbox).size(px(14.)))
                .child("Unreads")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.unreads_only = !this.unreads_only;
                    this.selected = None;
                    cx.notify();
                })),
        )
    }
}

impl Render for ActivityFeed {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (fg, dim, border) = (theme.foreground, theme.muted_foreground, theme.border);
        let visible = self.visible();
        let selected = self.selected.and_then(|pos| visible.get(pos).copied());
        let rows: Vec<(String, Vec<usize>)> = day_groups(&self.items, &visible);
        let empty = rows.is_empty();
        let page = v_flex()
            .id("activity-page")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .py_2()
            .children(rows.iter().map(|(label, group)| {
                v_flex()
                    .child(
                        div()
                            .px_4()
                            .pt_3()
                            .pb_1()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(dim)
                            .child(label.clone()),
                    )
                    .children(
                        group
                            .iter()
                            .map(|&ix| self.row(ix, selected == Some(ix), cx)),
                    )
            }));
        let page = match &self.load {
            Load::Loading if empty => page.child(
                v_flex()
                    .items_center()
                    .gap_2()
                    .p_6()
                    .text_color(dim)
                    .child("Loading…"),
            ),
            Load::Failed(text) => page.child(
                h_flex()
                    .id("activity-error")
                    .mx_4()
                    .my_2()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .text_color(dim)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(format!("Could not load the activity feed: {text}")),
                    )
                    .child(
                        Button::new("activity-retry")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::RotateCw)
                            .tooltip("Try again")
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.emit(ActivityEvent::Retry);
                                this.start_loading(cx);
                            })),
                    ),
            ),
            _ => page,
        };

        v_flex()
            .size_full()
            .text_color(fg)
            .text_sm()
            .child(
                h_flex()
                    .px_4()
                    .pt_4()
                    .pb_1()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::BOLD)
                            .child("Activity"),
                    )
                    .child(
                        Button::new("activity-popout")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::ExternalLink)
                            .tooltip("Open Activity in new window")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ActivityEvent::PopOut))),
                    ),
            )
            .child(self.tabs(cx))
            .child(self.toolbar(cx))
            .child(page.when(empty && matches!(self.load, Load::Idle), |list| {
                list.child(
                    v_flex()
                        .items_center()
                        .gap_2()
                        .p_6()
                        .text_color(dim)
                        .child(
                            Icon::new(IconName::CircleCheck)
                                .text_color(dim)
                                .size(px(28.)),
                        )
                        .child("You're all caught up"),
                )
            }))
    }
}

/// The context line under a row's body, Slack's wording per kind.
fn context_line(item: &Item, dim: Hsla, cx: &App) -> impl IntoElement {
    let row = h_flex().items_center().gap_1().text_xs().text_color(dim);
    match &item.context {
        RowContext::Mention { label, thread } => row.child(format!(
            "@ Mention in {label}{}",
            thread.then_some(" thread").unwrap_or_default()
        )),
        RowContext::Thread { label } => row.child(format!("Thread in {label}")),
        RowContext::Reaction => {
            let glyph = item
                .reaction
                .as_deref()
                .and_then(emoji::glyph)
                .map(str::to_owned)
                .or_else(|| item.reaction.clone().map(|name| format!(":{name}:")))
                .unwrap_or_default();
            row.child("Reacted")
                .child(
                    div()
                        .px_1p5()
                        .rounded_md()
                        .bg(cx.theme().accent.opacity(0.4))
                        .child(glyph),
                )
                .child("to your message")
        }
        RowContext::Dm => row.child("Direct message"),
        RowContext::App => row.child("App"),
        RowContext::Channel { label } => row.child(label.clone()),
    }
}

/// Effective unread pill count for a row: at least 1 when unread, always 0 when read.
fn unread_badge_count(unread: bool, item_count: u32) -> u32 {
    if unread { item_count.max(1) } else { 0 }
}

/// The VIP colleagues the VIPs tab keeps rows by (`F-SHELL-061`): ids, handles or display
/// names, one per comma or line, `@` optional, any case. Parsed once when the preference
/// changes, not per row and frame.
#[derive(Default, PartialEq)]
struct Vips(HashSet<String>);

impl Vips {
    fn parse(list: &str) -> Self {
        Self(
            list.split([',', '\n'])
                .map(|entry| entry.trim().trim_start_matches('@').to_lowercase())
                .filter(|entry| !entry.is_empty())
                .collect(),
        )
    }

    /// Whether `user` is on the list, by id, handle or display name.
    fn includes(&self, user: &UserId, fixtures: &Fixtures) -> bool {
        let profile = fixtures.user(user);
        [
            Some(user.as_str()),
            profile.map(|profile| profile.name.as_str()),
            profile.map(|profile| profile.display_name()),
        ]
        .into_iter()
        .flatten()
        .any(|name| self.0.contains(&name.to_lowercase()))
    }
}

/// The rows the tab and Unreads toggle show, in `items` order.
fn visible(items: &[Item], filter: Filter, unreads_only: bool) -> Vec<usize> {
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| filter.admits(item.kind) && (!unreads_only || item.unread))
        .map(|(ix, _)| ix)
        .collect()
}

/// Groups the visible rows under day headers, newest first: each `(label, rows)` pair is one
/// day of the page.
fn day_groups(items: &[Item], visible: &[usize]) -> Vec<(String, Vec<usize>)> {
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for &ix in visible {
        let label = day_label(&items[ix].feed_ts);
        match groups.last_mut() {
            Some((known, rows)) if *known == label => rows.push(ix),
            _ => groups.push((label, vec![ix])),
        }
    }
    groups
}

/// A conversation's sidebar label, or its id when the snapshot does not know it yet.
fn channel_label(fixtures: &Fixtures, channel: &ChannelId) -> String {
    fixtures
        .conversation(channel)
        .map(|conversation| fixtures.conversation_label(conversation))
        .unwrap_or_else(|| channel.to_string())
}

/// One of Slack's rows, ready to render.
fn from_remote(item: ActivityItem, fixtures: &Fixtures) -> Item {
    let label = channel_label(fixtures, &item.channel);
    let context = match item.kind {
        ActivityKind::Mention => RowContext::Mention {
            label,
            thread: item.thread_ts.is_some(),
        },
        ActivityKind::Thread => RowContext::Thread { label },
        ActivityKind::Reaction => RowContext::Reaction,
        ActivityKind::Dm => RowContext::Dm,
        ActivityKind::App => RowContext::App,
        ActivityKind::Channel | ActivityKind::Unknown => RowContext::Channel { label },
    };
    let reaction = item.reaction.as_ref().map(|reaction| reaction.name.clone());
    let entry = (!item.key.is_empty()).then(|| item.entry());
    let feed_ts = if item.feed_ts.as_str().is_empty() {
        item.ts.clone()
    } else {
        item.feed_ts
    };
    Item {
        kind: item.kind,
        channel: item.channel,
        thread_ts: item.thread_ts,
        ts: item.ts,
        feed_ts,
        entry,
        actor: item.actor,
        actor_label: String::new(),
        reaction,
        context,
        text: String::new(),
        unread: item.unread,
        count: item.count,
        message: item.message,
    }
}

/// Derives the fixture rows (see the module docs).
fn fixture_items(fixtures: &Fixtures) -> Vec<Item> {
    let me = &fixtures.self_user;
    let name = |message: &Message| {
        message
            .user
            .as_ref()
            .map(|user| fixtures.user_name(user).to_owned())
            .unwrap_or_default()
    };
    let mut items = Vec::new();
    let conversations = fixtures.channels.iter().chain(&fixtures.dms);

    let mut reactions = Vec::new();
    for conversation in conversations {
        let label = fixtures.conversation_label(conversation);
        let history = fixtures
            .messages
            .get(&conversation.id)
            .into_iter()
            .flatten();
        for message in history {
            let from_me = message.user.as_ref() == Some(me);
            if !from_me && mentions_user(message, me) {
                let unread = fixtures
                    .last_read(&conversation.id)
                    .is_none_or(|read| message.ts > *read);
                items.push(Item {
                    kind: ActivityKind::Mention,
                    channel: conversation.id.clone(),
                    thread_ts: None,
                    ts: message.ts.clone(),
                    feed_ts: message.ts.clone(),
                    entry: None,
                    actor: message.user.clone(),
                    actor_label: name(message),
                    reaction: None,
                    context: RowContext::Mention {
                        label: label.clone(),
                        thread: false,
                    },
                    text: fixtures.preview(message),
                    unread,
                    count: 0,
                    message: Some(message.clone()),
                });
            }
            let reactors: Vec<&UserId> = message
                .reactions
                .iter()
                .flat_map(|reaction| reaction.users.iter())
                .filter(|user| **user != *me)
                .collect();
            if from_me && !reactors.is_empty() {
                let newest = message
                    .reactions
                    .iter()
                    .rev()
                    .find(|reaction| reaction.users.iter().any(|u| *u != *me))
                    .map(|reaction| reaction.name.as_str())
                    .unwrap_or("");
                let mut names: Vec<String> = Vec::new();
                for user in &reactors {
                    let reactor = fixtures.user_name(user).to_owned();
                    if !names.contains(&reactor) {
                        names.push(reactor);
                    }
                }
                reactions.push(Item {
                    kind: ActivityKind::Reaction,
                    channel: conversation.id.clone(),
                    thread_ts: None,
                    ts: message.ts.clone(),
                    feed_ts: message.ts.clone(),
                    entry: None,
                    actor: reactors.first().map(|user| (*user).clone()),
                    actor_label: names.join(", "),
                    reaction: Some(newest.to_owned()),
                    context: RowContext::Reaction,
                    text: fixtures.preview(message),
                    unread: false,
                    count: 0,
                    message: Some(message.clone()),
                });
            }
        }
    }
    reactions.sort_by(|a, b| b.ts.cmp(&a.ts));
    for item in reactions.iter_mut().take(UNREAD_REACTIONS) {
        item.unread = true;
    }
    items.extend(reactions);

    for ((channel, root_ts), replies) in &fixtures.threads {
        let root = fixtures
            .messages
            .get(channel)
            .and_then(|history| history.iter().find(|message| message.ts == *root_ts));
        let involved = root.is_some_and(|root| root.user.as_ref() == Some(me))
            || replies.iter().any(|reply| reply.user.as_ref() == Some(me));
        let Some(latest) = replies.iter().max_by(|a, b| a.ts.cmp(&b.ts)) else {
            continue;
        };
        if !involved || latest.user.as_ref() == Some(me) {
            continue;
        }
        let label = channel_label(fixtures, channel);
        items.push(Item {
            kind: ActivityKind::Thread,
            channel: channel.clone(),
            thread_ts: Some(root_ts.clone()),
            ts: latest.ts.clone(),
            feed_ts: latest.ts.clone(),
            entry: None,
            actor: latest.user.clone(),
            actor_label: name(latest),
            reaction: None,
            context: RowContext::Thread { label },
            text: fixtures.preview(latest),
            unread: true,
            count: 0,
            message: Some(latest.clone()),
        });
    }
    items.sort_by(|a, b| b.ts.cmp(&a.ts));
    items.truncate(MAX_ITEMS);
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(kind: ActivityKind, ts: &str, unread: bool) -> Item {
        Item {
            kind,
            channel: ChannelId::from("C1"),
            thread_ts: None,
            ts: Ts::from(ts),
            feed_ts: Ts::from(ts),
            entry: None,
            actor: None,
            actor_label: String::new(),
            reaction: None,
            context: RowContext::Dm,
            text: String::new(),
            unread,
            count: 0,
            message: None,
        }
    }

    /// 2026-11-19 and 2026-11-20, mid-day UTC (two calendar days in every local zone a
    /// test runner plausibly uses).
    const DAY_ONE: &str = "1795089600.000100";
    const DAY_ONE_LATER: &str = "1795093200.000200";
    const DAY_TWO: &str = "1795176000.000300";

    #[test]
    fn tabs_and_unreads_filter_the_rows() {
        let items = vec![
            item(ActivityKind::Mention, DAY_ONE, true),
            item(ActivityKind::Dm, DAY_ONE_LATER, false),
            item(ActivityKind::App, DAY_TWO, true),
            item(ActivityKind::Thread, DAY_TWO, false),
            item(ActivityKind::Reaction, DAY_TWO, false),
            item(ActivityKind::Channel, DAY_TWO, false),
        ];
        let rows = |filter, unreads_only| {
            visible(&items, filter, unreads_only)
                .into_iter()
                .map(|ix| items[ix].kind)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            rows(Filter::All, false),
            vec![
                ActivityKind::Mention,
                ActivityKind::Dm,
                ActivityKind::App,
                ActivityKind::Thread,
                ActivityKind::Reaction,
                ActivityKind::Channel,
            ]
        );
        assert_eq!(
            rows(Filter::Dms, false),
            vec![ActivityKind::Dm, ActivityKind::App],
            "app DMs fold into the DMs tab"
        );
        assert_eq!(rows(Filter::Mentions, false), vec![ActivityKind::Mention]);
        assert_eq!(rows(Filter::Threads, false), vec![ActivityKind::Thread]);
        // Reactions and channel activity only show under All.
        assert_eq!(rows(Filter::Dms, true), vec![ActivityKind::App]);
        assert_eq!(
            rows(Filter::All, true),
            vec![ActivityKind::Mention, ActivityKind::App],
            "the Unreads toggle keeps only unread rows"
        );
    }

    /// The VIPs tab's list names colleagues by id, handle or display name in any case, `@`
    /// optional, one per comma or line; blank entries name nobody.
    #[test]
    fn vips_match_ids_handles_and_display_names_in_any_case() {
        let mut fixtures = crate::fixtures::load();
        fixtures.users_mut().push(slackless_core::types::User {
            id: UserId::from("U0GRACE"),
            name: "grace".to_owned(),
            profile: slackless_core::types::Profile {
                display_name: Some("Grace Hopper".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        });
        let vips = Vips::parse("@SAM, u0bob\n grace hopper ,, @");
        for (user, listed) in [
            ("U0ME", true),
            ("U0BOB", true),
            ("U0GRACE", true),
            ("U0CARA", false),
            ("U0NOBODY", false),
        ] {
            assert_eq!(
                vips.includes(&UserId::from(user), &fixtures),
                listed,
                "{user}"
            );
        }
        assert!(!Vips::parse(" , ").includes(&UserId::from("U0ME"), &fixtures));
    }

    #[test]
    fn rows_group_under_day_headers_in_order() {
        let items = vec![
            item(ActivityKind::Dm, DAY_TWO, false),
            item(ActivityKind::Mention, DAY_ONE_LATER, false),
            item(ActivityKind::Reaction, DAY_ONE, false),
        ];
        let visible = visible(&items, Filter::All, false);
        let groups = day_groups(&items, &visible);
        assert_eq!(groups.len(), 2, "two calendar days");
        assert_eq!(groups[0].1, vec![0], "the newest day first");
        assert_eq!(groups[1].1, vec![1, 2], "same-day rows share a header");
    }

    #[test]
    fn vips_handle_non_ascii_and_unread_badge_clears_when_read() {
        let mut fixtures = crate::fixtures::load();
        fixtures.users_mut().push(slackless_core::types::User {
            id: UserId::from("U0ASA"),
            name: "asa".to_owned(),
            profile: slackless_core::types::Profile {
                display_name: Some("Åsa Lind".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        });
        let vips = Vips::parse("åsa lind");
        assert!(vips.includes(&UserId::from("U0ASA"), &fixtures));
        assert_eq!(unread_badge_count(true, 0), 1);
        assert_eq!(unread_badge_count(true, 3), 3);
        assert_eq!(unread_badge_count(false, 3), 0);
        assert_eq!(unread_badge_count(false, 1), 0);
    }

    #[gpui::test]
    fn live_activity_reactions_popout_dedup_sorting_and_selection_invariants(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut fixtures = crate::fixtures::load();
        fixtures.sample = false;
        let me = fixtures.self_user.clone();
        let alice = UserId::from("U0TEST_ALICE");
        let bob = UserId::from("U0TEST_BOB");
        fixtures.users_mut().push(slackless_core::types::User {
            id: alice.clone(),
            name: "alice_test".to_owned(),
            real_name: Some("Alice".to_owned()),
            profile: slackless_core::types::Profile {
                display_name: Some("Alice".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        });
        fixtures.users_mut().push(slackless_core::types::User {
            id: bob.clone(),
            name: "bob_test".to_owned(),
            real_name: Some("Bob".to_owned()),
            profile: slackless_core::types::Profile {
                display_name: Some("Bob".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        });

        let feed = cx.update(|cx| ActivityFeed::new(Arc::new(fixtures), cx));
        let marked = std::rc::Rc::new(std::cell::RefCell::new(Vec::<(String, bool)>::new()));
        let marked_sub = marked.clone();
        cx.update(|cx| {
            cx.subscribe(&feed, move |_, event, _| {
                if let ActivityEvent::Mark { entries, read } = event {
                    for e in entries {
                        marked_sub.borrow_mut().push((e.key.clone(), *read));
                    }
                }
            })
            .detach();
        });

        let c1 = ChannelId::from("C0GEN");
        let remote = SlackFeed {
            items: vec![
                // Older message reacted to recently -> feed_ts is newest, so it must sort first.
                ActivityItem {
                    kind: ActivityKind::Reaction,
                    unread: true,
                    feed_ts: Ts::from("1795176500.000100"),
                    key: "react-alice".into(),
                    channel: c1.clone(),
                    thread_ts: None,
                    ts: Ts::from(DAY_ONE),
                    actor: Some(alice.clone()),
                    reaction: Some(slackless_core::api::ActivityReaction {
                        name: "thumbsup".into(),
                        user: Some(alice.clone()),
                    }),
                    count: 1,
                    message: Some(Message {
                        ts: Ts::from(DAY_ONE),
                        user: Some(me.clone()),
                        text: "my ship announcement".into(),
                        ..Default::default()
                    }),
                },
                // Second reaction on the EXACT same (channel, ts, thread_ts) by a different actor.
                ActivityItem {
                    kind: ActivityKind::Reaction,
                    unread: true,
                    feed_ts: Ts::from("1795176400.000100"),
                    key: "react-bob".into(),
                    channel: c1.clone(),
                    thread_ts: None,
                    ts: Ts::from(DAY_ONE),
                    actor: Some(bob.clone()),
                    reaction: Some(slackless_core::api::ActivityReaction {
                        name: "tada".into(),
                        user: Some(bob.clone()),
                    }),
                    count: 1,
                    message: Some(Message {
                        ts: Ts::from(DAY_ONE),
                        user: Some(me.clone()),
                        text: "my ship announcement".into(),
                        ..Default::default()
                    }),
                },
                // Mention with older feed_ts than the fresh reaction above.
                ActivityItem {
                    kind: ActivityKind::Mention,
                    unread: false,
                    feed_ts: Ts::from(DAY_ONE_LATER),
                    key: "mention-bob".into(),
                    channel: c1.clone(),
                    thread_ts: None,
                    ts: Ts::from(DAY_ONE_LATER),
                    actor: Some(bob.clone()),
                    reaction: None,
                    count: 0,
                    message: Some(Message {
                        ts: Ts::from(DAY_ONE_LATER),
                        user: Some(bob.clone()),
                        text: "ping <@U0ME>".into(),
                        ..Default::default()
                    }),
                },
            ],
            next_cursor: None,
        };

        feed.update(cx, |f, cx| {
            f.show_remote(remote, cx);
            // Sorted by feed_ts descending (fresh reaction on old message first).
            assert_eq!(f.items[0].entry.as_ref().unwrap().key, "react-alice");
            assert_eq!(f.items[1].entry.as_ref().unwrap().key, "react-bob");
            assert_eq!(f.items[2].entry.as_ref().unwrap().key, "mention-bob");

            // Reaction row names the reactor ("Alice"), NOT self ("Sam").
            assert_eq!(f.actor_name(&f.items[0]), "Alice");
            assert_eq!(f.actor_name(&f.items[1]), "Bob");

            // VIP filter evaluates reaction against reactor (Alice), NOT message.user (self).
            f.set_vip_users("alice".into(), cx);
            f.filter = Filter::Vips;
            assert_eq!(f.visible(), vec![0]);

            // Popout snapshot includes hydrated live message text, not empty `item.text`.
            f.filter = Filter::All;
            let popout = f.snapshot_for_popout();
            assert_eq!(popout[0].title, "Alice");
            assert_eq!(popout[0].body, ":thumbsup: my ship announcement");
            assert_eq!(popout[2].body, "ping <@U0ME>");

            // Duplicate (channel, ts, thread_ts) items resolve to their exact row by entry.key.
            let bob_id = f.items[1].id();
            f.toggle_read_by_id(&bob_id, cx);
            assert!(f.items[0].unread, "alice reaction must stay unread");
            assert!(!f.items[1].unread, "bob reaction must toggle to read");
            assert_eq!(unread_badge_count(f.items[1].unread, f.items[1].count), 0);

            // Selection clamps cleanly when list shrinks under filter/unreads changes.
            f.selected = Some(2);
            f.unreads_only = true;
            f.step(false, cx);
            assert_eq!(f.selected, Some(0));

            // Retry (`start_loading`) clears Load::Failed even when items are non-empty.
            f.show_error("timeout", cx);
            assert!(matches!(f.load, Load::Failed(_)));
            f.start_loading(cx);
            assert!(matches!(f.load, Load::Idle));
        });

        assert_eq!(
            *marked.borrow(),
            vec![("react-bob".to_owned(), true)],
            "Mark event must carry bob's exact entry key"
        );
    }
}
