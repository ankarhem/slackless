//! Cmd+K quick switcher (mounted in a gpui-kit dialog by the root): a filter field over every
//! joined channel and DM. Typing filters by name (prefix matches first), Up/Down move the
//! selection, Enter or a click opens the conversation.
//!
//! `QuickSwitcher::new(Arc<Fixtures>, &mut Window, &mut App) -> Entity<QuickSwitcher>`
//! `QuickSwitcher::open(&mut self, &mut Window, &mut Context<Self>)` (reset + focus)
//! emits `SwitcherEvent::Open(ChannelId)`

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Enter, Escape, InputEvent, MoveDown, MoveUp, TextareaState};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, px,
};
use slackless_core::api::EdgeSearchResults;
use slackless_core::types::{ChannelId, Conversation, ConversationKind, User, UserId};

use crate::avatars::{conversation_avatar, user_chip};
use crate::fixtures::Fixtures;

/// Most rows listed at once.
const MAX_ROWS: usize = 12;

pub enum SwitcherEvent {
    Open(ChannelId),
    /// An unjoined channel returned by remote Edge search; open/preview it in the workspace.
    OpenRemoteChannel(Box<Conversation>),
    /// A colleague with no open DM yet; the root opens or creates the DM.
    OpenUser(UserId),
    /// Ask the live backend for remote `edgeapi` people & channel matches.
    SearchRemote(String),
    /// The highlighted or hovered switcher row points at a joined conversation; speculatively
    /// warm its local history & author avatars before Enter/click lands.
    Prefetch(ChannelId),
}

#[derive(Clone)]
enum Target {
    Channel(ChannelId),
    RemoteChannel(Box<Conversation>),
    User(UserId),
    RemoteUser(Box<User>),
}

/// What a [`Candidate`] opens, by id or position, so listing every candidate copies no
/// conversation or person.
enum Pick {
    Conversation(ChannelId),
    /// An unjoined channel of the snapshot's directory.
    Directory(usize),
    Person(UserId),
    RemoteChannel(usize),
    RemoteUser(usize),
}

/// A conversation or person the filter can match, lowercased once.
struct Candidate {
    pick: Pick,
    label: String,
    /// `label` lowercased: what rows of one match quality and frecency sort by.
    sort_key: String,
    /// Where the matched name starts in `sort_key` (past a channel's "# ").
    name_at: usize,
    /// A person's handle, lowercased: they match by it too.
    handle: Option<String>,
    /// Conversations, people, unjoined channels, remote people: the order of rows that tie.
    group: u8,
    /// A remote Edge result, listed even when only Slack matched it.
    remote: bool,
}

impl Candidate {
    fn new(pick: Pick, label: String, handle: Option<&str>, group: u8, remote: bool) -> Self {
        let sort_key = label.to_lowercase();
        let name_at = sort_key.len() - sort_key.trim_start_matches("# ").len();
        Self {
            pick,
            label,
            sort_key,
            name_at,
            handle: handle.map(str::to_lowercase),
            group,
            remote,
        }
    }
}

pub struct QuickSwitcher {
    fixtures: Arc<Fixtures>,
    input: Entity<TextareaState>,
    query: String,
    selected: usize,
    /// What the filter matches in `fixtures`, built on the first match after a snapshot.
    candidates: Option<Rc<[Candidate]>>,
    /// The rows for the current query, ranked once per change of query, snapshot, frecency or
    /// remote results.
    rows: Option<Rc<[(Target, String)]>>,
    /// Recently visited conversation ids (newest first) for frecency ordering.
    recent: Vec<ChannelId>,
    /// Visit count per conversation id for frecency tie-breaking.
    visits: HashMap<ChannelId, u32>,
    /// Remote Edge search matches for `remote_query`.
    remote_query: String,
    remote_channels: Vec<Conversation>,
    remote_users: Vec<User>,
    remote_debounce: Option<Task<()>>,
    prefetch_debounce: Option<Task<()>>,
    last_prefetched: Option<ChannelId>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SwitcherEvent> for QuickSwitcher {}

impl QuickSwitcher {
    pub fn new(
        fixtures: Arc<Fixtures>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<QuickSwitcher> {
        cx.new(|cx| {
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder("Where would you like to go?")
                    .auto_grow(1, 1)
            });
            let subscriptions = vec![cx.subscribe_in(
                &input,
                window,
                |this: &mut QuickSwitcher, input, event: &InputEvent, _, cx| match event {
                    InputEvent::Change => {
                        this.set_query(input.read(cx).value().trim().to_lowercase());
                        this.schedule_remote_search(cx);
                        this.schedule_selected_prefetch(cx);
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => this.confirm(cx),
                    _ => {}
                },
            )];
            QuickSwitcher {
                fixtures,
                input,
                query: String::new(),
                selected: 0,
                candidates: None,
                rows: None,
                recent: Vec::new(),
                visits: HashMap::new(),
                remote_query: String::new(),
                remote_channels: Vec::new(),
                remote_users: Vec::new(),
                remote_debounce: None,
                prefetch_debounce: None,
                last_prefetched: None,
                _subscriptions: subscriptions,
            }
        })
    }

