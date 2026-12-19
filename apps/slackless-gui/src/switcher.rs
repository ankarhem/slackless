//! Cmd+K quick switcher (mounted in a gpui-kit dialog by the root): a filter field over every
//! joined channel and DM. Typing filters by name (prefix matches first), Up/Down move the
//! selection, Enter or a click opens the conversation.
//!
//! `QuickSwitcher::new(Arc<Fixtures>, &mut Window, &mut App) -> Entity<QuickSwitcher>`
//! `QuickSwitcher::open(&mut self, &mut Window, &mut Context<Self>)` (reset + focus)
//! emits `SwitcherEvent::Open(ChannelId)`

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Enter, Escape, InputEvent, InputState, MoveDown, MoveUp};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EntityInputHandler as _, EventEmitter,
    Focusable as _, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, Render, ScrollStrategy, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, UniformListScrollHandle, Window, div, px, uniform_list,
};
use slackless_core::api::EdgeSearchResults;
use slackless_core::types::{ChannelId, Conversation, ConversationKind, User, UserId};

use crate::avatars::{conversation_avatar, user_chip};
use crate::fixtures::Fixtures;

/// Maximum rows kept for an empty query (frecency-ordered recent conversations/people).
const EMPTY_QUERY_MAX_ROWS: usize = 50;
/// Maximum rows kept for a non-empty filter query (scrollable in the switcher).
const MAX_QUERY_ROWS: usize = 200;
/// Rows visible at once before the switcher list scrolls.
const MAX_VISIBLE_ROWS: usize = 10;
/// Uniform height of one switcher row (including vertical separation).
const ROW_HEIGHT: f32 = 34.;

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
    /// The user dismissed the switcher via Escape or the close button.
    Close,
}

#[derive(Clone)]
enum Target {
    Channel(ChannelId),
    RemoteChannel(Box<Conversation>),
    User(UserId),
    RemoteUser(Box<User>),
}

impl Target {
    fn same_identity(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Channel(a), Self::Channel(b)) => a == b,
            (Self::RemoteChannel(a), Self::RemoteChannel(b)) => a.id == b.id,
            (Self::User(a), Self::User(b)) => a == b,
            (Self::RemoteUser(a), Self::RemoteUser(b)) => a.id == b.id,
            _ => false,
        }
    }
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

/// Whether a switcher candidate is a channel or a person/DM (used by `#` and `@` prefixes).
#[derive(Clone, Copy, PartialEq, Eq)]
enum CandidateKind {
    Channel,
    PersonOrDm,
}

/// Optional leading `#` / `@` scope parsed from the switcher query.
#[derive(Clone, Copy, PartialEq, Eq)]
enum QueryScope {
    All,
    Channels,
    People,
}

fn parse_query(raw: &str) -> (QueryScope, &str) {
    if let Some(rest) = raw.strip_prefix('#') {
        (QueryScope::Channels, rest.trim_start())
    } else if let Some(rest) = raw.strip_prefix('@') {
        (QueryScope::People, rest.trim_start())
    } else {
        (QueryScope::All, raw)
    }
}

/// A conversation or person the filter can match, lowercased once.
struct Candidate {
    pick: Pick,
    kind: CandidateKind,
    label: String,
    /// `label` lowercased: what rows of one match quality and frecency sort by.
    sort_key: String,
    /// Where the matched name starts in `sort_key` (past a channel's "# ").
    name_at: usize,
    /// Alternate lowercased names for a person or 1:1 DM (handle, display name, real name).
    extra_keys: Vec<String>,
    /// Conversations, people, unjoined channels, remote people: the order of rows that tie.
    group: u8,
    /// A group DM (`ConversationKind::Mpim`): single-name queries rank below direct person/DM
    /// matches so a colleague with many group DMs is never crowded out of Cmd+K.
    is_mpim: bool,
    /// A remote Edge result, listed even when only Slack matched it.
    remote: bool,
}

impl Candidate {
    fn new(
        pick: Pick,
        kind: CandidateKind,
        label: String,
        extra_keys: Vec<String>,
        group: u8,
        is_mpim: bool,
        remote: bool,
    ) -> Self {
        let sort_key = label.to_lowercase();
        let name_at = sort_key.len() - sort_key.trim_start_matches("# ").len();
        Self {
            pick,
            kind,
            label,
            sort_key,
            name_at,
            extra_keys,
            group,
            is_mpim,
            remote,
        }
    }
}

/// Alternate lowercased search keys for `user` (handle, display name, real name) that differ from
/// the candidate's primary lowercased label.
fn user_extra_keys(user: &User, primary_label: &str) -> Vec<String> {
    let primary = primary_label.to_lowercase();
    let mut keys = Vec::new();
    for raw in [
        Some(user.name.as_str()),
        user.profile.display_name.as_deref(),
        user.profile.real_name.as_deref(),
        user.real_name.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let lower = raw.trim().to_lowercase();
        if !lower.is_empty() && lower != primary && !keys.contains(&lower) {
            keys.push(lower);
        }
    }
    keys
}

pub struct QuickSwitcher {
    fixtures: Arc<Fixtures>,
    input: Entity<InputState>,
    scroll: UniformListScrollHandle,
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
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder("Where would you like to go?"));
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
                    InputEvent::PressEnter {
                        secondary: false, ..
                    } if !input.read(cx).is_composing() => {
                        this.confirm(cx);
                    }
                    _ => {}
                },
            )];
            QuickSwitcher {
                fixtures,
                input,
                scroll: UniformListScrollHandle::new(),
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
    /// When the snapshot belongs to a different workspace (or transitions between sample and live),
    /// drop stale remote Edge results, prefetch history, and pending debounce timers.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        let workspace_changed = self.fixtures.own_team_id() != fixtures.own_team_id()
            || self.fixtures.sample != fixtures.sample;
        self.fixtures = fixtures;
        self.candidates = None;
        self.rows = None;
        if workspace_changed {
            self.remote_query.clear();
            self.remote_channels.clear();
            self.remote_users.clear();
            self.last_prefetched = None;
            self.cancel_pending();
        }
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

    /// Receive remote Edge API results for `query`, anchoring `selected` on the previously
    /// highlighted [`Target`] so async insertions never silently jump the selection.
    pub fn set_remote_results(
        &mut self,
        query: &str,
        results: EdgeSearchResults,
        cx: &mut Context<Self>,
    ) {
        let current_needle = parse_query(&self.query).1.to_owned();
        let incoming = query.trim().to_lowercase();
        if incoming != current_needle && incoming != self.query {
            return;
        }
        let prev_rows = self.matches();
        let anchored = prev_rows
            .get(self.clamped_selected(prev_rows.len()))
            .map(|(target, _)| target.clone());
        self.remote_query = current_needle;
        self.remote_channels = results.channels;
        self.remote_users = results.users;
        self.rows = None;
        if let Some(prev) = anchored {
            let refreshed = self.matches();
            if let Some(new_ix) = refreshed
                .iter()
                .position(|(target, _)| target.same_identity(&prev))
            {
                self.selected = new_ix;
                self.scroll
                    .scroll_to_item(self.selected, ScrollStrategy::Nearest);
            } else {
                self.selected = self.clamped_selected(refreshed.len());
            }
        }
        cx.notify();
    }

    /// Cancel any pending debounced remote-search or speculative-prefetch timers.
    pub fn cancel_pending(&mut self) {
        self.remote_debounce = None;
        self.prefetch_debounce = None;
    }

    /// Filter by `query` (lowercased), from the first row.
    fn set_query(&mut self, query: String) {
        self.query = query;
        self.selected = 0;
        self.rows = None;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    /// Synchronously clear any previous filter query, remote results, and pending timers so
    /// frame 0 of a reopened dialog never flashes stale rows.
    pub fn reset_for_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_query(String::new());
        self.remote_query.clear();
        self.remote_channels.clear();
        self.remote_users.clear();
        self.cancel_pending();
        self.last_prefetched = None;
        self.input
            .update(cx, |state, cx| state.set_value("", window, cx));
        cx.notify();
    }

    /// Focus the filter input and schedule speculative prefetch for the top match once mounted.
    pub fn focus_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input
            .update(cx, |state, cx| state.focus_handle(cx).focus(window, cx));
        self.schedule_selected_prefetch(cx);
        cx.notify();
    }

    /// Clear the filter and focus the field; call when the dialog opens.
    #[cfg(test)]
    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_for_open(window, cx);
        self.focus_input(window, cx);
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
        let (_, needle) = parse_query(&self.query);
        if needle.chars().count() < 2 {
            self.remote_debounce = None;
            self.remote_query.clear();
            self.remote_channels.clear();
            self.remote_users.clear();
            return;
        }
        let expected_query = self.query.clone();
        let search_term = needle.to_owned();
        self.remote_debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            let _ = this.update(cx, |switcher, cx| {
                switcher.remote_debounce = None;
                if switcher.query == expected_query {
                    cx.emit(SwitcherEvent::SearchRemote(search_term));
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
    /// channels and colleagues not yet in local fixtures.
    fn rank(&mut self) -> Vec<(Target, String)> {
        let fixtures = Arc::clone(&self.fixtures);
        let local = Rc::clone(
            self.candidates
                .get_or_insert_with(|| candidates(&fixtures).into()),
        );
        let (scope, q) = parse_query(&self.query);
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
            .filter(|(_, c)| match scope {
                QueryScope::All => true,
                QueryScope::Channels => c.kind == CandidateKind::Channel,
                QueryScope::People => c.kind == CandidateKind::PersonOrDm,
            })
            .filter(|(_, c)| !q.is_empty() || c.group != 2)
            .filter_map(|(ix, c)| {
                let tier = if c.is_mpim {
                    mpim_match_tier(q, &c.sort_key[c.name_at..])
                } else {
                    let name_tier = match_tier(q, &c.sort_key[c.name_at..]);
                    let extra_tier = c
                        .extra_keys
                        .iter()
                        .filter_map(|key| match_tier(q, key))
                        .min();
                    match (name_tier, extra_tier) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    }
                    .or_else(|| c.remote.then_some(6))
                }?;
                let frecency = match &c.pick {
                    Pick::Conversation(id) => u32::MAX - self.frecency_score(id),
                    _ => u32::MAX,
                };
                Some(((tier, frecency, c.group, c.sort_key.as_str(), ix), c))
            })
            .collect();
        let limit = if q.is_empty() {
            EMPTY_QUERY_MAX_ROWS
        } else {
            MAX_QUERY_ROWS
        };
        if scored.len() > limit {
            scored.select_nth_unstable_by(limit - 1, |a, b| a.0.cmp(&b.0));
            scored.truncate(limit);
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
                Candidate::new(
                    Pick::RemoteChannel(ix),
                    CandidateKind::Channel,
                    label,
                    Vec::new(),
                    2,
                    false,
                    true,
                )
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
                let extra = user_extra_keys(u, &name);
                Candidate::new(
                    Pick::RemoteUser(ix),
                    CandidateKind::PersonOrDm,
                    name,
                    extra,
                    3,
                    false,
                    true,
                )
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
        self.cancel_pending();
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
        self.scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        self.schedule_selected_prefetch(cx);
        cx.notify();
    }

    fn on_up(&mut self, _: &MoveUp, _: &mut Window, cx: &mut Context<Self>) {
        if self.input.read(cx).is_composing() {
            return;
        }
        self.step(-1, cx);
        cx.stop_propagation();
    }

    fn on_down(&mut self, _: &MoveDown, _: &mut Window, cx: &mut Context<Self>) {
        if self.input.read(cx).is_composing() {
            return;
        }
        self.step(1, cx);
        cx.stop_propagation();
    }

    fn on_enter(&mut self, action: &Enter, _: &mut Window, cx: &mut Context<Self>) {
        if self.input.read(cx).is_composing() {
            return;
        }
        if action.secondary || action.shift {
            cx.stop_propagation();
            return;
        }
        self.confirm(cx);
        cx.stop_propagation();
    }

    fn on_escape(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        if self.input.read(cx).is_composing() {
            self.input.update(cx, |s, cx| s.unmark_text(window, cx));
            cx.stop_propagation();
            return;
        }
        self.cancel_pending();
        cx.emit(SwitcherEvent::Close);
        cx.stop_propagation();
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.input.read(cx).is_composing() {
            if !event.keystroke.modifiers.modified() && event.keystroke.key.as_str() == "escape" {
                self.input.update(cx, |s, cx| s.unmark_text(window, cx));
                cx.stop_propagation();
            }
            return;
        }
        if event.keystroke.modifiers.modified() {
            return;
        }
        match event.keystroke.key.as_str() {
            "down" => self.step(1, cx),
            "up" => self.step(-1, cx),
            "enter" => self.confirm(cx),
            "escape" => {
                self.cancel_pending();
                cx.emit(SwitcherEvent::Close);
            }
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
            let extra = (c.kind() == ConversationKind::Im)
                .then(|| c.user.as_ref().and_then(|u| fixtures.user(u)))
                .flatten()
                .map(|u| user_extra_keys(u, &label))
                .unwrap_or_default();
            let kind = match c.kind() {
                ConversationKind::PublicChannel | ConversationKind::PrivateChannel => {
                    CandidateKind::Channel
                }
                ConversationKind::Im | ConversationKind::Mpim => CandidateKind::PersonOrDm,
            };
            Candidate::new(
                Pick::Conversation(c.id.clone()),
                kind,
                label,
                extra,
                0,
                c.kind() == ConversationKind::Mpim,
                false,
            )
        })
        .collect();
    all.extend(
        (fixtures.directory.iter().enumerate())
            .filter(|(_, c)| !c.is_archived && !known.contains(&c.id))
            .map(|(ix, c)| {
                let label = fixtures.conversation_label(c);
                Candidate::new(
                    Pick::Directory(ix),
                    CandidateKind::Channel,
                    label,
                    Vec::new(),
                    2,
                    false,
                    false,
                )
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
                let extra = user_extra_keys(u, &name);
                Candidate::new(
                    Pick::Person(u.id.clone()),
                    CandidateKind::PersonOrDm,
                    name,
                    extra,
                    1,
                    false,
                    false,
                )
            }),
    );
    all
}

/// Match quality for a group DM's comma-joined participant list (`"alice, benny, carol"`).
///
/// - Empty query keeps tier `0` so recently visited group DMs still appear at the top by frecency.
/// - Queries targeting multiple participants (e.g. `"benny, alice"` or `"benny alice"`) match at
///   tier `1`/`2` so searching for a specific group DM surfaces it immediately.
/// - Single-participant queries (e.g. `"benny"`) are placed at tier `3`/`4` so direct matches on
///   that person (their 1:1 DM or `Person` entry) and channels always rank ahead of group DMs.
fn mpim_match_tier(query: &str, key: &str) -> Option<u8> {
    if query.is_empty() {
        return Some(0);
    }
    let members: Vec<&str> = key
        .split(',')
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .collect();
    let tokens: Vec<&str> = query
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.len() >= 2 && members.len() >= 2 {
        let mut matched_members = HashSet::new();
        let all_tokens_match = tokens.iter().all(|tok| {
            let mut hit = false;
            for (ix, member) in members.iter().enumerate() {
                if match_tier(tok, member).is_some_and(|t| t <= 2) {
                    matched_members.insert(ix);
                    hit = true;
                }
            }
            hit
        });
        if all_tokens_match && matched_members.len() >= 2 {
            return Some(if key.starts_with(query) { 1 } else { 2 });
        }
    }
    match_tier(query, key).map(|t| if t <= 2 { 3 } else { t.saturating_add(1) })
}

/// Whether every non-whitespace character of `query` appears in `key` in order.
fn is_ordered_subsequence(query: &str, key: &str) -> bool {
    let mut needle = query.chars().filter(|c| !c.is_whitespace());
    let Some(mut want) = needle.next() else {
        return false;
    };
    for ch in key.chars() {
        if ch == want {
            match needle.next() {
                Some(next) => want = next,
                None => return true,
            }
        }
    }
    false
}

/// How well lowercased `key` matches `query`:
/// 0 = empty/exact, 1 = prefix, 2 = word prefix, 3 = substring,
/// 4 = multi-token AND (all whitespace-separated tokens match),
/// 5 = ordered subsequence fuzzy match (e.g. `"jd"` -> `"jane doe"`).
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
        let mut tokens = query.split_whitespace();
        if let (Some(first), Some(second)) = (tokens.next(), tokens.next())
            && key.contains(first)
            && key.contains(second)
            && tokens.all(|tok| key.contains(tok))
        {
            Some(4)
        } else if is_ordered_subsequence(query, key) {
            Some(5)
        } else {
            None
        }
    }
}