    /// Live refresh: match the query against the conversations in `fixtures`.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        self.candidates = None;
        self.rows = None;
        cx.notify();
    }

    /// Supply the workspace's recent conversation order and visit counts for frecency ranking.
    pub fn set_frecency(
        &mut self,
        recent: Vec<ChannelId>,
        visits: HashMap<ChannelId, u32>,
        cx: &mut Context<Self>,
    ) {
        self.recent = recent;
        self.visits = visits;
        self.rows = None;
        cx.notify();
    }

    /// Receive remote Edge API results for `query`.
    pub fn set_remote_results(
        &mut self,
        query: &str,
        results: EdgeSearchResults,
        cx: &mut Context<Self>,
    ) {
        if query.trim().to_lowercase() != self.query {
            return;
        }
        self.remote_query = self.query.clone();
        self.remote_channels = results.channels;
        self.remote_users = results.users;
        self.rows = None;
        cx.notify();
    }

    /// Filter by `query` (lowercased), from the first row.
    fn set_query(&mut self, query: String) {
        self.query = query;
        self.selected = 0;
        self.rows = None;
    }

    /// Clear the filter and focus the field; call when the dialog opens.
    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_query(String::new());
        self.remote_query.clear();
        self.remote_channels.clear();
        self.remote_users.clear();
        self.remote_debounce = None;
        self.prefetch_debounce = None;
        self.last_prefetched = None;
        self.input.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus_handle(cx).focus(window, cx);
        });
        self.schedule_selected_prefetch(cx);
        cx.notify();
    }

    /// Debounce speculative history prefetch (60ms) for the currently highlighted channel row.
    fn schedule_selected_prefetch(&mut self, cx: &mut Context<Self>) {
        if self.fixtures.sample {
            self.prefetch_debounce = None;
            return;
        }
        let matches = self.matches();
        let idx = self.clamped_selected(matches.len());
        match matches.get(idx) {
            Some((Target::Channel(channel), _)) => {
                self.schedule_channel_prefetch(channel.clone(), cx)
            }
            _ => self.prefetch_debounce = None,
        }
    }

    fn schedule_channel_prefetch(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        if self.fixtures.sample || self.last_prefetched.as_ref() == Some(&channel) {
            self.prefetch_debounce = None;
            return;
        }
        self.prefetch_debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(60))
                .await;
            let _ = this.update(cx, |switcher, cx| {
                switcher.prefetch_debounce = None;
                switcher.last_prefetched = Some(channel.clone());
                cx.emit(SwitcherEvent::Prefetch(channel));
            });
        }));
    }

    fn schedule_remote_search(&mut self, cx: &mut Context<Self>) {
        if self.fixtures.sample {
            self.remote_debounce = None;
            return;
        }
        let query = self.query.clone();
        if query.chars().count() < 2 {
            self.remote_debounce = None;
            self.remote_query.clear();
            self.remote_channels.clear();
            self.remote_users.clear();
            return;
        }
        self.remote_debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            let _ = this.update(cx, |switcher, cx| {
                if switcher.query == query {
                    cx.emit(SwitcherEvent::SearchRemote(query));
                }
            });
        }));
    }

    /// Frecency bonus for `channel`: combines recency position in `self.recent` with visit count.
    fn frecency_score(&self, channel: &ChannelId) -> u32 {
        let recency = self
            .recent
            .iter()
            .position(|c| c == channel)
            .map(|pos| 100u32.saturating_sub((pos as u32) * 5))
            .unwrap_or(0);
        let freq = self.visits.get(channel).copied().unwrap_or(0).min(50) * 4;
        recency + freq
    }

    /// The rows for the current query (see [`Self::rank`]), ranked once per change of query,
    /// snapshot, frecency or remote results however often the switcher draws.
    fn matches(&mut self) -> Rc<[(Target, String)]> {
        if let Some(rows) = &self.rows {
            return Rc::clone(rows);
        }
        let rows: Rc<[(Target, String)]> = self.rank().into();
        self.rows = Some(Rc::clone(&rows));
        rows
    }

    /// Conversations and colleagues matching the filter, ranked by match quality (exact > prefix >
    /// word prefix > substring) and frecency, merging live remote Edge results for unjoined
    /// channels and colleagues not yet in local fixtures. Only the [`MAX_ROWS`] shown are sorted.
    fn rank(&mut self) -> Vec<(Target, String)> {
        let fixtures = Arc::clone(&self.fixtures);
        let local = Rc::clone(
            self.candidates
                .get_or_insert_with(|| candidates(&fixtures).into()),
        );
        let q = self.query.as_str();
        let remote = if !q.is_empty() && self.remote_query == q {
            self.remote_candidates()
        } else {
            Vec::new()
        };
        // (match tier, reverse frecency, group, sort key, position): unique, so ties keep the
        // order candidates were listed in.
        type Rank<'a> = (u8, u32, u8, &'a str, usize);
        let mut scored: Vec<(Rank<'_>, &Candidate)> = local
            .iter()
            .chain(&remote)
            .enumerate()
            .filter(|(_, c)| !q.is_empty() || c.group != 2)
            .filter_map(|(ix, c)| {
                let name_tier = match_tier(q, &c.sort_key[c.name_at..]);
                let handle_tier = c.handle.as_deref().and_then(|handle| match_tier(q, handle));
                let tier = match (name_tier, handle_tier) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                }
                .or_else(|| c.remote.then_some(3))?;
                let frecency = match &c.pick {
                    Pick::Conversation(id) => u32::MAX - self.frecency_score(id),
                    _ => u32::MAX,
                };
                Some(((tier, frecency, c.group, c.sort_key.as_str(), ix), c))
            })
            .collect();
        if scored.len() > MAX_ROWS {
            scored.select_nth_unstable_by(MAX_ROWS - 1, |a, b| a.0.cmp(&b.0));
            scored.truncate(MAX_ROWS);
        }
        scored.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        scored
            .into_iter()
            .filter_map(|(_, c)| Some((self.target(&c.pick)?, c.label.clone())))
            .collect()
    }

    /// The remote Edge results for the current query that the snapshot does not hold.
    fn remote_candidates(&self) -> Vec<Candidate> {
        let mut seen = HashSet::new();
        let channels = (self.remote_channels.iter().enumerate())
            .filter(|(_, c)| {
                !c.is_archived && self.fixtures.conversation(&c.id).is_none() && seen.insert(&c.id)
            })
            .map(|(ix, c)| {
                let label = c
                    .name
                    .as_deref()
                    .map(|n| format!("# {n}"))
                    .unwrap_or_else(|| c.id.to_string());
                Candidate::new(Pick::RemoteChannel(ix), label, None, 2, true)
            });
        let with_dm = |u: &User| {
            self.fixtures
                .dms
                .iter()
                .any(|dm| dm.user.as_ref() == Some(&u.id))
        };
        let mut seen_users = HashSet::new();
        let people = (self.remote_users.iter().enumerate())
            .filter(|(_, u)| {
                !u.deleted
                    && !with_dm(u)
                    && self.fixtures.user(&u.id).is_none()
                    && seen_users.insert(&u.id)
            })
            .map(|(ix, u)| {
                let name = self.fixtures.name_of(u).to_owned();
                Candidate::new(Pick::RemoteUser(ix), name, Some(u.name.as_str()), 3, true)
            });
        channels.chain(people).collect()
    }

    /// What `pick` opens.
    fn target(&self, pick: &Pick) -> Option<Target> {
        Some(match pick {
            Pick::Conversation(id) => Target::Channel(id.clone()),
            Pick::Directory(ix) => {
                Target::RemoteChannel(Box::new(self.fixtures.directory.get(*ix)?.clone()))
            }
            Pick::Person(id) => Target::User(id.clone()),
            Pick::RemoteChannel(ix) => {
                Target::RemoteChannel(Box::new(self.remote_channels.get(*ix)?.clone()))
            }
            Pick::RemoteUser(ix) => {
                Target::RemoteUser(Box::new(self.remote_users.get(*ix)?.clone()))
            }
        })
    }

    fn clamped_selected(&self, count: usize) -> usize {
        self.selected.min(count.saturating_sub(1))
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        let matches = self.matches();
        let idx = self.clamped_selected(matches.len());
        let Some((target, _)) = matches.get(idx).cloned() else {
            return;
        };
        match target {
            Target::Channel(channel) => cx.emit(SwitcherEvent::Open(channel)),
            Target::RemoteChannel(channel) => cx.emit(SwitcherEvent::OpenRemoteChannel(channel)),
            Target::User(user) => cx.emit(SwitcherEvent::OpenUser(user)),
            Target::RemoteUser(user) => cx.emit(SwitcherEvent::OpenUser(user.id)),
        }
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.matches().len();
        if count == 0 {
            self.selected = 0;
            return;
        }
        let cur = self.clamped_selected(count);
        self.selected = if delta >= 0 {
            (cur + 1) % count
        } else {
            (cur + count - 1) % count
        };
        self.schedule_selected_prefetch(cx);
        cx.notify();
    }

    fn on_up(&mut self, _: &MoveUp, _: &mut Window, cx: &mut Context<Self>) {
        self.step(-1, cx);
        cx.stop_propagation();
    }

    fn on_down(&mut self, _: &MoveDown, _: &mut Window, cx: &mut Context<Self>) {
        self.step(1, cx);
        cx.stop_propagation();
    }

    fn on_enter(&mut self, _: &Enter, _: &mut Window, cx: &mut Context<Self>) {
        self.confirm(cx);
        cx.stop_propagation();
    }

    fn on_escape(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        window.close_dialog(cx);
        cx.stop_propagation();
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "down" => self.step(1, cx),
            "up" => self.step(-1, cx),
            "enter" => self.confirm(cx),
            "escape" => window.close_dialog(cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

/// Everything a query can match in `fixtures`: its conversations, the people without a DM
/// and the unjoined channels it lists.
fn candidates(fixtures: &Fixtures) -> Vec<Candidate> {
    let with_dm: HashSet<&UserId> = (fixtures.dms.iter())
        .filter_map(|dm| dm.user.as_ref())
        .collect();
    let conversations = fixtures.dms.iter().chain(&fixtures.channels);
    let known: HashSet<&ChannelId> = conversations.clone().map(|c| &c.id).collect();
    let mut all: Vec<Candidate> = conversations
        .map(|c| {
            let label = fixtures.conversation_label(c);
            Candidate::new(Pick::Conversation(c.id.clone()), label, None, 0, false)
        })
        .collect();
    all.extend(
        (fixtures.directory.iter().enumerate())
            .filter(|(_, c)| !c.is_archived && !known.contains(&c.id))
            .map(|(ix, c)| {
                let label = fixtures.conversation_label(c);
                Candidate::new(Pick::Directory(ix), label, None, 2, false)
            }),
    );
    all.extend(
        fixtures
            .people()
            .filter(|u| !u.deleted && !with_dm.contains(&u.id))
            .map(|u| {
                let name = if u.id == fixtures.self_user {
                    format!("{} (you)", fixtures.name_of(u))
                } else {
                    fixtures.name_of(u).to_owned()
                };
                Candidate::new(
                    Pick::Person(u.id.clone()),
                    name,
                    Some(u.name.as_str()),
                    1,
                    false,
                )
            }),
    );
    all
}

/// How well lowercased `key` matches `query`: exact, prefix, word prefix, substring; an empty
/// query matches everything.
fn match_tier(query: &str, key: &str) -> Option<u8> {
    if query.is_empty() || key == query {
        Some(0)
    } else if key.starts_with(query) {
        Some(1)
    } else if key
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word.starts_with(query))
    {
        Some(2)
    } else if key.contains(query) {
        Some(3)
    } else {
        None
    }
}

impl Render for QuickSwitcher {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, hover, active, active_fg, popover) = (
            theme.muted_foreground,
            theme.accent,
            theme.sidebar_accent,
            theme.sidebar_accent_foreground,
            theme.popover,
        );
        let matches = self.matches();
        let selected = self.selected.min(matches.len().saturating_sub(1));

        let rows: Vec<_> = matches
            .iter()
            .enumerate()
            .map(|(ix, (target, label))| {
                let on = ix == selected;
                let (leading, kind) = match target {
                    Target::Channel(channel) => {
                        let conversation = self.fixtures.conversation(channel);
                        let icon = match conversation.map(|c| c.kind()) {
                            Some(ConversationKind::PrivateChannel) => div()
                                .size(px(20.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(IconName::Lock)
                                        .text_color(if on { active_fg } else { muted })
                                        .size(px(14.)),
                                ),
                            Some(ConversationKind::PublicChannel) => div()
                                .size(px(20.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(IconName::Hash)
                                        .text_color(if on { active_fg } else { muted })
                                        .size(px(14.)),
                                ),
                            _ => conversation
                                .map(|c| {
                                    conversation_avatar(
                                        &self.fixtures,
                                        c,
                                        20.,
                                        if on { active } else { popover },
                                        cx,
                                    )
                                })
                                .unwrap_or_else(div),
                        };
                        let kind = match conversation.map(|c| c.kind()) {
                            Some(ConversationKind::Im) => "Direct message",
                            Some(ConversationKind::Mpim) => "Group DM",
                            _ => "Channel",
                        };
                        (icon, kind)
                    }
                    Target::RemoteChannel(conv) => {
                        let icon = if conv.is_private {
                            IconName::Lock
                        } else {
                            IconName::Hash
                        };
                        let glyph = div()
                            .size(px(20.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(icon)
                                    .text_color(if on { active_fg } else { muted })
                                    .size(px(14.)),
                            );
                        let kind = if conv.is_member {
                            "Channel"
                        } else {
                            "Channel · Not joined"
                        };
                        (glyph, kind)
                    }
                    Target::User(user) => {
                        let kind = if *user == self.fixtures.self_user {
                            "Direct message"
                        } else {
                            "Person"
                        };
                        (user_chip(&self.fixtures, user, 20.), kind)
                    }
                    Target::RemoteUser(user) => (
                        crate::avatars::user_object_chip(user, self.fixtures.name_of(user), 20.),
                        "Person",
                    ),
                };
                let target_clone = target.clone();
                let hover_channel = match target {
                    Target::Channel(ch) => Some(ch.clone()),
                    _ => None,
                };
                h_flex()
                    .id(("switcher-row", ix))
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .when(on, |row| row.bg(active).text_color(active_fg))
                    .when(!on, |row| row.hover(|el| el.bg(hover)))
                    .when_some(hover_channel, |row, ch| {
                        row.on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                            if *hovered {
                                this.schedule_channel_prefetch(ch.clone(), cx);
                            }
                        }))
                    })
                    .child(leading)
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(label.trim_start_matches("# ").to_owned()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if on { active_fg } else { muted })
                            .child(kind),
                    )
                    .on_click(cx.listener(move |_, _, _, cx| match &target_clone {
                        Target::Channel(channel) => cx.emit(SwitcherEvent::Open(channel.clone())),
                        Target::RemoteChannel(channel) => {
                            cx.emit(SwitcherEvent::OpenRemoteChannel(channel.clone()))
                        }
                        Target::User(user) => cx.emit(SwitcherEvent::OpenUser(user.clone())),
                        Target::RemoteUser(user) => {
                            cx.emit(SwitcherEvent::OpenUser(user.id.clone()))
                        }
                    }))
            })
            .collect();

        let empty = rows.is_empty().then(|| {
            div()
                .px_3()
                .py_4()
                .text_sm()
                .text_color(muted)
                .child("No conversations match.")
        });

        v_flex()
            .id("quick-switcher")
            .w_full()
            .gap_2()
            // Capture the focused input's MoveUp/MoveDown/Enter/Escape actions before
            // TextareaState consumes them (GPUI dispatches keybound actions ahead of
            // capture_key_down).
            .capture_action(cx.listener(Self::on_up))
            .capture_action(cx.listener(Self::on_down))
            .capture_action(cx.listener(Self::on_enter))
            .capture_action(cx.listener(Self::on_escape))
            .capture_key_down(cx.listener(Self::on_key))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_1p5()
                    .child(
                        crate::preferences::search_input_box(&self.input, cx)
                            .flex_1()
                            .min_w_0(),
                    )
                    .child(
                        Button::new("switcher-close")
                            .ghost()
                            .with_size(Size::Small)
                            .icon(IconName::X)
                            .tooltip("Close (Esc)")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
            .child(v_flex().gap_0p5().children(rows).children(empty))
            .child(div().pt_1().text_xs().text_color(muted).child(
                "\u{2191}\u{2193} to navigate \u{b7} \u{21B5} to open \u{b7} esc to dismiss",
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::gpui;

    #[gpui::test]
    fn quick_switcher_ranks_by_match_tier_frecency_and_merges_remote(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fixtures = crate::fixtures::load();
        fixtures.channels = vec![
            Conversation {
                id: ChannelId::from("C_SUB"),
                name: Some("my-eng-team".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C_PRE"),
                name: Some("engineering".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C_EXACT"),
                name: Some("eng".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C_MID"),
                name: Some("strength".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
        ];
        fixtures.dms.clear();
        fixtures.directory.clear();
        fixtures.users_mut().clear();

        let fixtures = Arc::new(fixtures);
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let entity = QuickSwitcher::new(fixtures.clone(), window, cx);
            *slot.borrow_mut() = Some(entity.clone());
            gpui_kit::component::Root::new(entity, window, cx)
        });
        let switcher = mounted.borrow_mut().take().unwrap();

        let channel_ids = |s: &mut QuickSwitcher| -> Vec<String> {
            (s.matches().iter())
                .filter_map(|(t, _)| match t {
                    Target::Channel(id) => Some(id.to_string()),
                    _ => None,
                })
                .collect()
        };

        // An empty query orders by frecency (recency + visit count) once it arrives.
        switcher.update(cx, |s, cx| {
            assert_eq!(
                channel_ids(s)[0],
                "C_EXACT",
                "alphabetical without frecency"
            );
            s.set_frecency(
                vec![ChannelId::from("C_MID"), ChannelId::from("C_SUB")],
                HashMap::from([(ChannelId::from("C_SUB"), 20)]),
                cx,
            );
            let ids = channel_ids(s);
            assert_eq!(ids[0], "C_SUB"); // 95 + 80 = 175 > 100
            assert_eq!(ids[1], "C_MID");
        });

        // Query "eng" ranks exact > prefix > word-prefix > substring.
        switcher.update(cx, |s, _| {
            s.set_query("eng".into());
            assert_eq!(channel_ids(s), ["C_EXACT", "C_PRE", "C_SUB", "C_MID"]);
        });

        // Merging remote results deduplicates known channels and ignores stale queries.
        switcher.update(cx, |s, cx| {
            s.set_remote_results(
                "stale",
                EdgeSearchResults {
                    channels: vec![Conversation {
                        id: ChannelId::from("C_STALE"),
                        name: Some("eng-stale".into()),
                        ..Default::default()
                    }],
                    users: Vec::new(),
                },
                cx,
            );
            s.set_remote_results(
                "eng",
                EdgeSearchResults {
                    channels: vec![
                        Conversation {
                            id: ChannelId::from("C_EXACT"),
                            name: Some("eng".into()),
                            ..Default::default()
                        },
                        Conversation {
                            id: ChannelId::from("C_REMOTE"),
                            name: Some("eng-remote".into()),
                            ..Default::default()
                        },
                    ],
                    users: Vec::new(),
                },
                cx,
            );
            let labels: Vec<String> = s.matches().iter().map(|(_, l)| l.clone()).collect();
            assert!(labels.iter().any(|l| l == "# eng-remote"));
            assert!(!labels.iter().any(|l| l == "# eng-stale"));
            assert_eq!(labels.iter().filter(|l| *l == "# eng").count(), 1);
        });

        // A new snapshot's conversations match at once.
        switcher.update(cx, |s, cx| {
            let mut next = s.fixtures.with_counts(HashMap::new());
            next.channels.push(Conversation {
                id: ChannelId::from("C_NEW"),
                name: Some("eng-new".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            });
            s.set_fixtures(Arc::new(next), cx);
            assert!(channel_ids(s).iter().any(|id| id == "C_NEW"));
        });
    }

    #[gpui::test]
    fn quick_switcher_clamps_selection_ranks_best_handle_tier_and_dedups_remote_users(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut fixtures = crate::fixtures::load();
        fixtures.sample = false;
        fixtures.channels = vec![
            Conversation {
                id: ChannelId::from("C_TOP"),
                name: Some("topic-bot".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C_CAFE"),
                name: Some("café-lounge".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
        ];
        fixtures.dms.clear();
        fixtures.directory = vec![Conversation {
            id: ChannelId::from("C_DIR"),
            name: Some("unjoined-dir".into()),
            is_channel: true,
            is_member: false,
            ..Default::default()
        }];
        fixtures.users_mut().clear();
        fixtures.users_mut().push(User {
            id: UserId::from("U_CHRIS"),
            name: "top".into(),
            profile: slackless_core::types::Profile {
                display_name: Some("Christopher".into()),
                ..Default::default()
            },
            ..Default::default()
        });

        cx.update(gpui_kit::init);
        let fixtures = Arc::new(fixtures);
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let entity = QuickSwitcher::new(fixtures.clone(), window, cx);
            *slot.borrow_mut() = Some(entity.clone());
            gpui_kit::component::Root::new(entity, window, cx)
        });
        let switcher = mounted.borrow_mut().take().unwrap();

        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let opened_sub = opened.clone();
        cx.update(|_, cx| {
            cx.subscribe(&switcher, move |_, event, _| match event {
                SwitcherEvent::Open(ch) => opened_sub.borrow_mut().push(format!("ch:{ch}")),
                SwitcherEvent::OpenUser(u) => opened_sub.borrow_mut().push(format!("u:{u}")),
                SwitcherEvent::OpenRemoteChannel(c) => {
                    opened_sub.borrow_mut().push(format!("rch:{}", c.id))
                }
                SwitcherEvent::SearchRemote(_) | SwitcherEvent::Prefetch(_) => {}
            })
            .detach();
        });

        switcher.update(cx, |s, cx| {
            // Empty query hides unjoined directory channels (`group == 2`).
            assert!(
                s.matches()
                    .iter()
                    .all(|(t, _)| !matches!(t, Target::RemoteChannel(_)))
            );

            // Query "top": Christopher has exact handle "top" (tier 0), which must beat
            // substring display-name match (tier 3) and outrank prefix channel "topic-bot" (tier 1).
            s.set_query("top".into());
            let top_matches = s.matches();
            assert!(
                matches!(&top_matches[0].0, Target::User(u) if u.as_str() == "U_CHRIS"),
                "exact handle match must beat prefix channel match: {:?}",
                top_matches.iter().map(|(_, l)| l).collect::<Vec<_>>()
            );

            // Duplicate remote users are deduplicated, deleted ones excluded.
            let remote_u = User {
                id: UserId::from("U_REM"),
                name: "topper".into(),
                profile: slackless_core::types::Profile {
                    display_name: Some("Topper".into()),
                    ..Default::default()
                },
                ..Default::default()
            };
            let deleted_u = User {
                id: UserId::from("U_DEL"),
                name: "topdel".into(),
                deleted: true,
                ..Default::default()
            };
            s.set_remote_results(
                "top",
                EdgeSearchResults {
                    channels: Vec::new(),
                    users: vec![remote_u.clone(), remote_u, deleted_u],
                },
                cx,
            );
            let rem_count = s
                .matches()
                .iter()
                .filter(|(t, _)| matches!(t, Target::RemoteUser(u) if u.id.as_str() == "U_REM"))
                .count();
            assert_eq!(rem_count, 1);
            assert!(
                s.matches()
                    .iter()
                    .all(|(t, _)| !matches!(t, Target::RemoteUser(u) if u.id.as_str() == "U_DEL"))
            );

            // Shrinking results while `selected` is past the end must still confirm the clamped
            // visibly highlighted last row instead of silently doing nothing.
            s.selected = 10;
            s.set_fixtures(Arc::clone(&s.fixtures), cx);
            s.confirm(cx);

            // Non-empty UTF-8 query matches multi-byte channel name without panicking.
            s.set_query("café".into());
            assert!(
                s.matches()
                    .iter()
                    .any(|(t, _)| matches!(t, Target::Channel(c) if c.as_str() == "C_CAFE"))
            );
            // Non-empty query surfaces unjoined directory channels.
            s.set_query("unjoined".into());
            assert!(
                s.matches().iter().any(
                    |(t, _)| matches!(t, Target::RemoteChannel(c) if c.id.as_str() == "C_DIR")
                )
            );
        });

        assert_eq!(
            opened.borrow().len(),
            1,
            "clamped confirm must emit Open for the last visible row"
        );
    }

    #[gpui::test]
    fn quick_switcher_emits_debounced_prefetch_for_highlighted_live_channel(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let fx = Arc::new(fx);
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let entity = QuickSwitcher::new(fx.clone(), window, cx);
            *slot.borrow_mut() = Some(entity.clone());
            gpui_kit::component::Root::new(entity, window, cx)
        });
        let switcher = mounted.borrow_mut().take().unwrap();
        let prefetched = std::rc::Rc::new(std::cell::RefCell::new(Vec::<ChannelId>::new()));
        let prefetched_sub = prefetched.clone();
        cx.update(|_, cx| {
            cx.subscribe(&switcher, move |_, event, _| {
                if let SwitcherEvent::Prefetch(ch) = event {
                    prefetched_sub.borrow_mut().push(ch.clone());
                }
            })
            .detach();
        });

        let c_first = ChannelId::from("C_FIRST");
        let c_second = ChannelId::from("C_SECOND");
        switcher.update(cx, |s, cx| {
            // Rapidly switching hover cancels the first timer so only the final channel emits.
            s.schedule_channel_prefetch(c_first.clone(), cx);
            s.schedule_channel_prefetch(c_second.clone(), cx);
        });
        cx.executor().advance_clock(Duration::from_millis(80));
        cx.run_until_parked();
        assert_eq!(*prefetched.borrow(), vec![c_second.clone()]);

        // Repeating the exact same channel is deduplicated via `last_prefetched`.
        switcher.update(cx, |s, cx| {
            s.schedule_channel_prefetch(c_second, cx);
        });
        cx.executor().advance_clock(Duration::from_millis(80));
        cx.run_until_parked();
        assert_eq!(prefetched.borrow().len(), 1);
    }

    #[gpui::test]
    fn quick_switcher_keyboard_navigation_moves_selection_confirms_and_dismisses_dialog(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fixtures = crate::fixtures::load();
        fixtures.channels = vec![
            Conversation {
                id: ChannelId::from("C_ALPHA"),
                name: Some("alpha".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C_BETA"),
                name: Some("beta".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C_GAMMA"),
                name: Some("gamma".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
        ];
        fixtures.dms.clear();
        fixtures.directory.clear();
        fixtures.users_mut().clear();

        let fixtures = Arc::new(fixtures);
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let switcher = QuickSwitcher::new(fixtures.clone(), window, cx);
            *slot.borrow_mut() = Some(switcher);
            let host = cx.new(|_| gpui::Empty);
            gpui_kit::component::Root::new(host, window, cx)
        });
        let switcher = mounted.borrow_mut().take().unwrap();
        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::<ChannelId>::new()));
        let opened_sub = opened.clone();
        cx.update(|window, cx| {
            cx.subscribe(&switcher, move |_, event, _| {
                if let SwitcherEvent::Open(ch) = event {
                    opened_sub.borrow_mut().push(ch.clone());
                }
            })
            .detach();
            let switcher_in_dialog = switcher.clone();
            window.open_dialog(cx, move |dialog, _, _| {
                dialog
                    .w(px(560.))
                    .close_button(false)
                    .overlay_closable(true)
                    .child(switcher_in_dialog.clone())
            });
            switcher.update(cx, |s, cx| s.open(window, cx));
            let _ = window.draw(cx);
        });

        // Focused filter input: Down / Up must step and wrap selection through GPUI's real
        // keybinding -> action dispatch path (not be eaten by TextareaState).
        assert_eq!(switcher.read_with(cx, |s, _| s.selected), 0);
        cx.simulate_keystrokes("down");
        assert_eq!(switcher.read_with(cx, |s, _| s.selected), 1);
        cx.simulate_keystrokes("down");
        assert_eq!(switcher.read_with(cx, |s, _| s.selected), 2);
        cx.simulate_keystrokes("down");
        assert_eq!(switcher.read_with(cx, |s, _| s.selected), 0);
        cx.simulate_keystrokes("up");
        assert_eq!(switcher.read_with(cx, |s, _| s.selected), 2);
        cx.simulate_keystrokes("up");
        assert_eq!(switcher.read_with(cx, |s, _| s.selected), 1);

        // Enter confirms the highlighted row (#beta) exactly once.
        cx.simulate_keystrokes("enter");
        assert_eq!(*opened.borrow(), vec![ChannelId::from("C_BETA")]);

        // Escape dismisses the open dialog while the input still holds focus.
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
    }
}