impl QuickSwitcher {
    /// Unread & mention badge state for a joined channel/DM row from `fixtures.counts`,
    /// suppressing plain unread bolding on muted conversations unless they mention the user.
    fn channel_unread_state(&self, channel: &ChannelId) -> (bool, u32) {
        let Some(counts) = self.fixtures.counts.get(channel) else {
            return (false, 0);
        };
        let mentions = counts.effective_mentions();
        let muted =
            self.fixtures.notify_levels.get(channel) == Some(&slackless_core::NotifyLevel::Muted);
        if muted && mentions == 0 {
            return (false, 0);
        }
        (counts.is_unread(), mentions)
    }
    fn render_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let (muted, hover, active, active_fg, popover) = (
            theme.muted_foreground,
            theme.accent,
            theme.sidebar_accent,
            theme.sidebar_accent_foreground,
            theme.popover,
        );
        let matches = self.matches();
        let selected = self.clamped_selected(matches.len());

        range
            .filter_map(|ix| matches.get(ix).map(|row| (ix, row)))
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
                let (unread, mentions) = match target {
                    Target::Channel(ch) => self.channel_unread_state(ch),
                    _ => (false, 0),
                };
                div()
                    .h(px(ROW_HEIGHT))
                    .w_full()
                    .py(px(1.))
                    .child(
                        h_flex()
                            .id(("switcher-row", ix))
                            .size_full()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .rounded_md()
                            .cursor_pointer()
                            .when(on, |row| row.bg(active).text_color(active_fg))
                            .when(!on, |row| row.hover(|el| el.bg(hover)))
                            .when_some(hover_channel, |row, ch| {
                                row.on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                    if *hovered && crate::perf::is_actively_scrolling() {
                                        return;
                                    }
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
                                    .font_weight(if unread {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .child(label.trim_start_matches("# ").to_owned()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if on { active_fg } else { muted })
                                    .child(kind),
                            )
                            .when(mentions > 0, |row| {
                                row.child(
                                    crate::sidebar::count_pill(mentions, true, cx).debug_selector(
                                        move || format!("switcher-mention-pill-{ix}"),
                                    ),
                                )
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.cancel_pending();
                                match &target_clone {
                                    Target::Channel(channel) => {
                                        cx.emit(SwitcherEvent::Open(channel.clone()))
                                    }
                                    Target::RemoteChannel(channel) => {
                                        cx.emit(SwitcherEvent::OpenRemoteChannel(channel.clone()))
                                    }
                                    Target::User(user) => {
                                        cx.emit(SwitcherEvent::OpenUser(user.clone()))
                                    }
                                    Target::RemoteUser(user) => {
                                        cx.emit(SwitcherEvent::OpenUser(user.id.clone()))
                                    }
                                }
                            })),
                    )
                    .into_any_element()
            })
            .collect()
    }
}

impl Render for QuickSwitcher {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let count = self.matches().len();

        let list = if count == 0 {
            div()
                .px_3()
                .py_4()
                .text_sm()
                .text_color(muted)
                .child("No conversations match.")
                .into_any_element()
        } else {
            let list_height = (count.min(MAX_VISIBLE_ROWS) as f32) * ROW_HEIGHT;
            uniform_list(
                "switcher-results",
                count,
                cx.processor(|this, range: Range<usize>, _, cx| this.render_rows(range, cx)),
            )
            .w_full()
            .h(px(list_height))
            .track_scroll(&self.scroll)
            .into_any_element()
        };

        v_flex()
            .id("quick-switcher")
            .w_full()
            .gap_2()
            // Capture the focused input's MoveUp/MoveDown/Enter/Escape actions before
            // InputState consumes them (GPUI dispatches keybound actions ahead of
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
                        crate::ui::forms::single_line_search_box(&self.input, cx)
                            .flex_1()
                            .min_w_0(),
                    )
                    .child(
                        Button::new("switcher-close")
                            .debug_selector(|| "switcher-close".to_owned())
                            .ghost()
                            .with_size(Size::Small)
                            .icon(IconName::X)
                            .tooltip("Close (Esc)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_pending();
                                cx.emit(SwitcherEvent::Close);
                            })),
                    ),
            )
            .child(list)
            .child(
                h_flex()
                    .pt_1()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .text_color(muted)
                    .child(
                        "\u{2191}\u{2193} to navigate \u{b7} \u{21B5} to open \u{b7} esc to dismiss",
                    )
                    .when(count > MAX_VISIBLE_ROWS, |row| {
                        row.child(format!("{count} results"))
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::component::WindowExt as _;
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
                SwitcherEvent::SearchRemote(_)
                | SwitcherEvent::Prefetch(_)
                | SwitcherEvent::Close => {}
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
        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::<ChannelId>::new()));
        let opened_sub = opened.clone();
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let switcher = QuickSwitcher::new(fixtures.clone(), window, cx);
            cx.subscribe_in(
                &switcher,
                window,
                move |_, _, event: &SwitcherEvent, window, cx| match event {
                    SwitcherEvent::Open(ch) => opened_sub.borrow_mut().push(ch.clone()),
                    SwitcherEvent::Close => window.close_dialog(cx),
                    _ => {}
                },
            )
            .detach();
            *slot.borrow_mut() = Some(switcher);
            let host = cx.new(|_| gpui::Empty);
            gpui_kit::component::Root::new(host, window, cx)
        });
        let switcher = mounted.borrow_mut().take().unwrap();
        cx.update(|window, cx| {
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

    #[gpui::test]
    fn quick_switcher_ranks_person_and_remote_user_ahead_of_crowded_group_dms(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fixtures = crate::fixtures::load();
        fixtures.sample = false;
        fixtures.channels.clear();
        fixtures.dms.clear();
        fixtures.directory.clear();
        fixtures.users_mut().clear();

        let self_id = fixtures.self_user.clone();
        fixtures.users_mut().push(User {
            id: self_id.clone(),
            name: "me".into(),
            real_name: Some("Me".into()),
            ..Default::default()
        });
        fixtures.users_mut().push(User {
            id: UserId::from("U_BENNY"),
            name: "benny".into(),
            real_name: Some("Benny Andersson".into()),
            profile: slackless_core::types::Profile {
                display_name: Some("Benny".into()),
                ..Default::default()
            },
            ..Default::default()
        });

        // Seed more than MAX_ROWS (15 > 12) Group DMs that all include Benny (alphabetically
        // first so every label starts with "Benny, ..."), with high frecency scores.
        let mut recent = Vec::new();
        let mut visits = HashMap::new();
        for i in 0..15 {
            let peer_id = UserId::from(format!("U_PEER_{i:02}"));
            let peer_name = if i == 3 {
                "Zara".to_owned()
            } else {
                format!("Colleague {i:02}")
            };
            fixtures.users_mut().push(User {
                id: peer_id.clone(),
                name: format!("colleague{i:02}"),
                real_name: Some(peer_name.clone()),
                profile: slackless_core::types::Profile {
                    display_name: Some(peer_name),
                    ..Default::default()
                },
                ..Default::default()
            });
            let ch_id = ChannelId::from(format!("G_MPIM_{i:02}"));
            fixtures.dms.push(Conversation {
                id: ch_id.clone(),
                is_mpim: true,
                is_open: true,
                members: vec![self_id.clone(), UserId::from("U_BENNY"), peer_id],
                ..Default::default()
            });
            recent.push(ch_id.clone());
            visits.insert(ch_id, 50 - i as u32);
        }

        let fixtures = Arc::new(fixtures);
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let entity = QuickSwitcher::new(fixtures.clone(), window, cx);
            *slot.borrow_mut() = Some(entity.clone());
            gpui_kit::component::Root::new(entity, window, cx)
        });
        let switcher = mounted.borrow_mut().take().unwrap();

        switcher.update(cx, |s, cx| {
            s.set_frecency(recent, visits, cx);

            // Empty query still orders Group DMs by frecency.
            assert!(
                matches!(&s.matches()[0].0, Target::Channel(id) if id.as_str() == "G_MPIM_00"),
                "empty query must preserve frecency order for Group DMs"
            );

            // Single-name query "benny" must surface Benny's personal DM entry ahead of all 15
            // Group DMs, and keep all 16 matches in the scrollable list instead of truncating at
            // MAX_VISIBLE_ROWS.
            s.set_query("benny".into());
            let benny_matches = s.matches();
            assert_eq!(
                benny_matches.len(),
                16,
                "all 16 matching rows must be kept for scrolling"
            );
            assert!(
                matches!(&benny_matches[0].0, Target::User(u) if u.as_str() == "U_BENNY"),
                "local Person must rank ahead of all Group DMs, got: {:?}",
                benny_matches.iter().map(|(_, l)| l).collect::<Vec<_>>()
            );

            // Stepping down scrolls cleanly past MAX_VISIBLE_ROWS to reach the last match.
            for _ in 0..15 {
                s.step(1, cx);
            }
            assert_eq!(s.selected, 15);
            s.step(1, cx);
            assert_eq!(s.selected, 0);

            // Remote users (when a colleague isn't cached locally) must also rank ahead of
            // single-member Group DM matches.
            let remote_benny = User {
                id: UserId::from("U_BENNY_REMOTE"),
                name: "benny.remote".into(),
                real_name: Some("Benny Remote".into()),
                profile: slackless_core::types::Profile {
                    display_name: Some("Benny Remote".into()),
                    ..Default::default()
                },
                ..Default::default()
            };
            s.set_remote_results(
                "benny",
                EdgeSearchResults {
                    channels: Vec::new(),
                    users: vec![remote_benny],
                },
                cx,
            );
            let with_remote = s.matches();
            let remote_pos = with_remote
                .iter()
                .position(|(t, _)| matches!(t, Target::RemoteUser(u) if u.id.as_str() == "U_BENNY_REMOTE"))
                .expect("remote Benny must not be crowded out by Group DMs");
            let first_mpim_pos = with_remote
                .iter()
                .position(|(t, _)| matches!(t, Target::Channel(id) if id.as_str().starts_with("G_MPIM_")))
                .expect("Group DMs still appear below direct person matches");
            assert!(
                remote_pos < first_mpim_pos,
                "remote person (pos {remote_pos}) must rank before Group DMs (pos {first_mpim_pos})"
            );

            // Multi-member queries ("benny zara" / "benny, zara") must surface that specific
            // Group DM at the top.
            for multi in ["benny zara", "benny, zara"] {
                s.set_query(multi.into());
                let m = s.matches();
                assert!(
                    matches!(&m[0].0, Target::Channel(id) if id.as_str() == "G_MPIM_03"),
                    "multi-member query `{multi}` must surface G_MPIM_03 first, got: {:?}",
                    m.iter().map(|(_, l)| l).collect::<Vec<_>>()
                );
            }

            // Re-set to the 16-row query and verify the scrollable uniform_list draws cleanly.
            s.set_query("benny".into());
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }

    #[gpui_kit::gpui::test]
    fn switcher_live_remote_search_and_prefetch_debounce_emit_and_clear_on_short_query(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let first_ch = fx.channels[0].id.clone();
        let fx = Arc::new(fx);

        let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        let slot: Rc<RefCell<Option<Entity<QuickSwitcher>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let fx_in = fx.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let sw = QuickSwitcher::new(fx_in, window, cx);
            cx.subscribe(&sw, move |_, _, ev: &SwitcherEvent, _| match ev {
                SwitcherEvent::SearchRemote(q) => ev_sub.borrow_mut().push(format!("remote:{q}")),
                SwitcherEvent::Prefetch(ch) => ev_sub
                    .borrow_mut()
                    .push(format!("prefetch:{}", ch.as_str())),
                _ => {}
            })
            .detach();
            *slot_in.borrow_mut() = Some(sw.clone());
            gpui_kit::component::Root::new(sw, window, cx)
        });
        let sw = slot.borrow_mut().take().expect("QuickSwitcher");

        vcx.update(|window, cx| {
            sw.update(cx, |s, cx| {
                s.open(window, cx);
                s.set_query("de".into());
                s.schedule_remote_search(cx);
                s.schedule_channel_prefetch(first_ch.clone(), cx);
            });
        });
        vcx.executor().advance_clock(Duration::from_millis(250));
        vcx.run_until_parked();
        assert!(
            events.borrow().contains(&"remote:de".to_owned()),
            "2+ char query must emit SearchRemote after debounce, got {:?}",
            events.borrow()
        );
        assert!(
            events
                .borrow()
                .contains(&format!("prefetch:{}", first_ch.as_str())),
            "highlighted live channel must emit Prefetch after debounce, got {:?}",
            events.borrow()
        );

        vcx.update(|_, cx| {
            sw.update(cx, |s, cx| {
                s.set_remote_results(
                    "de",
                    EdgeSearchResults {
                        channels: vec![Conversation {
                            id: ChannelId::from("C_REM"),
                            name: Some("deploy".into()),
                            is_channel: true,
                            ..Default::default()
                        }],
                        users: Vec::new(),
                    },
                    cx,
                );
                assert_eq!(s.remote_channels.len(), 1);
                s.set_query("d".into());
                s.schedule_remote_search(cx);
                assert!(s.remote_channels.is_empty());
                assert!(s.remote_users.is_empty());
            });
        });
    }

    #[gpui::test]
    fn quick_switcher_filters_leading_hash_and_at_cancels_debounces_and_guards_modifiers(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fixtures = crate::fixtures::load();
        fixtures.sample = false;
        let u_eng = UserId::from("U_ENG_PERSON");
        let u_dm = UserId::from("U_ENG_DM");
        fixtures.channels = vec![
            Conversation {
                id: ChannelId::from("C_ENG"),
                name: Some("eng".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C_ENG_PRIV"),
                name: Some("eng-private".into()),
                is_channel: true,
                is_private: true,
                is_member: true,
                ..Default::default()
            },
        ];
        fixtures.dms = vec![Conversation {
            id: ChannelId::from("D_ENG"),
            is_im: true,
            user: Some(u_dm.clone()),
            ..Default::default()
        }];
        fixtures.directory = vec![Conversation {
            id: ChannelId::from("C_ENG_DIR"),
            name: Some("eng-dir".into()),
            is_channel: true,
            is_member: false,
            ..Default::default()
        }];
        fixtures.users_mut().clear();
        fixtures.users_mut().extend([
            User {
                id: u_eng.clone(),
                name: "eng-alice".into(),
                real_name: Some("Eng Alice".into()),
                ..Default::default()
            },
            User {
                id: u_dm,
                name: "eng-bob".into(),
                real_name: Some("Eng Bob".into()),
                ..Default::default()
            },
        ]);

        let fixtures = Arc::new(fixtures);
        let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let switcher = QuickSwitcher::new(fixtures.clone(), window, cx);
            cx.subscribe_in(
                &switcher,
                window,
                move |_, _, ev: &SwitcherEvent, window, cx| match ev {
                    SwitcherEvent::Open(ch) => ev_sub.borrow_mut().push(format!("open:{ch}")),
                    SwitcherEvent::SearchRemote(q) => {
                        ev_sub.borrow_mut().push(format!("remote:{q}"))
                    }
                    SwitcherEvent::Prefetch(ch) => {
                        ev_sub.borrow_mut().push(format!("prefetch:{ch}"))
                    }
                    SwitcherEvent::Close => window.close_dialog(cx),
                    _ => {}
                },
            )
            .detach();
            *slot.borrow_mut() = Some(switcher);
            let host = cx.new(|_| gpui::Empty);
            gpui_kit::component::Root::new(host, window, cx)
        });
        let switcher = mounted.borrow_mut().take().expect("QuickSwitcher");

        // 1. Leading `#` restricts matches to channels; leading `@` restricts to people/DMs.
        switcher.update(vcx, |s, cx| {
            s.set_query("#eng".into());
            let ch_matches = s.matches();
            assert!(!ch_matches.is_empty());
            assert!(
                ch_matches.iter().all(|(t, _)| match t {
                    Target::Channel(id) => id.as_str().starts_with("C_"),
                    Target::RemoteChannel(_) => true,
                    Target::User(_) | Target::RemoteUser(_) => false,
                }),
                "`#eng` must only match channels, got {:?}",
                ch_matches.iter().map(|(_, l)| l).collect::<Vec<_>>()
            );
            assert!(
                ch_matches
                    .iter()
                    .any(|(t, _)| matches!(t, Target::Channel(id) if id.as_str() == "C_ENG"))
            );
            assert!(ch_matches.iter().any(
                |(t, _)| matches!(t, Target::RemoteChannel(c) if c.id.as_str() == "C_ENG_DIR")
            ));

            s.set_query("@eng".into());
            let people_matches = s.matches();
            assert!(!people_matches.is_empty());
            assert!(
                people_matches.iter().all(|(t, _)| match t {
                    Target::Channel(id) => id.as_str().starts_with("D_"),
                    Target::User(_) | Target::RemoteUser(_) => true,
                    Target::RemoteChannel(_) => false,
                }),
                "`@eng` must only match people and DMs, got {:?}",
                people_matches.iter().map(|(_, l)| l).collect::<Vec<_>>()
            );

            // Remote search under `#eng` strips `#` and still accepts results for `"eng"`.
            s.set_query("#eng".into());
            s.set_remote_results(
                "eng",
                EdgeSearchResults {
                    channels: vec![Conversation {
                        id: ChannelId::from("C_ENG_REM"),
                        name: Some("eng-remote".into()),
                        is_channel: true,
                        ..Default::default()
                    }],
                    users: vec![User {
                        id: UserId::from("U_ENG_REM"),
                        name: "eng-remote-user".into(),
                        ..Default::default()
                    }],
                },
                cx,
            );
            let with_remote = s.matches();
            assert!(
                with_remote.iter().any(
                    |(t, _)| matches!(t, Target::RemoteChannel(c) if c.id.as_str() == "C_ENG_REM")
                ),
                "`#eng` must include matching remote channels"
            );
            assert!(
                with_remote
                    .iter()
                    .all(|(t, _)| !matches!(t, Target::RemoteUser(_))),
                "`#eng` must exclude remote users"
            );
        });

        // 2. Mount in dialog: Escape cancels pending remote/prefetch debounces; modified keys in
        //    `on_key` do not move selection, confirm, or dismiss.
        vcx.update(|window, cx| {
            let sw = switcher.clone();
            window.open_dialog(cx, move |dialog, _, _| {
                dialog
                    .w(px(560.))
                    .close_button(false)
                    .overlay_closable(true)
                    .child(sw.clone())
            });
            switcher.update(cx, |s, cx| {
                s.open(window, cx);
                s.set_query("eng".into());
                s.schedule_remote_search(cx);
                s.schedule_channel_prefetch(ChannelId::from("C_ENG"), cx);
            });
            let _ = window.draw(cx);
        });

        // Modified keys (cmd-down / shift-enter / cmd-escape) must be ignored by `on_key`.
        vcx.simulate_keystrokes("cmd-down");
        vcx.simulate_keystrokes("cmd-enter");
        vcx.simulate_keystrokes("cmd-escape");
        assert_eq!(switcher.read_with(vcx, |s, _| s.selected), 0);
        assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(events.borrow().is_empty());

        // Escape cancels pending debounces before they can fire.
        vcx.simulate_keystrokes("escape");
        vcx.executor().advance_clock(Duration::from_millis(250));
        vcx.run_until_parked();
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(
            events.borrow().is_empty(),
            "Escape dismiss must cancel pending remote & prefetch timers, got {:?}",
            events.borrow()
        );

        // Close button also cancels pending debounces.
        vcx.update(|window, cx| {
            let sw = switcher.clone();
            window.open_dialog(cx, move |dialog, _, _| {
                dialog
                    .w(px(560.))
                    .close_button(false)
                    .overlay_closable(true)
                    .child(sw.clone())
            });
            switcher.update(cx, |s, cx| {
                s.open(window, cx);
                s.set_query("eng".into());
                s.schedule_remote_search(cx);
                s.schedule_channel_prefetch(ChannelId::from("C_ENG"), cx);
            });
            let _ = window.draw(cx);
        });
        let close_pt = vcx
            .debug_bounds("switcher-close")
            .expect("switcher-close button")
            .center();
        vcx.simulate_click(close_pt, gpui::Modifiers::default());
        vcx.executor().advance_clock(Duration::from_millis(250));
        vcx.run_until_parked();
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(
            events.borrow().is_empty(),
            "close button must cancel pending remote & prefetch timers, got {:?}",
            events.borrow()
        );

        // Confirm cancels pending debounces while still emitting Open.
        switcher.update(vcx, |s, cx| {
            s.set_query("#eng".into());
            s.schedule_remote_search(cx);
            s.schedule_channel_prefetch(ChannelId::from("C_ENG_PRIV"), cx);
            s.confirm(cx);
        });
        vcx.executor().advance_clock(Duration::from_millis(250));
        vcx.run_until_parked();
        assert_eq!(
            events.borrow().as_slice(),
            ["open:C_ENG"],
            "confirm must emit Open and cancel pending debounced search/prefetch timers"
        );
    }

    #[gpui::test]
    fn quick_switcher_set_fixtures_clears_stale_remote_state_on_workspace_change(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;

        use slackless_core::types::{Team, TeamId};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let make_ws = |team_id: &str, ch_id: &str, ch_name: &str| {
            let mut fx = crate::fixtures::load();
            fx.sample = false;
            fx.teams = vec![Team {
                id: TeamId::from(team_id),
                name: team_id.to_owned(),
                ..Default::default()
            }];
            fx.channels = vec![Conversation {
                id: ChannelId::from(ch_id),
                name: Some(ch_name.to_owned()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            }];
            fx.dms.clear();
            fx.directory.clear();
            Arc::new(fx)
        };

        let fx_a1 = make_ws("T0ALPHA", "C_ALPHA", "deploy-alpha");
        let fx_a2 = make_ws("T0ALPHA", "C_ALPHA", "deploy-alpha");
        let fx_b = make_ws("T0BETA", "C_BETA", "deploy-beta");

        let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let fx_init = fx_a1.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let sw = QuickSwitcher::new(fx_init, window, cx);
            cx.subscribe(&sw, move |_, _, ev: &SwitcherEvent, _| match ev {
                SwitcherEvent::SearchRemote(q) => ev_sub.borrow_mut().push(format!("remote:{q}")),
                SwitcherEvent::Prefetch(ch) => ev_sub.borrow_mut().push(format!("prefetch:{ch}")),
                _ => {}
            })
            .detach();
            *slot.borrow_mut() = Some(sw);
            let host = cx.new(|_| gpui::Empty);
            gpui_kit::component::Root::new(host, window, cx)
        });
        let sw = mounted.borrow_mut().take().expect("QuickSwitcher");

        // Seed remote results, last_prefetched, and pending timers in workspace A.
        sw.update(vcx, |s, cx| {
            s.set_query("deploy".into());
            s.set_remote_results(
                "deploy",
                EdgeSearchResults {
                    channels: vec![Conversation {
                        id: ChannelId::from("C_ALPHA_REMOTE"),
                        name: Some("deploy-secret-alpha".into()),
                        is_channel: true,
                        ..Default::default()
                    }],
                    users: vec![User {
                        id: UserId::from("U_ALPHA_REMOTE"),
                        name: "deploy-person-alpha".into(),
                        ..Default::default()
                    }],
                },
                cx,
            );
            s.last_prefetched = Some(ChannelId::from("C_ALPHA"));
            s.schedule_remote_search(cx);
            s.schedule_channel_prefetch(ChannelId::from("C_ALPHA_2"), cx);

            // Same-workspace refresh preserves remote results for the active query.
            s.set_fixtures(fx_a2, cx);
            assert_eq!(s.remote_query, "deploy");
            assert_eq!(s.remote_channels.len(), 1);
            assert_eq!(s.remote_users.len(), 1);
            assert_eq!(s.last_prefetched, Some(ChannelId::from("C_ALPHA")));

            // Workspace switch clears stale remote state, last_prefetched, and pending timers.
            s.set_fixtures(fx_b, cx);
            assert!(
                s.remote_query.is_empty(),
                "workspace switch must clear remote_query"
            );
            assert!(
                s.remote_channels.is_empty(),
                "workspace switch must clear remote_channels"
            );
            assert!(
                s.remote_users.is_empty(),
                "workspace switch must clear remote_users"
            );
            assert!(
                s.last_prefetched.is_none(),
                "workspace switch must clear last_prefetched"
            );
            assert!(
                s.remote_debounce.is_none() && s.prefetch_debounce.is_none(),
                "workspace switch must cancel pending debounce timers"
            );
            let matches = s.matches();
            let labels: Vec<&str> = matches.iter().map(|(_, label)| label.as_str()).collect();
            assert!(
                !labels.iter().any(|label| label.contains("alpha")),
                "workspace B matches must not include stale workspace A remote results: {labels:?}"
            );
        });

        vcx.executor().advance_clock(Duration::from_millis(250));
        vcx.run_until_parked();
        assert!(
            events.borrow().is_empty(),
            "cancelled workspace A timers must not fire after workspace switch, got {:?}",
            events.borrow()
        );
    }

    #[gpui::test]
    fn quick_switcher_reset_for_open_unread_badges_fuzzy_tiers_and_remote_anchor(
        cx: &mut gpui::TestAppContext,
    ) {
        use slackless_core::NotifyLevel;
        use slackless_core::api::ConversationCounts;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fixtures = crate::fixtures::load();
        fixtures.sample = false;
        fixtures.channels = vec![
            Conversation {
                id: ChannelId::from("C_ENG_TEAM"),
                name: Some("engineering-team".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C_ALPHA"),
                name: Some("alpha-ops".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C_MUTED"),
                name: Some("muted-feed".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
        ];
        fixtures.dms.clear();
        fixtures.directory.clear();
        fixtures.users_mut().clear();
        fixtures.users_mut().push(User {
            id: UserId::from("U_JANE"),
            name: "jdoe".into(),
            real_name: Some("Jane Doe".into()),
            profile: slackless_core::types::Profile {
                display_name: Some("Jane Doe".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        fixtures.counts.clear();
        fixtures.counts.insert(
            ChannelId::from("C_ENG_TEAM"),
            ConversationCounts {
                id: ChannelId::from("C_ENG_TEAM"),
                has_unreads: true,
                mention_count: 3,
                ..Default::default()
            },
        );
        fixtures.counts.insert(
            ChannelId::from("C_ALPHA"),
            ConversationCounts {
                id: ChannelId::from("C_ALPHA"),
                has_unreads: true,
                mention_count: 0,
                ..Default::default()
            },
        );
        fixtures.counts.insert(
            ChannelId::from("C_MUTED"),
            ConversationCounts {
                id: ChannelId::from("C_MUTED"),
                has_unreads: true,
                mention_count: 0,
                ..Default::default()
            },
        );
        fixtures.notify_levels.clear();
        fixtures
            .notify_levels
            .insert(ChannelId::from("C_MUTED"), NotifyLevel::Muted);

        let fixtures = Arc::new(fixtures);
        let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot_in = slot.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(600.), gpui::px(500.)),
            move |window, cx| {
                let sw = QuickSwitcher::new(fixtures, window, cx);
                *slot_in.borrow_mut() = Some(sw.clone());
                gpui_kit::component::Root::new(sw, window, cx)
            },
        );
        let sw = slot.borrow_mut().take().expect("QuickSwitcher");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        // 1. Multi-token AND ("eng team" -> #engineering-team) and ordered subsequence ("jd" -> "Jane Doe").
        assert_eq!(match_tier("eng team", "engineering-team"), Some(4));
        assert_eq!(match_tier("jd", "jane doe"), Some(5));
        assert_eq!(match_tier("zx", "jane doe"), None);

        sw.update(&mut vcx, |s, _| {
            s.set_query("eng team".into());
            let m = s.matches();
            assert!(
                matches!(m.first(), Some((Target::Channel(id), _)) if id.as_str() == "C_ENG_TEAM"),
                "multi-token AND query 'eng team' must match #engineering-team"
            );

            s.set_query("jd".into());
            let m = s.matches();
            assert!(
                m.iter()
                    .any(|(t, _)| matches!(t, Target::User(u) if u.as_str() == "U_JANE")),
                "ordered subsequence 'jd' must match Jane Doe"
            );

            // 2. Unread / mention state respects muted channels.
            assert_eq!(
                s.channel_unread_state(&ChannelId::from("C_ENG_TEAM")),
                (true, 3)
            );
            assert_eq!(
                s.channel_unread_state(&ChannelId::from("C_ALPHA")),
                (true, 0)
            );
            assert_eq!(
                s.channel_unread_state(&ChannelId::from("C_MUTED")),
                (false, 0),
                "muted channel without mentions must not bold or badge"
            );
        });

        // 3. Synchronous `reset_for_open` clears stale query/rows before `set_frecency` & frame 0 draw.
        vcx.update(|window, cx| {
            sw.update(cx, |s, cx| {
                s.set_query("stale-query".into());
                s.reset_for_open(window, cx);
                assert!(s.query.is_empty());
                assert!(s.input.read(cx).value().is_empty());
                s.set_frecency(vec![ChannelId::from("C_ENG_TEAM")], HashMap::new(), cx);
                assert!(
                    matches!(s.matches().first(), Some((Target::Channel(id), _)) if id.as_str() == "C_ENG_TEAM"),
                    "frecency must rank immediately on fresh empty query after reset_for_open"
                );
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("switcher-mention-pill-0").is_some(),
            "unread channel with mentions must render mention count pill"
        );

        // 4. `set_remote_results` anchors `selected` on the previously highlighted Target identity.
        sw.update(&mut vcx, |s, cx| {
            s.set_query("eng".into());
            // Before remote results, row 0 is C_ENG_TEAM ("engineering-team", tier 1).
            let before = s.matches();
            assert!(
                matches!(before.first(), Some((Target::Channel(id), _)) if id.as_str() == "C_ENG_TEAM")
            );
            assert_eq!(s.selected, 0);

            // Remote returns an exact-match channel "eng" (tier 0) which inserts ABOVE C_ENG_TEAM.
            s.set_remote_results(
                "eng",
                EdgeSearchResults {
                    channels: vec![Conversation {
                        id: ChannelId::from("C_REMOTE_EXACT"),
                        name: Some("eng".into()),
                        is_channel: true,
                        ..Default::default()
                    }],
                    users: Vec::new(),
                },
                cx,
            );
            let after = s.matches();
            assert!(
                matches!(after.first(), Some((Target::RemoteChannel(c), _)) if c.id.as_str() == "C_REMOTE_EXACT"),
                "exact remote match must rank at index 0"
            );
            assert_eq!(
                s.selected, 1,
                "selection must stay anchored on C_ENG_TEAM after higher-ranked remote insertion"
            );
            assert!(
                matches!(after.get(s.selected), Some((Target::Channel(id), _)) if id.as_str() == "C_ENG_TEAM")
            );
        });
    }

    #[gpui::test]
    fn quick_switcher_ignores_enter_escape_and_arrows_during_ime_composition(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::Keystroke;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fixtures = crate::fixtures::load();
        fixtures.channels = vec![
            Conversation {
                id: ChannelId::from("C_ENG"),
                name: Some("eng".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C_ENG_TEAM"),
                name: Some("engineering".into()),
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
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let entity = QuickSwitcher::new(fixtures.clone(), window, cx);
            *slot.borrow_mut() = Some(entity.clone());
            gpui_kit::component::Root::new(entity, window, cx)
        });
        let switcher = mounted.borrow_mut().take().expect("mounted QuickSwitcher");

        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let closed = std::rc::Rc::new(std::cell::RefCell::new(0usize));
        let opened_sub = opened.clone();
        let closed_sub = closed.clone();
        vcx.update(|_, cx| {
            cx.subscribe(&switcher, move |_, event, _| match event {
                SwitcherEvent::Open(ch) => opened_sub.borrow_mut().push(ch.to_string()),
                SwitcherEvent::Close => *closed_sub.borrow_mut() += 1,
                _ => {}
            })
            .detach();
        });

        let key_event = |spec: &'static str| KeyDownEvent {
            keystroke: Keystroke::parse(spec).expect("valid keystroke"),
            is_held: false,
            prefer_character_input: false,
        };
        let plain_enter = Enter {
            secondary: false,
            shift: false,
        };

        // Start IME composition with text matching both channels; arrows and Enter must be
        // ignored, and Escape (via both action and key-down handlers) must unmark without closing.
        vcx.update(|window, cx| {
            switcher.update(cx, |s, cx| {
                s.input.update(cx, |state, cx| {
                    state.replace_and_mark_text_in_range(None, "eng", Some(3..3), window, cx);
                });
                assert!(s.input.read(cx).is_composing());
                assert_eq!(s.selected, 0);

                s.on_down(&MoveDown, window, cx);
                assert_eq!(s.selected, 0);
                s.on_up(&MoveUp, window, cx);
                assert_eq!(s.selected, 0);
                s.on_enter(&plain_enter, window, cx);
                s.on_escape(&Escape, window, cx);
                assert!(
                    !s.input.read(cx).is_composing(),
                    "Escape action during IME must unmark marked text"
                );

                // Re-mark IME composition to test key-down path independently.
                s.input.update(cx, |state, cx| {
                    state.set_value("", window, cx);
                    state.replace_and_mark_text_in_range(None, "eng", Some(3..3), window, cx);
                });
                assert!(s.input.read(cx).is_composing());

                s.on_key(&key_event("down"), window, cx);
                assert_eq!(s.selected, 0);
                s.on_key(&key_event("up"), window, cx);
                assert_eq!(s.selected, 0);
                s.on_key(&key_event("enter"), window, cx);
                s.on_key(&key_event("escape"), window, cx);
                assert!(
                    !s.input.read(cx).is_composing(),
                    "Escape key-down during IME must unmark marked text"
                );
            });
        });
        vcx.run_until_parked();
        assert!(
            opened.borrow().is_empty(),
            "Enter during IME must not jump to row 0, got {:?}",
            opened.borrow()
        );
        assert_eq!(
            *closed.borrow(),
            0,
            "Escape during IME must not close QuickSwitcher"
        );

        // Once IME composition has ended, navigation, Enter, and Escape work again.
        vcx.update(|window, cx| {
            switcher.update(cx, |s, cx| {
                assert!(!s.input.read(cx).is_composing());
                assert_eq!(s.matches().len(), 2);

                s.on_down(&MoveDown, window, cx);
                assert_eq!(s.selected, 1);
                s.on_enter(&plain_enter, window, cx);
                s.on_escape(&Escape, window, cx);
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            *opened.borrow(),
            ["C_ENG_TEAM"],
            "Enter after IME ends must open the selected conversation"
        );
        assert_eq!(
            *closed.borrow(),
            1,
            "Escape after IME ends must close QuickSwitcher"
        );
    }

    #[gpui::test]
    fn quick_switcher_ime_escape_unmarks_and_keeps_dialog_open(cx: &mut gpui::TestAppContext) {
        struct EmptyHost;
        impl Render for EmptyHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fixtures = Arc::new(crate::fixtures::load());
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let host = cx.new(|_| EmptyHost);
            gpui_kit::component::Root::new(host, window, cx)
        });

        let closed = std::rc::Rc::new(std::cell::RefCell::new(0usize));
        let closed_sub = closed.clone();
        let switcher = vcx.update(|window, cx| {
            let sw = QuickSwitcher::new(fixtures.clone(), window, cx);
            cx.subscribe(&sw, move |_, event, _| {
                if matches!(event, SwitcherEvent::Close) {
                    *closed_sub.borrow_mut() += 1;
                }
            })
            .detach();
            let sw_dialog = sw.clone();
            window.open_dialog(cx, move |dialog, _, _| {
                dialog
                    .w(px(560.))
                    .close_button(false)
                    .overlay_closable(true)
                    .child(sw_dialog.clone())
            });
            let _ = window.draw(cx);
            sw.update(cx, |s, cx| {
                s.focus_input(window, cx);
                s.input.update(cx, |state, cx| {
                    state.replace_and_mark_text_in_range(None, "gen", Some(3..3), window, cx);
                });
            });
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
            assert!(sw.read(cx).input.read(cx).is_composing());
            sw
        });

        // Escape while composing must unmark IME text and stop propagation so neither
        // SwitcherEvent::Close nor Dialog::Cancel closes the modal.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(
                !switcher.read(cx).input.read(cx).is_composing(),
                "Escape during IME must unmark QuickSwitcher input"
            );
            assert!(
                window.has_active_dialog(cx),
                "Escape during IME must stop propagation so Dialog::Cancel does not close QuickSwitcher"
            );
            assert_eq!(
                *closed.borrow(),
                0,
                "Escape during IME must not emit SwitcherEvent::Close"
            );
        });

        // Pressing Escape again once unmarked closes QuickSwitcher normally.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert_eq!(
            *closed.borrow(),
            1,
            "Escape after IME ends must emit SwitcherEvent::Close"
        );
    }
}
