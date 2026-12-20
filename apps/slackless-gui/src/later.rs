//! Later: saved messages and their reminders (docs/research/api-reactions-saved.md, the
//! `saved.*` family behind Slack's "Later" tab). The view replaces the message column while
//! open, with tabs In progress / Archived / Completed; each item can be completed, archived,
//! moved back to in progress, given or cleared a reminder, or removed. Due reminders are
//! handed to the root by [`LaterView::take_due`], which posts the system notification.
//!
//! Fixture mode keeps everything in memory. Each workspace is seeded once from its fixtures
//! ([`LaterView::seed`]) with a few saved messages: one due later today, one overdue, one
//! completed and one archived, so every tab and due state renders.
//!
//! `LaterView::new(&mut App) -> Entity<LaterView>`
//! `LaterView::save(&mut self, SaveRequest, workspace, label, cx)` adds or updates an item
//! emits `LaterEvent::Open { workspace, channel }` / `LaterEvent::Unsaved { workspace, ts }`
//! / `LaterEvent::Changed` / `LaterEvent::Close`

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash as _, Hasher as _};
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Enter, Escape, InputEvent, InputState, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, Size, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, ListAlignment, ListOffset, ListState,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, list, px,
};
use slackless_core::api::SavedMark;
use slackless_core::types::{ChannelId, File, Ts};

use crate::drafts::{now_secs, when_label_with_offset};
use crate::fixtures::Fixtures;

const DAY: u64 = 86_400;
const HOUR: u64 = 3_600;
const MINUTE: u64 = 60;

/// Overdraw past the virtualized Later list's viewport edges (in px) so scrolling and
/// reminder-chip height changes measure smoothly without clipping.
const LATER_LIST_OVERDRAW: f32 = 200.;

type OnCustomDatetimeConfirm = Rc<dyn Fn(u64, String, String, &mut Window, &mut App)>;

struct CustomDatetimeDialogView {
    subtitle: &'static str,
    confirm_label: &'static str,
    date_state: Entity<InputState>,
    time_state: Entity<InputState>,
    on_confirm: OnCustomDatetimeConfirm,
    _subs: Vec<Subscription>,
}

impl CustomDatetimeDialogView {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let d = self.date_state.read(cx).value().trim().to_owned();
        let t = self.time_state.read(cx).value().trim().to_owned();
        let Some(at) = crate::messages::parse_local_schedule(&d, &t) else {
            crate::actions::notify(
                "Invalid date or time",
                "Use YYYY-MM-DD and HH:MM in the future.",
                window,
                cx,
            );
            return;
        };
        let on_confirm = self.on_confirm.clone();
        window.close_dialog(cx);
        on_confirm(at, d, t, window, cx);
    }
}

impl Render for CustomDatetimeDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, bg) = (theme.muted_foreground, theme.background);
        v_flex()
            .gap_3()
            .p_4()
            .child(div().text_xs().text_color(muted).child(self.subtitle))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(muted)
                                    .child("Date"),
                            )
                            .child(
                                crate::ui::forms::single_line_input_box(&self.date_state, cx)
                                    .bg(bg),
                            ),
                    )
                    .child(
                        v_flex()
                            .w(px(120.))
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(muted)
                                    .child("Time"),
                            )
                            .child(
                                crate::ui::forms::single_line_input_box(&self.time_state, cx)
                                    .bg(bg),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        crate::preferences::form_button(
                            Button::new("custom-datetime-cancel")
                                .outline()
                                .label("Cancel"),
                            cx,
                        )
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        crate::preferences::form_button(
                            Button::new("custom-datetime-save")
                                .primary()
                                .label(self.confirm_label),
                            cx,
                        )
                        .debug_selector(|| "custom-datetime-save".to_owned())
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}

/// Open a local date/time dialog (`YYYY-MM-DD`, `HH:MM`) shared by custom reminders and
/// custom message scheduling.
pub fn open_custom_datetime_dialog(
    title: &'static str,
    subtitle: &'static str,
    confirm_label: &'static str,
    window: &mut Window,
    cx: &mut App,
    on_confirm: impl Fn(u64, String, String, &mut Window, &mut App) + 'static,
) {
    let on_confirm: OnCustomDatetimeConfirm = Rc::new(on_confirm);
    let (default_date, default_time) = crate::messages::default_custom_datetime();
    let view = cx.new(|cx| {
        let date_state = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("YYYY-MM-DD");
            s.set_value(default_date, window, cx);
            s
        });
        let time_state = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("HH:MM");
            s.set_value(default_time, window, cx);
            s
        });
        let _subs = vec![
            cx.subscribe_in(
                &date_state,
                window,
                |this: &mut CustomDatetimeDialogView, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &time_state,
                window,
                |this: &mut CustomDatetimeDialogView, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit(window, cx);
                    }
                },
            ),
        ];
        CustomDatetimeDialogView {
            subtitle,
            confirm_label,
            date_state,
            time_state,
            on_confirm,
            _subs,
        }
    });
    let initial_focus = view.read(cx).time_state.read(cx).focus_handle(cx);
    crate::ui::open_dialog_focused(window, cx, initial_focus, move |dialog, _, _| {
        dialog.title(title).w(px(400.)).child(view.clone())
    });
}

/// Open a local date/time dialog for setting a custom reminder due time (`YYYY-MM-DD`, `HH:MM`).
pub fn open_custom_remind_dialog(
    window: &mut Window,
    cx: &mut App,
    on_confirm: impl Fn(u64, &mut Window, &mut App) + 'static,
) {
    open_custom_datetime_dialog(
        "Set a custom reminder",
        "Enter a local date (YYYY-MM-DD) and 24-hour time (HH:MM).",
        "Set reminder",
        window,
        cx,
        move |at, _, _, window, cx| on_confirm(at, window, cx),
    );
}

/// The "Remind me about this" presets offered on messages and Later items.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Remind {
    InTwentyMinutes,
    InOneHour,
    InThreeHours,
    Tomorrow,
    NextWeek,
}

impl Remind {
    pub const ALL: [Remind; 5] = [
        Remind::InTwentyMinutes,
        Remind::InOneHour,
        Remind::InThreeHours,
        Remind::Tomorrow,
        Remind::NextWeek,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Remind::InTwentyMinutes => "In 20 minutes",
            Remind::InOneHour => "In 1 hour",
            Remind::InThreeHours => "In 3 hours",
            Remind::Tomorrow => "Tomorrow at 9:00",
            Remind::NextWeek => "Next week",
        }
    }

    /// Due time in unix seconds, counted from `now` at 09:00 local time for multi-day presets.
    pub fn at(self, now: u64) -> u64 {
        let local_9am_days_ahead = |days_ahead: i64| {
            let now_i = now as i64;
            let off_now = crate::messages::local_utc_offset(now_i);
            let local_day = (now_i + off_now).div_euclid(DAY as i64);
            let target_local = (local_day + days_ahead) * (DAY as i64) + 9 * (HOUR as i64);
            let off_target = crate::messages::local_utc_offset(target_local - off_now);
            (target_local - off_target).max(0) as u64
        };
        match self {
            Remind::InTwentyMinutes => now + 20 * MINUTE,
            Remind::InOneHour => now + HOUR,
            Remind::InThreeHours => now + 3 * HOUR,
            Remind::Tomorrow => local_9am_days_ahead(1),
            Remind::NextWeek => local_9am_days_ahead(7),
        }
    }
}

/// A message view's request to save (or unsave) a message, optionally with a reminder.
#[derive(Clone)]
pub struct SaveRequest {
    pub channel: ChannelId,
    pub ts: Ts,
    pub author: String,
    pub text: String,
    /// `false` removes the item.
    pub saved: bool,
    /// Unix seconds of the reminder, if one was asked for.
    pub due: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum LaterState {
    InProgress,
    Archived,
    Completed,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum LaterFilter {
    #[default]
    All,
    Saved,
    Todos,
}

impl LaterFilter {
    fn matches(self, item: &LaterItem) -> bool {
        match self {
            LaterFilter::All => true,
            LaterFilter::Saved => !item.is_todo,
            LaterFilter::Todos => item.is_todo,
        }
    }
}

fn empty_state_copy(
    tab: LaterState,
    filter: LaterFilter,
) -> (IconName, &'static str, Option<&'static str>) {
    match (tab, filter) {
        (LaterState::InProgress, LaterFilter::Todos) => (
            IconName::ListChecks,
            "No to-dos yet",
            Some("Create a personal to-do or move a saved item here."),
        ),
        (LaterState::Archived, LaterFilter::Todos) => {
            (IconName::Archive, "Archived to-dos show up here.", None)
        }
        (LaterState::Completed, LaterFilter::Todos) => (
            IconName::CircleCheck,
            "Completed to-dos show up here.",
            None,
        ),
        // Slack's empty Saved page.
        (LaterState::InProgress, _) => (
            IconName::Bookmark,
            "Nothing saved yet",
            Some("Save a message to keep it here."),
        ),
        (LaterState::Archived, _) => (IconName::Archive, "Archived items show up here.", None),
        (LaterState::Completed, _) => {
            (IconName::CircleCheck, "Completed items show up here.", None)
        }
    }
}

/// Sentinel channel id used for standalone personal to-dos created directly in Later (`F-CORE-162`).
pub const PERSONAL_TODO_CHANNEL: &str = "TODO";

/// SQLite `local_state` key persisting standalone personal to-dos and moved-to-todo keys per workspace.
pub const LATER_TODOS_LOCAL_KEY: &str = "later_todos";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PersistedTodoItem {
    ts: String,
    text: String,
    state: u8,
    #[serde(default)]
    due: Option<u64>,
    #[serde(default)]
    fired: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PersistedLaterTodos {
    #[serde(default)]
    personal: Vec<PersistedTodoItem>,
    #[serde(default)]
    todo_keys: Vec<(String, String)>,
    #[serde(default)]
    thread_roots: Vec<(String, String, String)>,
}

/// One saved message, saved file, or standalone personal to-do (`F-CORE-161`..`166`).
#[derive(Clone)]
pub struct LaterItem {
    pub workspace: usize,
    pub channel: ChannelId,
    pub ts: Ts,
    /// Conversation label (`# name` / peer names / `"To-dos"` / `"File"`).
    pub label: String,
    pub author: String,
    pub text: String,
    pub state: LaterState,
    /// Reminder time (unix seconds).
    pub due: Option<u64>,
    /// The reminder already fired (overdue items stay listed, flagged red).
    pub fired: bool,
    /// `true` when this item is a personal To-do or moved from Saved to To-dos (`F-CORE-162`, `165`).
    pub is_todo: bool,
    /// Hydrated file metadata when this item is a saved file (`ts` is empty and not a personal to-do).
    pub file: Option<File>,
}

impl LaterItem {
    fn is(&self, workspace: usize, channel: &ChannelId, ts: &Ts) -> bool {
        self.workspace == workspace && self.channel == *channel && self.ts == *ts
    }

    fn key(&self) -> LaterKey {
        LaterKey {
            workspace: self.workspace,
            channel: self.channel.clone(),
            ts: self.ts.clone(),
        }
    }

    pub fn is_personal_todo(&self) -> bool {
        self.channel.as_str() == PERSONAL_TODO_CHANNEL
    }

    /// `true` when this item represents a saved Slack file (`item_type=file`, empty `ts`).
    pub fn is_file(&self) -> bool {
        self.ts.as_str().is_empty() && !self.is_personal_todo()
    }
}

/// A Later item's identity, what the row actions capture instead of a position that a save
/// or a refresh landing meanwhile can shift onto another item.
#[derive(Clone, PartialEq, Eq)]
struct LaterKey {
    workspace: usize,
    channel: ChannelId,
    ts: Ts,
}

fn later_row_fingerprint(item: &LaterItem) -> u64 {
    let mut hasher = DefaultHasher::new();
    item.state.hash(&mut hasher);
    item.due.hash(&mut hasher);
    item.fired.hash(&mut hasher);
    item.is_todo.hash(&mut hasher);
    item.author.hash(&mut hasher);
    item.label.hash(&mut hasher);
    item.text.hash(&mut hasher);
    if let Some(file) = &item.file {
        file.id.as_str().hash(&mut hasher);
        file.title.hash(&mut hasher);
        file.name.hash(&mut hasher);
        file.filetype.hash(&mut hasher);
        file.pretty_type.hash(&mut hasher);
    }
    hasher.finish()
}

pub enum LaterEvent {
    Open {
        workspace: usize,
        channel: ChannelId,
        ts: Ts,
    },
    /// An item was removed from Later; message views drop their saved marker and live mode
    /// calls `saved.delete`.
    Unsaved {
        workspace: usize,
        channel: ChannelId,
        ts: Ts,
    },
    /// State or reminder changed on a Later item; live mode calls `saved.update`.
    Update {
        workspace: usize,
        channel: ChannelId,
        ts: Ts,
        mark: Option<SavedMark>,
        date_due: Option<Option<u64>>,
    },
    /// Clear all completed items; live mode calls `saved.clearCompleted`.
    ClearCompleted {
        workspace: usize,
    },
    /// Counts changed (the sidebar's Later row).
    Changed,
    /// Open Saved / Later in a standalone pop-out window (`F-SHELL-149`).
    PopOut,
    Close,
}

pub struct LaterView {
    workspace: usize,
    tab: LaterState,
    filter: LaterFilter,
    creating_todo: bool,
    todo_input: Option<Entity<TextareaState>>,
    todo_seq: u32,
    items: Vec<LaterItem>,
    /// Workspaces already seeded from fixtures.
    seeded: HashSet<usize>,
    /// Persisted `(channel, ts)` keys of saved items moved to To-dos, retained across `replace_live`.
    persisted_todo_keys: HashMap<usize, HashSet<(ChannelId, Ts)>>,
    /// Parent thread root (`thread_ts != ts`) remembered for saved thread replies so opening them
    /// navigates straight into their thread panel instead of only revealing in the main transcript.
    thread_roots: HashMap<(usize, ChannelId, Ts), Ts>,
    /// Workspaces whose local persisted to-dos have already been hydrated from SQLite.
    hydrated_todos: HashSet<usize>,
    /// Virtualized GPUI `ListState` backing the visible rows of the active tab/filter.
    list_state: ListState,
    /// Indices into `self.items` currently shown by `list_state`.
    visible_indices: Vec<usize>,
    /// Row identities matching `visible_indices` for surgical `ListState::splice` diffs.
    synced_keys: Vec<LaterKey>,
    /// Visual fingerprints matching `visible_indices` for in-place `remeasure_items`.
    synced_fingerprints: Vec<u64>,
    /// `(workspace, tab, filter)` last synced into `list_state`.
    synced_scope: (usize, LaterState, LaterFilter),
    /// Forces a full `list_state.reset` on the next render after a tab/filter/workspace switch.
    list_needs_reset: bool,
}

impl EventEmitter<LaterEvent> for LaterView {}

impl LaterView {
    pub fn new(cx: &mut App) -> Entity<LaterView> {
        cx.new(|_| LaterView {
            workspace: 0,
            tab: LaterState::InProgress,
            filter: LaterFilter::All,
            creating_todo: false,
            todo_input: None,
            todo_seq: 0,
            items: Vec::new(),
            seeded: HashSet::new(),
            persisted_todo_keys: HashMap::new(),
            thread_roots: HashMap::new(),
            hydrated_todos: HashSet::new(),
            list_state: ListState::new(0, ListAlignment::Top, px(LATER_LIST_OVERDRAW)),
            visible_indices: Vec::new(),
            synced_keys: Vec::new(),
            synced_fingerprints: Vec::new(),
            synced_scope: (0, LaterState::InProgress, LaterFilter::All),
            list_needs_reset: true,
        })
    }

    /// Remember (or clear) the parent thread root `thread_ts` for a saved thread reply so
    /// opening it later opens the thread panel on `(channel, thread_ts)` and reveals `ts`.
    pub fn set_thread_root(
        &mut self,
        workspace: usize,
        channel: ChannelId,
        ts: Ts,
        thread_ts: Option<Ts>,
    ) {
        let key = (workspace, channel, ts.clone());
        if let Some(root) = thread_ts.filter(|root| !root.as_str().is_empty() && *root != ts) {
            self.thread_roots.insert(key, root);
        } else {
            self.thread_roots.remove(&key);
        }
    }

    /// Look up the remembered parent thread root for a saved thread reply `(workspace, channel, ts)`.
    pub fn thread_root_for(&self, workspace: usize, channel: &ChannelId, ts: &Ts) -> Option<Ts> {
        self.thread_roots
            .get(&(workspace, channel.clone(), ts.clone()))
            .cloned()
    }

    /// Create a standalone personal to-do item in the current workspace (`F-CORE-162`).
    pub fn add_todo(&mut self, text: String, cx: &mut Context<Self>) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        self.todo_seq = self.todo_seq.wrapping_add(1);
        let ts = Ts::from(format!("{}.{:06}", now_secs(), self.todo_seq));
        self.items.insert(
            0,
            LaterItem {
                workspace: self.workspace,
                channel: ChannelId::from(PERSONAL_TODO_CHANNEL),
                ts,
                label: "To-dos".to_owned(),
                author: "Personal to-do".to_owned(),
                text: trimmed.to_owned(),
                state: LaterState::InProgress,
                due: None,
                fired: false,
                is_todo: true,
                file: None,
            },
        );
        if self.tab != LaterState::InProgress {
            self.tab = LaterState::InProgress;
            self.list_needs_reset = true;
        }
        if self.filter == LaterFilter::Saved {
            self.filter = LaterFilter::All;
            self.list_needs_reset = true;
        }
        cx.emit(LaterEvent::Changed);
        cx.notify();
    }

    /// Toggle whether item `key` lives in To-dos or Saved (`F-CORE-165`).
    fn toggle_todo(&mut self, key: &LaterKey, cx: &mut Context<Self>) {
        let toggled = if let Some(item) = self.item_mut(key) {
            if item.is_personal_todo() {
                return;
            }
            item.is_todo = !item.is_todo;
            Some((
                item.workspace,
                item.channel.clone(),
                item.ts.clone(),
                item.is_todo,
            ))
        } else {
            None
        };
        if let Some((ws, channel, ts, is_todo)) = toggled {
            let set = self.persisted_todo_keys.entry(ws).or_default();
            if is_todo {
                set.insert((channel, ts));
            } else {
                set.remove(&(channel, ts));
            }
            cx.emit(LaterEvent::Changed);
            cx.notify();
        }
    }

    /// Whether `workspace`'s local to-dos have already been loaded from SQLite.
    pub fn todos_hydrated(&self, workspace: usize) -> bool {
        self.hydrated_todos.contains(&workspace)
    }

    /// Mark `workspace` as hydrated so repeated workspace visits do not re-read SQLite.
    pub fn mark_todos_hydrated(&mut self, workspace: usize) {
        self.hydrated_todos.insert(workspace);
    }

    /// Serialize `workspace`'s standalone personal to-dos and moved-to-todo saved item keys as JSON
    /// for persistence in SQLite `local_state`.
    pub fn export_local_todos(&self, workspace: usize) -> String {
        let personal: Vec<PersistedTodoItem> = self
            .items
            .iter()
            .filter(|item| item.workspace == workspace && item.is_personal_todo())
            .map(|item| PersistedTodoItem {
                ts: item.ts.as_str().to_owned(),
                text: item.text.clone(),
                state: match item.state {
                    LaterState::InProgress => 0,
                    LaterState::Archived => 1,
                    LaterState::Completed => 2,
                },
                due: item.due,
                fired: item.fired,
            })
            .collect();
        let mut keys: HashSet<(String, String)> = self
            .persisted_todo_keys
            .get(&workspace)
            .into_iter()
            .flatten()
            .map(|(ch, ts)| (ch.as_str().to_owned(), ts.as_str().to_owned()))
            .collect();
        for item in &self.items {
            if item.workspace == workspace && item.is_todo && !item.is_personal_todo() {
                keys.insert((
                    item.channel.as_str().to_owned(),
                    item.ts.as_str().to_owned(),
                ));
            }
        }
        let mut todo_keys: Vec<(String, String)> = keys.into_iter().collect();
        todo_keys.sort();
        let mut thread_roots: Vec<(String, String, String)> = self
            .thread_roots
            .iter()
            .filter(|((ws, _, _), _)| *ws == workspace)
            .map(|((_, ch, ts), root)| {
                (
                    ch.as_str().to_owned(),
                    ts.as_str().to_owned(),
                    root.as_str().to_owned(),
                )
            })
            .collect();
        thread_roots.sort();
        let payload = PersistedLaterTodos {
            personal,
            todo_keys,
            thread_roots,
        };
        serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned())
    }

    /// Hydrate `workspace`'s standalone personal to-dos and moved-to-todo saved item keys from JSON.
    pub fn import_local_todos(&mut self, workspace: usize, json: &str, cx: &mut Context<Self>) {
        let Ok(payload) = serde_json::from_str::<PersistedLaterTodos>(json) else {
            return;
        };
        let keys: HashSet<(ChannelId, Ts)> = payload
            .todo_keys
            .into_iter()
            .filter(|(ch, _)| !ch.is_empty() && ch != PERSONAL_TODO_CHANNEL)
            .map(|(ch, ts)| (ChannelId::from(ch), Ts::from(ts)))
            .collect();
        for item in &mut self.items {
            if item.workspace == workspace
                && !item.is_personal_todo()
                && keys.contains(&(item.channel.clone(), item.ts.clone()))
            {
                item.is_todo = true;
            }
        }
        self.persisted_todo_keys
            .entry(workspace)
            .or_default()
            .extend(keys);
        for (ch, ts, root) in payload.thread_roots {
            if ch.is_empty()
                || ch == PERSONAL_TODO_CHANNEL
                || ts.is_empty()
                || root.is_empty()
                || root == ts
            {
                continue;
            }
            self.thread_roots
                .entry((workspace, ChannelId::from(ch), Ts::from(ts)))
                .or_insert_with(|| Ts::from(root));
        }
        let existing_personal_ts: HashSet<Ts> = self
            .items
            .iter()
            .filter(|item| item.workspace == workspace && item.is_personal_todo())
            .map(|item| item.ts.clone())
            .collect();
        for todo in payload.personal {
            if todo.text.trim().is_empty() || todo.ts.is_empty() {
                continue;
            }
            let ts = Ts::from(todo.ts);
            if existing_personal_ts.contains(&ts) {
                continue;
            }
            let state = match todo.state {
                1 => LaterState::Archived,
                2 => LaterState::Completed,
                _ => LaterState::InProgress,
            };
            self.items.push(LaterItem {
                workspace,
                channel: ChannelId::from(PERSONAL_TODO_CHANNEL),
                ts,
                label: "To-dos".to_owned(),
                author: "Personal to-do".to_owned(),
                text: todo.text,
                state,
                due: todo.due,
                fired: todo.fired,
                is_todo: true,
                file: None,
            });
        }
        cx.notify();
    }

    pub fn set_workspace(&mut self, workspace: usize, cx: &mut Context<Self>) {
        if self.workspace != workspace {
            self.workspace = workspace;
            self.creating_todo = false;
            self.todo_input = None;
            self.list_needs_reset = true;
            cx.emit(LaterEvent::Changed);
            cx.notify();
        }
    }

    /// Replace `workspace`'s saved list with live items fetched from Slack (`saved.list`),
    /// keeping `fired` flags only for reminders whose `due` timestamp did not move forward,
    /// and preserving `fired = false` for already-tracked unfired reminders even if their
    /// `due` timestamp passed before `take_due` ran.
    pub fn replace_live(
        &mut self,
        workspace: usize,
        incoming: Vec<LaterItem>,
        cx: &mut Context<Self>,
    ) {
        self.replace_live_at(workspace, incoming, now_secs(), cx);
    }

    fn replace_live_at(
        &mut self,
        workspace: usize,
        mut incoming: Vec<LaterItem>,
        now: u64,
        cx: &mut Context<Self>,
    ) {
        let existing_reminders: std::collections::HashMap<(ChannelId, Ts), (Option<u64>, bool)> =
            self.items
                .iter()
                .filter(|item| item.workspace == workspace && !item.is_personal_todo())
                .map(|item| {
                    (
                        (item.channel.clone(), item.ts.clone()),
                        (item.due, item.fired),
                    )
                })
                .collect();
        let mut moved_to_todos: HashSet<(ChannelId, Ts)> = self
            .items
            .iter()
            .filter(|item| item.workspace == workspace && item.is_todo && !item.is_personal_todo())
            .map(|item| (item.channel.clone(), item.ts.clone()))
            .collect();
        if let Some(persisted) = self.persisted_todo_keys.get(&workspace) {
            moved_to_todos.extend(persisted.iter().cloned());
        }
        for item in &mut incoming {
            item.workspace = workspace;
            let key = (item.channel.clone(), item.ts.clone());
            let prev = existing_reminders.get(&key).copied();
            let same_fired_due =
                prev.is_some_and(|(prev_due, fired)| fired && prev_due == item.due);
            let was_unfired = prev.is_some_and(|(prev_due, fired)| !fired && prev_due.is_some());
            item.fired = same_fired_due || (!was_unfired && item.due.is_some_and(|due| due <= now));
            if moved_to_todos.contains(&key) {
                item.is_todo = true;
            }
        }
        // Keep other workspaces' items and this workspace's local personal to-dos (`TODO`).
        let incoming_keys: HashSet<(ChannelId, Ts)> = incoming
            .iter()
            .map(|item| (item.channel.clone(), item.ts.clone()))
            .collect();
        self.thread_roots.retain(|(ws, ch, ts), _| {
            *ws != workspace || incoming_keys.contains(&(ch.clone(), ts.clone()))
        });
        self.items
            .retain(|item| item.workspace != workspace || item.is_personal_todo());
        self.items.extend(incoming);
        cx.emit(LaterEvent::Changed);
        cx.notify();
    }

    /// Seed workspace `workspace` with saved fixture messages (once per workspace): the
    /// newest messages of its first conversations, in every tab and due state.
    pub fn seed(&mut self, workspace: usize, fixtures: &Fixtures, cx: &mut Context<Self>) {
        if !self.seeded.insert(workspace) {
            return;
        }
        let now = now_secs();
        let plans = [
            (LaterState::InProgress, Some(now + 2 * HOUR)),
            (LaterState::InProgress, Some(now.saturating_sub(HOUR))),
            (LaterState::InProgress, None),
            (LaterState::Completed, None),
            (LaterState::Archived, None),
        ];
        let conversations = fixtures.channels.iter().chain(&fixtures.dms);
        let picks = conversations.filter_map(|conversation| {
            let message = fixtures
                .messages
                .get(&conversation.id)?
                .iter()
                .rev()
                .find(|message| message.user.is_some() && !message.text.is_empty())?;
            Some((conversation, message))
        });
        for ((conversation, message), (state, due)) in picks.zip(plans) {
            let author = message
                .user
                .as_ref()
                .map(|user| fixtures.user_name(user).to_owned())
                .unwrap_or_default();
            self.items.push(LaterItem {
                workspace,
                channel: conversation.id.clone(),
                ts: message.ts.clone(),
                label: fixtures.conversation_label(conversation),
                author,
                text: fixtures.preview(message),
                state,
                due,
                // A seeded overdue reminder shows as overdue without notifying at startup.
                fired: due.is_some_and(|due| due <= now),
                is_todo: false,
                file: None,
            });
            self.set_thread_root(
                workspace,
                conversation.id.clone(),
                message.ts.clone(),
                message.thread_ts.clone(),
            );
        }
        cx.emit(LaterEvent::Changed);
        cx.notify();
    }

    /// Apply a message view's save request in `workspace` (conversation `label`).
    pub fn save(
        &mut self,
        request: SaveRequest,
        workspace: usize,
        label: String,
        cx: &mut Context<Self>,
    ) {
        let existing = self
            .items
            .iter()
            .position(|item| item.is(workspace, &request.channel, &request.ts));
        match (request.saved, existing) {
            (false, existing) => {
                if let Some(ix) = existing {
                    self.items.remove(ix);
                }
                self.thread_roots
                    .remove(&(workspace, request.channel.clone(), request.ts.clone()));
                if let Some(set) = self.persisted_todo_keys.get_mut(&workspace) {
                    set.remove(&(request.channel, request.ts));
                }
            }
            (true, Some(ix)) => {
                let item = &mut self.items[ix];
                item.state = LaterState::InProgress;
                if request.due.is_some() {
                    item.due = request.due;
                    item.fired = false;
                }
            }
            (true, None) => self.items.insert(
                0,
                LaterItem {
                    workspace,
                    channel: request.channel,
                    ts: request.ts,
                    label,
                    author: request.author,
                    text: request.text,
                    state: LaterState::InProgress,
                    due: request.due,
                    fired: false,
                    is_todo: false,
                    file: None,
                },
            ),
        }
        cx.emit(LaterEvent::Changed);
        cx.notify();
    }

    /// Optimistically add or restore a saved file item in `workspace` (e.g. from `FilesPage`).
    pub fn add_saved_file(
        &mut self,
        workspace: usize,
        file_id: String,
        name: String,
        owner_label: String,
        file: Option<File>,
        cx: &mut Context<Self>,
    ) {
        let channel = ChannelId::from(file_id);
        let ts = Ts::from("");
        if let Some(item) = self
            .items
            .iter_mut()
            .find(|item| item.is(workspace, &channel, &ts))
        {
            item.state = LaterState::InProgress;
            if file.is_some() {
                item.file = file;
            }
            if !name.is_empty() {
                item.author = name;
            }
            if !owner_label.is_empty() {
                item.label = owner_label;
            }
        } else {
            let display = if name.is_empty() {
                "Saved file".to_owned()
            } else {
                name
            };
            let label = if owner_label.is_empty() {
                "File".to_owned()
            } else {
                owner_label
            };
            let text = file
                .as_ref()
                .and_then(|f| {
                    f.pretty_type
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or(f.filetype.as_deref().filter(|s| !s.is_empty()))
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            self.items.insert(
                0,
                LaterItem {
                    workspace,
                    channel,
                    ts,
                    label,
                    author: display,
                    text,
                    state: LaterState::InProgress,
                    due: None,
                    fired: false,
                    is_todo: false,
                    file,
                },
            );
        }
        cx.emit(LaterEvent::Changed);
        cx.notify();
    }

    /// Optimistically remove a saved file item from `workspace` (e.g. unsaved from `FilesPage`).
    pub fn remove_saved_file(&mut self, workspace: usize, file_id: &str, cx: &mut Context<Self>) {
        let before = self.items.len();
        self.items.retain(|item| {
            !(item.workspace == workspace && item.is_file() && item.channel.as_str() == file_id)
        });
        if let Some(set) = self.persisted_todo_keys.get_mut(&workspace) {
            set.remove(&(ChannelId::from(file_id), Ts::from("")));
        }
        if self.items.len() != before {
            cx.emit(LaterEvent::Changed);
            cx.notify();
        }
    }

    /// Look up cached file metadata for a saved file item in `workspace`.
    pub fn file_for(&self, workspace: usize, file_id: &str) -> Option<File> {
        self.items
            .iter()
            .find(|item| {
                item.workspace == workspace && item.is_file() && item.channel.as_str() == file_id
            })
            .and_then(|item| item.file.clone())
    }

    /// Active (`InProgress`) saved message ids of `workspace`, for the message views' saved markers.
    pub fn saved_in(&self, workspace: usize) -> Vec<(ChannelId, Ts)> {
        self.items
            .iter()
            .filter(|item| {
                item.workspace == workspace
                    && item.state == LaterState::InProgress
                    && !item.is_personal_todo()
                    && !item.ts.as_str().is_empty()
            })
            .map(|item| (item.channel.clone(), item.ts.clone()))
            .collect()
    }

    /// Active (`InProgress`) saved file IDs of `workspace`, for `FilesPage`'s saved markers.
    pub fn saved_files_in(&self, workspace: usize) -> HashSet<String> {
        self.items
            .iter()
            .filter(|item| {
                item.workspace == workspace
                    && item.state == LaterState::InProgress
                    && item.is_file()
            })
            .map(|item| item.channel.as_str().to_owned())
            .collect()
    }

    /// Items still in progress in the active workspace (the sidebar's Later count).
    pub fn in_progress_count(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.workspace == self.workspace && item.state == LaterState::InProgress)
            .count()
    }

    /// In-progress items whose reminder is due at `now` and has not fired yet; marks them
    /// fired.
    pub fn take_due(&mut self, now: u64, cx: &mut Context<Self>) -> Vec<LaterItem> {
        let due: Vec<LaterItem> = self
            .items
            .iter_mut()
            .filter(|item| {
                item.state == LaterState::InProgress
                    && !item.fired
                    && item.due.is_some_and(|due| due <= now)
            })
            .map(|item| {
                item.fired = true;
                item.clone()
            })
            .collect();
        if !due.is_empty() {
            if due.iter().any(LaterItem::is_personal_todo) {
                cx.emit(LaterEvent::Changed);
            }
            cx.notify();
        }
        due
    }

    pub fn show(&mut self, tab: LaterState, cx: &mut Context<Self>) {
        if self.tab != tab {
            self.tab = tab;
            self.list_needs_reset = true;
            cx.notify();
        }
    }

    /// The item `key` names, if it is still listed.
    fn item_mut(&mut self, key: &LaterKey) -> Option<&mut LaterItem> {
        self.items
            .iter_mut()
            .find(|item| item.is(key.workspace, &key.channel, &key.ts))
    }

    fn set_state(&mut self, key: &LaterKey, state: LaterState, cx: &mut Context<Self>) {
        let Some(item) = self.item_mut(key) else {
            return;
        };
        let prev = item.state;
        item.state = state;
        let mark = match (prev, state) {
            (_, LaterState::Completed) => SavedMark::Completed,
            (_, LaterState::Archived) => SavedMark::Archived,
            (LaterState::Archived, LaterState::InProgress) => SavedMark::Unarchived,
            _ => SavedMark::Uncompleted,
        };
        cx.emit(LaterEvent::Update {
            workspace: item.workspace,
            channel: item.channel.clone(),
            ts: item.ts.clone(),
            mark: Some(mark),
            date_due: None,
        });
        cx.emit(LaterEvent::Changed);
        cx.notify();
    }

    fn set_due(&mut self, key: &LaterKey, due: Option<u64>, cx: &mut Context<Self>) {
        let Some(item) = self.item_mut(key) else {
            return;
        };
        item.due = due;
        item.fired = false;
        cx.emit(LaterEvent::Update {
            workspace: item.workspace,
            channel: item.channel.clone(),
            ts: item.ts.clone(),
            mark: None,
            date_due: Some(due),
        });
        cx.notify();
    }

    fn remove(&mut self, key: &LaterKey, cx: &mut Context<Self>) {
        let Some(ix) = self
            .items
            .iter()
            .position(|item| item.is(key.workspace, &key.channel, &key.ts))
        else {
            return;
        };
        let item = self.items.remove(ix);
        self.thread_roots
            .remove(&(item.workspace, item.channel.clone(), item.ts.clone()));
        if let Some(set) = self.persisted_todo_keys.get_mut(&item.workspace) {
            set.remove(&(item.channel.clone(), item.ts.clone()));
        }
        cx.emit(LaterEvent::Unsaved {
            workspace: item.workspace,
            channel: item.channel,
            ts: item.ts,
        });
        cx.emit(LaterEvent::Changed);
        cx.notify();
    }

    fn clear_completed(&mut self, cx: &mut Context<Self>) {
        let ws = self.workspace;
        let filter = self.filter;
        let mut removed_any = false;
        let mut removed_remote: Vec<(ChannelId, Ts)> = Vec::new();
        let mut kept_remote_completed = false;
        self.items.retain(|item| {
            if item.workspace != ws || item.state != LaterState::Completed {
                return true;
            }
            let in_filter = match filter {
                LaterFilter::All => true,
                LaterFilter::Saved => !item.is_todo,
                LaterFilter::Todos => item.is_todo,
            };
            if in_filter {
                removed_any = true;
                if !item.is_personal_todo() {
                    removed_remote.push((item.channel.clone(), item.ts.clone()));
                }
                false
            } else {
                if !item.is_personal_todo() {
                    kept_remote_completed = true;
                }
                true
            }
        });
        if !removed_any {
            return;
        }
        for (ch, ts) in &removed_remote {
            self.thread_roots.remove(&(ws, ch.clone(), ts.clone()));
        }
        if let Some(set) = self.persisted_todo_keys.get_mut(&ws) {
            for pair in &removed_remote {
                set.remove(pair);
            }
        }
        if !removed_remote.is_empty() {
            if filter == LaterFilter::Todos || kept_remote_completed {
                for (channel, ts) in removed_remote {
                    cx.emit(LaterEvent::Unsaved {
                        workspace: ws,
                        channel,
                        ts,
                    });
                }
            } else {
                cx.emit(LaterEvent::ClearCompleted { workspace: ws });
            }
        }
        cx.emit(LaterEvent::Changed);
        cx.notify();
    }

    /// Snapshot of currently shown Later items for a popped-out window (`F-SHELL-149`).
    pub fn items_for_popout(&self) -> Vec<LaterItem> {
        let ws = self.workspace;
        let tab = self.tab;
        self.items
            .iter()
            .filter(|item| item.workspace == ws && item.state == tab)
            .cloned()
            .collect()
    }

    #[cfg(test)]
    fn count(&self, state: LaterState) -> usize {
        self.items
            .iter()
            .filter(|item| item.workspace == self.workspace && item.state == state)
            .count()
    }

    fn submit_todo_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.todo_input.clone() else {
            return;
        };
        let text = input.read(cx).value().to_string();
        if !text.trim().is_empty() {
            self.add_todo(text, cx);
            input.update(cx, |st, cx| {
                st.set_value(String::new(), window, cx);
            });
            self.creating_todo = false;
            cx.notify();
        }
    }

    fn cancel_todo_composer(&mut self, cx: &mut Context<Self>) {
        self.creating_todo = false;
        self.todo_input = None;
        cx.notify();
    }

    /// The reminder dropdown of item `key`: the presets plus "Remove reminder" when one is set.
    fn reminder_button(
        &self,
        key: Rc<LaterKey>,
        has_due: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let this = cx.weak_entity();
        let id = SharedString::from(format!("later-remind-{}-{}", key.channel, key.ts.as_str()));
        Button::new(id)
            .debug_selector(|| format!("later-remind-{}-{}", key.channel, key.ts.as_str()))
            .ghost()
            .with_size(Size::Small)
            .icon(IconName::AlarmClock)
            .tooltip("Remind me")
            .dropdown_menu(move |mut menu, _, _| {
                for remind in Remind::ALL {
                    let this = this.clone();
                    let key = Rc::clone(&key);
                    menu = menu.item(PopupMenuItem::new(remind.label()).on_click(
                        move |_, _, cx| {
                            this.update(cx, |view, cx| {
                                view.set_due(&key, Some(remind.at(now_secs())), cx)
                            })
                            .ok();
                        },
                    ));
                }
                let custom_this = this.clone();
                let custom_key = Rc::clone(&key);
                menu = menu.separator().item(
                    PopupMenuItem::new("Custom\u{2026}")
                        .icon(IconName::Calendar)
                        .on_click(move |_, window, cx| {
                            let this = custom_this.clone();
                            let key = Rc::clone(&custom_key);
                            open_custom_remind_dialog(window, cx, move |due, _, cx| {
                                this.update(cx, |view, cx| view.set_due(&key, Some(due), cx))
                                    .ok();
                            });
                        }),
                );
                if has_due {
                    let this = this.clone();
                    let key = Rc::clone(&key);
                    menu = menu.separator().item(
                        PopupMenuItem::new("Remove reminder")
                            .icon(IconName::BellOff)
                            .on_click(move |_, _, cx| {
                                this.update(cx, |view, cx| view.set_due(&key, None, cx))
                                    .ok();
                            }),
                    );
                }
                menu
            })
    }

    /// Synchronize `self.list_state` against the active `(workspace, tab, filter)` slice.
    /// Resets on tab/filter/workspace switch, splices surgically on add/remove/archive/complete,
    /// and remeasures individual rows on in-place due-chip/state updates.
    fn sync_visible_rows(&mut self) -> (usize, usize, usize) {
        let scope = (self.workspace, self.tab, self.filter);
        let mut in_progress_count = 0usize;
        let mut archived_count = 0usize;
        let mut completed_count = 0usize;
        let mut new_indices = Vec::new();
        let mut new_keys = Vec::new();
        let mut new_fingerprints = Vec::new();
        for (ix, item) in self.items.iter().enumerate() {
            if item.workspace != scope.0 || !scope.2.matches(item) {
                continue;
            }
            match item.state {
                LaterState::InProgress => in_progress_count += 1,
                LaterState::Archived => archived_count += 1,
                LaterState::Completed => completed_count += 1,
            }
            if item.state == scope.1 {
                new_indices.push(ix);
                new_keys.push(item.key());
                new_fingerprints.push(later_row_fingerprint(item));
            }
        }

        let old_len = self.synced_keys.len();
        let new_len = new_keys.len();
        if self.list_needs_reset
            || self.synced_scope != scope
            || old_len == 0
            || new_len == 0
            || self.list_state.item_count() != old_len
        {
            self.list_state.reset(new_len);
            self.list_needs_reset = false;
        } else if self.synced_keys == new_keys {
            for pos in 0..new_len {
                if self.synced_fingerprints.get(pos) != new_fingerprints.get(pos) {
                    self.list_state.remeasure_items(pos..pos + 1);
                }
            }
        } else {
            let prefix = self
                .synced_keys
                .iter()
                .zip(new_keys.iter())
                .take_while(|(a, b)| a == b)
                .count();
            let old_tail = &self.synced_keys[prefix..];
            let new_tail = &new_keys[prefix..];
            let suffix = old_tail
                .iter()
                .rev()
                .zip(new_tail.iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            let old_end = old_len - suffix;
            let new_mid = new_len - prefix - suffix;
            if prefix == 0 && suffix == 0 {
                self.list_state.reset(new_len);
            } else {
                let was_at_top = {
                    let top = self.list_state.logical_scroll_top();
                    top.item_ix == 0 && top.offset_in_item == px(0.)
                };
                self.list_state.splice(prefix..old_end, new_mid);
                if was_at_top && prefix == 0 && old_end == 0 && new_mid > 0 {
                    self.list_state.scroll_to(ListOffset {
                        item_ix: 0,
                        offset_in_item: px(0.),
                    });
                }
                for pos in 0..prefix {
                    if self.synced_fingerprints.get(pos) != new_fingerprints.get(pos) {
                        self.list_state.remeasure_items(pos..pos + 1);
                    }
                }
                for tail_offset in 0..suffix {
                    let old_pos = old_end + tail_offset;
                    let new_pos = prefix + new_mid + tail_offset;
                    if self.synced_fingerprints.get(old_pos) != new_fingerprints.get(new_pos) {
                        self.list_state.remeasure_items(new_pos..new_pos + 1);
                    }
                }
            }
        }

        self.visible_indices = new_indices;
        self.synced_keys = new_keys;
        self.synced_fingerprints = new_fingerprints;
        self.synced_scope = scope;
        (in_progress_count, archived_count, completed_count)
    }

    /// Render one virtualized row at `list_ix` for `gpui::list`.
    fn render_list_row(
        &self,
        list_ix: usize,
        now: u64,
        offset_secs: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(&ix) = self.visible_indices.get(list_ix) else {
            return div().into_any_element();
        };
        let Some(item) = self.items.get(ix) else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let (border, muted, link, hover, danger) = (
            theme.border,
            theme.muted_foreground,
            theme.link,
            theme.accent,
            theme.danger,
        );
        let due_chip = item.due.map(|due| {
            let overdue = due <= now && item.state == LaterState::InProgress;
            let color = if overdue { danger } else { muted };
            let text = if overdue {
                format!("Overdue: {}", when_label_with_offset(due, now, offset_secs))
            } else {
                format!("Due {}", when_label_with_offset(due, now, offset_secs))
            };
            h_flex()
                .flex_none()
                .items_center()
                .gap_1()
                .px_1p5()
                .rounded_md()
                .text_xs()
                .text_color(color)
                .bg(color.opacity(0.12))
                .child(
                    Icon::new(IconName::AlarmClock)
                        .text_color(color)
                        .size(px(12.)),
                )
                .child(text)
        });
        let mut actions = h_flex().flex_none().gap_0p5();
        let key = Rc::new(item.key());
        match item.state {
            LaterState::InProgress => {
                let complete_key = Rc::clone(&key);
                let archive_key = Rc::clone(&key);
                actions = actions
                    .child(
                        Button::new(("later-complete", ix))
                            .debug_selector(move || format!("later-complete-{ix}"))
                            .ghost()
                            .with_size(Size::Small)
                            .icon(IconName::CircleCheck)
                            .tooltip("Mark complete")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_state(&complete_key, LaterState::Completed, cx);
                            })),
                    )
                    .child(self.reminder_button(Rc::clone(&key), item.due.is_some(), cx))
                    .child(
                        Button::new(("later-archive", ix))
                            .debug_selector(move || format!("later-archive-{ix}"))
                            .ghost()
                            .with_size(Size::Small)
                            .icon(IconName::Archive)
                            .tooltip("Archive")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_state(&archive_key, LaterState::Archived, cx);
                            })),
                    );
            }
            LaterState::Archived | LaterState::Completed => {
                let restore_key = Rc::clone(&key);
                actions = actions.child(
                    Button::new(("later-restore", ix))
                        .debug_selector(move || format!("later-restore-{ix}"))
                        .ghost()
                        .with_size(Size::Small)
                        .icon(IconName::RotateCcw)
                        .tooltip("Move to in progress")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_state(&restore_key, LaterState::InProgress, cx);
                        })),
                );
            }
        }
        let is_personal_todo = item.is_personal_todo();
        let is_file = item.is_file();
        let is_todo_item = item.is_todo;
        let todo_key = Rc::clone(&key);
        let remove_key = Rc::clone(&key);
        actions = actions
            .when(!is_personal_todo, |actions| {
                actions.child(
                    Button::new(("later-toggle-todo", ix))
                        .debug_selector(move || format!("later-toggle-todo-{ix}"))
                        .ghost()
                        .with_size(Size::Small)
                        .icon(if is_todo_item {
                            IconName::Bookmark
                        } else {
                            IconName::ListChecks
                        })
                        .tooltip(if is_todo_item {
                            "Move to Saved"
                        } else {
                            "Move to To-dos"
                        })
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.toggle_todo(&todo_key, cx)),
                        ),
                )
            })
            .child(
                Button::new(("later-remove", ix))
                    .debug_selector(move || format!("later-remove-{ix}"))
                    .ghost()
                    .with_size(Size::Small)
                    .icon(IconName::Trash)
                    .tooltip("Remove from Later")
                    .on_click(cx.listener(move |this, _, _, cx| this.remove(&remove_key, cx))),
            );
        let completed = item.state == LaterState::Completed;
        let row_icon = if is_file {
            item.file
                .as_ref()
                .map(|f| crate::files::file_icon(f, cx).0)
                .unwrap_or(IconName::File)
        } else if completed {
            IconName::BookmarkCheck
        } else {
            IconName::Bookmark
        };
        let (heading, sublabel, body_text) = if is_file {
            let file_title = item.file.as_ref().and_then(|f| {
                f.title
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or(f.name.as_deref().filter(|s| !s.is_empty()))
            });
            let heading = file_title
                .map(str::to_owned)
                .or_else(|| {
                    (!item.author.is_empty() && item.author != "Saved message")
                        .then(|| item.author.clone())
                })
                .unwrap_or_else(|| "Saved file".to_owned());
            let sublabel = if !item.label.is_empty() && item.label != item.channel.as_str() {
                item.label.clone()
            } else {
                "File".to_owned()
            };
            (heading, sublabel, item.text.replace('\n', " "))
        } else {
            (
                item.author.clone(),
                format!("in {}", item.label),
                item.text.replace('\n', " "),
            )
        };
        let row_group = SharedString::from(format!("later-row-grp-{ix}"));
        h_flex()
            .id(("later-row", ix))
            .group(row_group.clone())
            .w_full()
            .items_start()
            .gap_3()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(border)
            .hover(|el| el.bg(hover))
            .child(
                h_flex()
                    .id(("later-row-open", ix))
                    .debug_selector(move || format!("later-row-open-{ix}"))
                    .flex_1()
                    .min_w_0()
                    .items_start()
                    .gap_3()
                    .cursor_pointer()
                    .child(
                        Icon::new(row_icon)
                            .text_color(if completed { muted } else { link })
                            .size(px(16.)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .when(completed && is_file, |el| {
                                                el.text_color(muted).line_through()
                                            })
                                            .child(heading),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(sublabel),
                                    )
                                    .children(due_chip),
                            )
                            .when(!is_file || !body_text.is_empty(), |col| {
                                col.child(
                                    div()
                                        .text_sm()
                                        .truncate()
                                        .when(completed, |text| {
                                            text.text_color(muted).line_through()
                                        })
                                        .child(body_text),
                                )
                            }),
                    )
                    .on_click(cx.listener({
                        let key = Rc::clone(&key);
                        move |this, _, _, cx| {
                            if is_personal_todo {
                                let next = if completed {
                                    LaterState::InProgress
                                } else {
                                    LaterState::Completed
                                };
                                this.set_state(&key, next, cx);
                            } else {
                                cx.emit(LaterEvent::Open {
                                    workspace: key.workspace,
                                    channel: key.channel.clone(),
                                    ts: key.ts.clone(),
                                });
                            }
                        }
                    })),
            )
            .child(
                actions
                    .opacity(0.6)
                    .group_hover(row_group, |el| el.opacity(1.0)),
            )
            .into_any_element()
    }
}

impl Render for LaterView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted, foreground, link) = (
            theme.border,
            theme.muted_foreground,
            theme.foreground,
            theme.link,
        );
        let now = now_secs();
        let offset_secs = crate::messages::local_offset_now();

        let tab = self.tab;
        let filter = self.filter;
        let (in_progress_count, archived_count, completed_count) = self.sync_visible_rows();

        let tabs = [
            (LaterState::InProgress, "In progress", in_progress_count),
            (LaterState::Archived, "Archived", archived_count),
            (LaterState::Completed, "Completed", completed_count),
        ];
        let tab_row = h_flex()
            .flex_none()
            .px_4()
            .gap_5()
            .h(px(38.))
            .border_b_1()
            .border_color(border)
            .children(tabs.map(|(tab_state, label, count)| {
                let active = tab_state == self.tab;
                let color = if active { foreground } else { muted };
                div()
                    .id(SharedString::from(format!("later-tab-{label}")))
                    .debug_selector(move || format!("later-tab-{label}"))
                    .h_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .cursor_pointer()
                    .text_sm()
                    .text_color(color)
                    .when(active, |tab| {
                        tab.font_weight(FontWeight::SEMIBOLD)
                            .border_b_2()
                            .border_color(link)
                    })
                    .hover(|el| el.text_color(foreground))
                    .child(label)
                    .when(count > 0, |tab| {
                        tab.child(
                            div()
                                .debug_selector(move || format!("later-tab-count-{label}-{count}"))
                                .text_xs()
                                .text_color(muted)
                                .child(count.to_string()),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.show(tab_state, cx)))
            }));

        let filter_pills = h_flex().ml_auto().items_center().gap_1().children(
            [
                (LaterFilter::All, "All"),
                (LaterFilter::Saved, "Saved"),
                (LaterFilter::Todos, "To-dos"),
            ]
            .into_iter()
            .map(|(f, label)| {
                let on = f == filter;
                Button::new(SharedString::from(format!("later-filter-{label}")))
                    .debug_selector(move || format!("later-filter-{label}"))
                    .when(on, |b| b.primary())
                    .when(!on, |b| b.ghost())
                    .with_size(Size::XSmall)
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.filter != f {
                            this.filter = f;
                            this.list_needs_reset = true;
                            cx.notify();
                        }
                    }))
            }),
        );
        let tab_row = tab_row.child(filter_pills);

        let is_empty = self.visible_indices.is_empty();
        let show_clear_completed = tab == LaterState::Completed && !is_empty;
        let list_body = if is_empty {
            let (icon, title, subtitle) = empty_state_copy(tab, filter);
            v_flex().id("later-list").flex_1().min_h_0().w_full().child(
                v_flex()
                    .debug_selector(|| "later-empty-state".to_owned())
                    .items_center()
                    .gap_2()
                    .py_10()
                    .text_sm()
                    .text_color(muted)
                    .child(Icon::new(icon).text_color(muted).size(px(28.)))
                    .child(
                        div()
                            .text_color(foreground)
                            .font_weight(FontWeight::BOLD)
                            .child(title),
                    )
                    .children(subtitle),
            )
        } else {
            v_flex()
                .id("later-list")
                .flex_1()
                .min_h_0()
                .w_full()
                .on_scroll(|_, _, _| crate::perf::record_scroll_activity())
                .child(
                    list(
                        self.list_state.clone(),
                        cx.processor(move |this, list_ix, _window, cx| {
                            this.render_list_row(list_ix, now, offset_secs, cx)
                        }),
                    )
                    .flex_1()
                    .min_h_0()
                    .w_full(),
                )
        };

        let todo_composer = (self.creating_todo)
            .then(|| self.todo_input.clone())
            .flatten()
            .map(|input| {
                let input_for_esc_action = input.clone();
                let input_for_esc_key = input.clone();
                let input_for_enter_action = input.clone();
                let input_for_enter_key = input.clone();
                h_flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(border)
                    .capture_action(cx.listener(move |this, _: &Escape, _, cx| {
                        if !input_for_esc_action.read(cx).is_composing() {
                            this.cancel_todo_composer(cx);
                            cx.stop_propagation();
                        }
                    }))
                    .capture_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key.as_str() == "escape"
                            && !event.keystroke.modifiers.modified()
                            && !input_for_esc_key.read(cx).is_composing()
                        {
                            this.cancel_todo_composer(cx);
                            cx.stop_propagation();
                        }
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .capture_action(cx.listener(move |this, action: &Enter, window, cx| {
                                if !action.shift && !input_for_enter_action.read(cx).is_composing()
                                {
                                    this.submit_todo_composer(window, cx);
                                    cx.stop_propagation();
                                }
                            }))
                            .capture_key_down(cx.listener(
                                move |this, event: &KeyDownEvent, window, cx| {
                                    if event.keystroke.key.as_str() == "enter"
                                        && !event.keystroke.modifiers.modified()
                                        && !input_for_enter_key.read(cx).is_composing()
                                    {
                                        this.submit_todo_composer(window, cx);
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .child(crate::preferences::text_input_box(&input, true, cx)),
                    )
                    .child(
                        crate::preferences::form_button(
                            Button::new("later-todo-add")
                                .debug_selector(|| "later-todo-add".to_owned())
                                .primary()
                                .label("Add"),
                            cx,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.submit_todo_composer(window, cx);
                        })),
                    )
                    .child(
                        crate::preferences::form_button(
                            Button::new("later-todo-cancel")
                                .debug_selector(|| "later-todo-cancel".to_owned())
                                .ghost()
                                .label("Cancel"),
                            cx,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancel_todo_composer(cx);
                        })),
                    )
            });

        v_flex()
            .size_full()
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .h(px(46.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            // Slack's sidebar row and page cover Saved & To-dos.
                            .child("Saved & To-dos"),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("later-new-todo")
                                    .debug_selector(|| "later-new-todo".to_owned())
                                    .primary()
                                    .with_size(Size::Small)
                                    .icon(IconName::Plus)
                                    .label("New to-do")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.creating_todo = !this.creating_todo;
                                        if this.creating_todo {
                                            let input = this.todo_input.get_or_insert_with(|| {
                                                cx.new(|cx| {
                                                    TextareaState::new(window, cx)
                                                        .placeholder(
                                                            "What do you need to get done?",
                                                        )
                                                        .auto_grow(1, 2)
                                                })
                                            });
                                            input.read(cx).focus_handle(cx).focus(window, cx);
                                        }
                                        cx.notify();
                                    })),
                            )
                            .when(show_clear_completed, |row| {
                                row.child(
                                    Button::new("later-clear-completed")
                                        .debug_selector(|| "later-clear-completed".to_owned())
                                        .ghost()
                                        .with_size(Size::Small)
                                        .label("Clear completed")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.clear_completed(cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new("later-popout")
                                    .debug_selector(|| "later-popout".to_owned())
                                    .ghost()
                                    .with_size(Size::Small)
                                    .icon(IconName::ExternalLink)
                                    .tooltip("Open Saved in new window")
                                    .on_click(
                                        cx.listener(|_, _, _, cx| cx.emit(LaterEvent::PopOut)),
                                    ),
                            )
                            .child(
                                Button::new("later-close")
                                    .debug_selector(|| "later-close".to_owned())
                                    .ghost()
                                    .with_size(Size::Small)
                                    .icon(IconName::X)
                                    .tooltip("Close")
                                    .on_click(
                                        cx.listener(|_, _, _, cx| cx.emit(LaterEvent::Close)),
                                    ),
                            ),
                    ),
            )
            .child(tab_row)
            .children(todo_composer)
            .child(list_body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::gpui;

    #[test]
    fn remind_presets_compute_expected_due_timestamps() {
        let base = 10 * DAY + 14 * HOUR;
        assert_eq!(Remind::InTwentyMinutes.at(base), base + 20 * MINUTE);
        assert_eq!(Remind::InOneHour.at(base), base + HOUR);
        assert_eq!(Remind::InThreeHours.at(base), base + 3 * HOUR);

        let tomorrow = Remind::Tomorrow.at(base);
        let next_week = Remind::NextWeek.at(base);
        let t_off = crate::messages::local_utc_offset(tomorrow as i64);
        let w_off = crate::messages::local_utc_offset(next_week as i64);
        assert_eq!(
            (tomorrow as i64 + t_off).rem_euclid(DAY as i64),
            9 * HOUR as i64
        );
        assert_eq!(
            (next_week as i64 + w_off).rem_euclid(DAY as i64),
            9 * HOUR as i64
        );
        let base_day =
            (base as i64 + crate::messages::local_utc_offset(base as i64)).div_euclid(DAY as i64);
        assert_eq!(
            (tomorrow as i64 + t_off).div_euclid(DAY as i64),
            base_day + 1
        );
        assert_eq!(
            (next_week as i64 + w_off).div_euclid(DAY as i64),
            base_day + 7
        );
    }

    #[gpui::test]
    fn later_view_save_due_state_transitions_and_live_refresh(cx: &mut gpui::TestAppContext) {
        let view = cx.update(LaterView::new);
        let ch = ChannelId::from("C1");
        let ts1 = Ts::from("100.0");
        let ts2 = Ts::from("200.0");

        // Save two items in workspace 0 and one in workspace 1.
        view.update(cx, |v, cx| {
            v.save(
                SaveRequest {
                    channel: ch.clone(),
                    ts: ts1.clone(),
                    author: "Ada".into(),
                    text: "Ship it".into(),
                    saved: true,
                    due: Some(1_000),
                },
                0,
                "# general".into(),
                cx,
            );
            v.save(
                SaveRequest {
                    channel: ch.clone(),
                    ts: ts2.clone(),
                    author: "Lin".into(),
                    text: "Review PR".into(),
                    saved: true,
                    due: Some(2_000),
                },
                0,
                "# general".into(),
                cx,
            );
            v.save(
                SaveRequest {
                    channel: ch.clone(),
                    ts: ts1.clone(),
                    author: "Other".into(),
                    text: "WS 1 item".into(),
                    saved: true,
                    due: None,
                },
                1,
                "# ops".into(),
                cx,
            );
        });

        view.read_with(cx, |v, _| {
            assert_eq!(v.in_progress_count(), 2);
            assert_eq!(v.saved_in(0).len(), 2);
            assert_eq!(v.saved_in(1).len(), 1);
        });

        // `take_due` fires ts1 at t=1500 once and never double-fires it.
        let due = view.update(cx, |v, cx| v.take_due(1_500, cx));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].ts, ts1);
        let due_again = view.update(cx, |v, cx| v.take_due(1_500, cx));
        assert!(due_again.is_empty());

        // `replace_live` preserves `fired` when `due` is unchanged, and resets `fired` when
        // rescheduled to a new future timestamp so `take_due` fires at the new due time.
        view.update(cx, |v, cx| {
            v.replace_live(
                0,
                vec![LaterItem {
                    workspace: 0,
                    channel: ch.clone(),
                    ts: ts1.clone(),
                    label: "# general".into(),
                    author: "Ada".into(),
                    text: "Ship it".into(),
                    state: LaterState::InProgress,
                    due: Some(1_000),
                    fired: false,
                    is_todo: false,
                    file: None,
                }],
                cx,
            );
        });
        view.read_with(cx, |v, _| {
            assert_eq!(v.in_progress_count(), 1);
            assert_eq!(v.saved_in(1).len(), 1);
            let item = v
                .items
                .iter()
                .find(|i| i.workspace == 0 && i.ts == ts1)
                .unwrap();
            assert!(item.fired, "unchanged due timestamp keeps fired=true");
        });
        view.update(cx, |v, cx| {
            v.replace_live(
                0,
                vec![LaterItem {
                    workspace: 0,
                    channel: ch.clone(),
                    ts: ts1.clone(),
                    label: "# general".into(),
                    author: "Ada".into(),
                    text: "Ship it".into(),
                    state: LaterState::InProgress,
                    due: Some(u64::MAX),
                    fired: false,
                    is_todo: false,
                    file: None,
                }],
                cx,
            );
        });
        view.read_with(cx, |v, _| {
            let item = v
                .items
                .iter()
                .find(|i| i.workspace == 0 && i.ts == ts1)
                .unwrap();
            assert!(
                !item.fired,
                "rescheduling a previously fired reminder to a future due must re-arm it"
            );
        });

        // Unsaving removes the item from workspace 0 only.
        view.update(cx, |v, cx| {
            v.save(
                SaveRequest {
                    channel: ch.clone(),
                    ts: ts1.clone(),
                    author: String::new(),
                    text: String::new(),
                    saved: false,
                    due: None,
                },
                0,
                String::new(),
                cx,
            );
        });
        view.read_with(cx, |v, _| {
            assert_eq!(v.in_progress_count(), 0);
            assert_eq!(v.saved_in(1).len(), 1);
        });
    }

    /// Row actions address their item by identity: while a reminder menu is open another save
    /// lands in front of it, so the position it captured is another item's.
    #[gpui::test]
    fn row_actions_edit_the_item_they_were_opened_on(cx: &mut gpui::TestAppContext) {
        let view = cx.update(LaterView::new);
        let (c1, c2) = (ChannelId::from("C1"), ChannelId::from("C2"));
        let (ts1, ts2) = (Ts::from("100.0"), Ts::from("200.0"));
        let save = |channel: &ChannelId, ts: &Ts, text: &str| SaveRequest {
            channel: channel.clone(),
            ts: ts.clone(),
            author: "Ada".into(),
            text: text.into(),
            saved: true,
            due: None,
        };
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = events.clone();
        let recorder = cx.new(|cx| {
            struct Recorder {
                _sub: gpui::Subscription,
            }
            let subscription =
                cx.subscribe(&view, move |_, _, event: &LaterEvent, _| match event {
                    LaterEvent::Update {
                        workspace,
                        channel,
                        ts,
                        mark,
                        date_due,
                    } => seen.borrow_mut().push(format!(
                        "update {workspace} {channel} {} {mark:?} {date_due:?}",
                        ts.as_str()
                    )),
                    LaterEvent::Unsaved {
                        workspace,
                        channel,
                        ts,
                    } => seen
                        .borrow_mut()
                        .push(format!("unsaved {workspace} {channel} {}", ts.as_str())),
                    _ => {}
                });
            Recorder { _sub: subscription }
        });
        view.update(cx, |v, cx| {
            v.save(save(&c1, &ts1, "A"), 0, "# general".into(), cx);
            // A's row captured its identity; a newer save then lands in front of it.
            let a = v.items[0].key();
            v.save(save(&c2, &ts2, "B"), 0, "# ops".into(), cx);
            v.set_due(&a, Some(1_000), cx);
            v.set_state(&a, LaterState::Archived, cx);
            v.remove(&a, cx);
            // An item that is gone is a no-op, not an edit of whatever took its place.
            v.set_due(&a, None, cx);
        });
        assert_eq!(
            *events.borrow(),
            [
                "update 0 C1 100.0 None Some(Some(1000))",
                "update 0 C1 100.0 Some(Archived) None",
                "unsaved 0 C1 100.0",
            ],
            "every action lands on A, the item it was opened on"
        );
        view.read_with(cx, |v, _| {
            assert_eq!(
                v.items
                    .iter()
                    .map(|item| item.ts.clone())
                    .collect::<Vec<_>>(),
                vec![ts2],
                "B stays, untouched"
            );
            assert!(v.items[0].state == LaterState::InProgress);
            assert_eq!(v.items[0].due, None);
        });
        drop(recorder);
    }

    #[test]
    fn remind_tomorrow_and_next_week_schedule_at_local_9am() {
        struct ResetTz;
        impl Drop for ResetTz {
            fn drop(&mut self) {
                crate::messages::set_timezone_override(None);
            }
        }
        let _reset = ResetTz;

        // 2026-06-15 02:00:00 UTC
        let base_utc =
            (slackless_core::types::time::days_from_civil(2026, 6, 15) * 86_400 + 2 * 3_600) as u64;

        // In Stockholm (CEST, UTC+02:00), 02:00 UTC is 04:00 local on June 15.
        // Tomorrow 09:00 local = June 16 07:00 UTC; NextWeek = June 22 07:00 UTC.
        crate::messages::set_timezone_override(Some("Europe/Stockholm"));
        let expected_tomorrow_cest =
            (slackless_core::types::time::days_from_civil(2026, 6, 16) * 86_400 + 7 * 3_600) as u64;
        let expected_next_week_cest =
            (slackless_core::types::time::days_from_civil(2026, 6, 22) * 86_400 + 7 * 3_600) as u64;
        assert_eq!(Remind::Tomorrow.at(base_utc), expected_tomorrow_cest);
        assert_eq!(Remind::NextWeek.at(base_utc), expected_next_week_cest);

        // In Los Angeles (PDT, UTC-07:00), 02:00 UTC on June 15 is 19:00 local on June 14.
        // Tomorrow 09:00 local = June 15 09:00 PDT = June 15 16:00 UTC.
        crate::messages::set_timezone_override(Some("America/Los_Angeles"));
        let expected_tomorrow_pdt = (slackless_core::types::time::days_from_civil(2026, 6, 15)
            * 86_400
            + 16 * 3_600) as u64;
        assert_eq!(Remind::Tomorrow.at(base_utc), expected_tomorrow_pdt);
    }

    #[gpui::test]
    fn later_personal_todos_unique_ids_filter_switch_and_clear_completed_rules(
        cx: &mut gpui::TestAppContext,
    ) {
        let view = cx.update(LaterView::new);
        let clear_events = std::rc::Rc::new(std::cell::RefCell::new(0usize));
        let clear_in = clear_events.clone();
        let _rec = cx.new(|cx| {
            struct Rec {
                _sub: gpui::Subscription,
            }
            Rec {
                _sub: cx.subscribe(&view, move |_, _, ev: &LaterEvent, _| {
                    if matches!(ev, LaterEvent::ClearCompleted { .. }) {
                        *clear_in.borrow_mut() += 1;
                    }
                }),
            }
        });

        view.update(cx, |v, cx| {
            v.filter = LaterFilter::Saved;
            v.add_todo("First todo".into(), cx);
            // Adding a to-do while filtered to Saved switches filter so it's visible.
            assert!(v.filter == LaterFilter::All);
            assert!(
                v.saved_in(0).is_empty(),
                "personal TODOs must never leak into saved_in()"
            );

            // Personal TODO cannot be toggled into Saved.
            let key1 = v.items[0].key();
            v.toggle_todo(&key1, cx);
            assert!(v.items[0].is_todo);

            // Rapid delete + add within the same second yields distinct `ts` keys.
            let ts1 = v.items[0].ts.clone();
            v.remove(&key1, cx);
            v.add_todo("Second todo".into(), cx);
            assert_ne!(v.items[0].ts, ts1);

            // Clearing a completed personal-only to-do does NOT emit ClearCompleted to Slack.
            let key2 = v.items[0].key();
            v.set_state(&key2, LaterState::Completed, cx);
            v.clear_completed(cx);
            assert!(v.items.is_empty());
        });
        assert_eq!(
            *clear_events.borrow(),
            0,
            "personal-only clear_completed must not call remote saved.clearCompleted"
        );

        // Clearing a completed saved message DOES emit ClearCompleted.
        view.update(cx, |v, cx| {
            v.save(
                SaveRequest {
                    channel: ChannelId::from("C1"),
                    ts: Ts::from("1700.1"),
                    author: "Ada".into(),
                    text: "Saved msg".into(),
                    saved: true,
                    due: None,
                },
                0,
                "# general".into(),
                cx,
            );
            let k = v.items[0].key();
            v.set_state(&k, LaterState::Completed, cx);
            v.clear_completed(cx);
            assert!(v.items.is_empty());
        });
        assert_eq!(*clear_events.borrow(), 1);

        // Switching workspace closes `creating_todo`.
        view.update(cx, |v, cx| {
            v.creating_todo = true;
            v.set_workspace(1, cx);
            assert!(!v.creating_todo);
        });
    }

    #[gpui::test]
    fn later_view_renders_tabs_items_and_custom_datetime_dialog_confirms_schedule(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::component::WindowExt as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let view_slot: Rc<RefCell<Option<Entity<LaterView>>>> = Rc::new(RefCell::new(None));
        let slot_in = view_slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let view = LaterView::new(cx);
            *slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = view_slot.borrow_mut().take().expect("mounted LaterView");

        // 1. Save active, completed, and archived items and render every tab.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.save(
                    SaveRequest {
                        channel: ChannelId::from("C0ENG"),
                        ts: Ts::from("1700000100.000100"),
                        author: "Alice".into(),
                        text: "Follow up on deploy".into(),
                        saved: true,
                        due: Some(2_000_000_000),
                    },
                    0,
                    "# engineering".into(),
                    cx,
                );
                v.creating_todo = true;
                let k = v.items[0].key();
                v.set_state(&k, LaterState::InProgress, cx);
            });
            let _ = window.draw(cx);
        });
        for (selector, expected_tab) in [
            ("later-tab-Archived", LaterState::Archived),
            ("later-tab-Completed", LaterState::Completed),
            ("later-tab-In progress", LaterState::InProgress),
        ] {
            let pt = vcx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("Later tab {selector:?} must render"))
                .center();
            vcx.simulate_click(pt, gpui::Modifiers::default());
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
                assert!(
                    view.read(cx).tab == expected_tab,
                    "clicking {selector:?} must switch LaterView tab"
                );
            });
        }

        // 2. Custom date/time dialog pre-fills valid future schedule and invokes on_confirm on Save.
        let confirmed: Rc<RefCell<Vec<(u64, String, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let conf_cb = confirmed.clone();
        vcx.update(|window, cx| {
            open_custom_datetime_dialog(
                "Schedule reminder",
                "Pick a local date and time.",
                "Set reminder",
                window,
                cx,
                move |at, d, t, _, _| conf_cb.borrow_mut().push((at, d, t)),
            );
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "custom datetime dialog must open"
            );
        });
        let save_pt = vcx
            .debug_bounds("custom-datetime-save")
            .expect("custom-datetime-save button must render")
            .center();
        vcx.simulate_click(save_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(
                !window.has_active_dialog(cx),
                "dialog must close on valid confirm"
            );
            assert_eq!(
                confirmed.borrow().len(),
                1,
                "valid default date/time must invoke on_confirm once"
            );
            assert!(confirmed.borrow()[0].0 > 0);
        });
    }

    #[gpui::test]
    fn later_view_todo_creation_filters_reminders_and_row_actions_work(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::Modifiers;
        use gpui_kit::VisualTestContext;
        use std::cell::RefCell;
        use std::rc::Rc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_cb = events.clone();
        let slot = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let win = cx.open_window(gpui::size(px(800.), px(640.)), move |window, cx| {
            let view = LaterView::new(cx);
            cx.subscribe(&view, move |_, _, ev: &LaterEvent, _| {
                let tag = match ev {
                    LaterEvent::Open { .. } => "open",
                    LaterEvent::PopOut => "popout",
                    LaterEvent::Close => "close",
                    _ => "other",
                };
                ev_cb.borrow_mut().push(tag);
            })
            .detach();
            *slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("mounted LaterView");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        // 1. Seed a saved message with a reminder, then create a personal to-do via the UI bar.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.save(
                    SaveRequest {
                        channel: ChannelId::from("C0ENG"),
                        ts: Ts::from("1700000100.000100"),
                        author: "Alice".into(),
                        text: "Review RFC".into(),
                        saved: true,
                        due: Some(2_000_000_000),
                    },
                    0,
                    "# engineering".into(),
                    cx,
                );
            });
            let _ = window.draw(cx);
        });
        let new_pt = vcx
            .debug_bounds("later-new-todo")
            .expect("New to-do btn")
            .center();
        vcx.simulate_click(new_pt, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        // Cancel hides the composer, clicking New to-do reopens it and Add creates the to-do.
        let cancel_pt = vcx
            .debug_bounds("later-todo-cancel")
            .expect("todo cancel")
            .center();
        vcx.simulate_click(cancel_pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(!vcx.read(|cx| view.read(cx).creating_todo));

        vcx.simulate_click(new_pt, Modifiers::default());
        vcx.update(|window, cx| {
            let input = view.read(cx).todo_input.clone().expect("todo_input");
            input.update(cx, |st, cx| st.set_value("Ship coverage PR", window, cx));
            let _ = window.draw(cx);
        });
        let add_pt = vcx
            .debug_bounds("later-todo-add")
            .expect("todo add")
            .center();
        vcx.simulate_click(add_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(view.read(cx).items.len(), 2);
            assert!(view.read(cx).items[0].is_personal_todo());
        });

        // 2. Clicking filter pills filters visible rows (Saved hides personal todo, All restores both).
        let saved_f = vcx
            .debug_bounds("later-filter-Saved")
            .expect("Saved filter")
            .center();
        vcx.simulate_click(saved_f, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("later-row-open-0").is_none());
        assert!(vcx.debug_bounds("later-row-open-1").is_some());

        let all_f = vcx
            .debug_bounds("later-filter-All")
            .expect("All filter")
            .center();
        vcx.simulate_click(all_f, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let rem_pt = vcx
            .debug_bounds("later-remind-C0ENG-1700000100.000100")
            .expect("reminder button")
            .center();
        vcx.simulate_click(rem_pt, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("down enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                view.read(cx).items[1].due.is_some(),
                "picking reminder preset must set due"
            );
        });
        let rem_pt2 = vcx
            .debug_bounds("later-remind-C0ENG-1700000100.000100")
            .expect("reminder button remove")
            .center();
        vcx.simulate_click(rem_pt2, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("up enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                view.read(cx).items[1].due.is_none(),
                "Remove reminder must clear due"
            );
        });
        let rem_pt3 = vcx
            .debug_bounds("later-remind-C0ENG-1700000100.000100")
            .expect("reminder button custom")
            .center();
        vcx.simulate_click(rem_pt3, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("up enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "Custom reminder must open dialog"
            );
            window.close_dialog(cx);
            let _ = window.draw(cx);
        });
        let open_saved = vcx
            .debug_bounds("later-row-open-1")
            .expect("saved row")
            .center();
        vcx.simulate_click(open_saved, Modifiers::default());
        let toggle_todo = vcx
            .debug_bounds("later-toggle-todo-1")
            .expect("toggle todo btn")
            .center();
        vcx.simulate_click(toggle_todo, Modifiers::default());
        let open_todo = vcx
            .debug_bounds("later-row-open-0")
            .expect("personal todo row")
            .center();
        vcx.simulate_click(open_todo, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(view.read(cx).items[1].is_todo);
            assert!(view.read(cx).items[0].state == LaterState::Completed);
        });

        // 4. Switch to Completed -> Restore -> Complete again -> Clear completed; test PopOut & Close.
        let comp_tab = vcx
            .debug_bounds("later-tab-Completed")
            .expect("Completed tab")
            .center();
        vcx.simulate_click(comp_tab, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let clear_pt = vcx
            .debug_bounds("later-clear-completed")
            .expect("Clear completed button")
            .center();
        vcx.simulate_click(clear_pt, Modifiers::default());
        let pop_pt = vcx.debug_bounds("later-popout").expect("popout").center();
        vcx.simulate_click(pop_pt, Modifiers::default());
        let close_pt = vcx.debug_bounds("later-close").expect("close").center();
        vcx.simulate_click(close_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert_eq!(view.read(cx).count(LaterState::Completed), 0);
        });
        let recorded = events.borrow();
        for expected in ["open", "popout", "close"] {
            assert!(
                recorded.contains(&expected),
                "expected {expected} in {recorded:?}"
            );
        }
    }

    #[gpui::test]
    fn later_view_saved_in_and_saved_files_in_only_return_in_progress_items(
        cx: &mut gpui::TestAppContext,
    ) {
        let view = cx.update(LaterView::new);
        let ch = ChannelId::from("C1");
        let ts1 = Ts::from("100.1");
        let ts2 = Ts::from("100.2");
        let pdf = File {
            id: slackless_core::types::FileId::from("F0PDF"),
            title: Some("Q4 Plan".into()),
            name: Some("q4-plan.pdf".into()),
            filetype: Some("pdf".into()),
            ..Default::default()
        };

        view.update(cx, |v, cx| {
            v.save(
                SaveRequest {
                    channel: ch.clone(),
                    ts: ts1.clone(),
                    author: "Ada".into(),
                    text: "Active msg".into(),
                    saved: true,
                    due: None,
                },
                0,
                "# general".into(),
                cx,
            );
            v.save(
                SaveRequest {
                    channel: ch.clone(),
                    ts: ts2.clone(),
                    author: "Lin".into(),
                    text: "Done msg".into(),
                    saved: true,
                    due: None,
                },
                0,
                "# general".into(),
                cx,
            );
            v.add_saved_file(
                0,
                "F0PDF".into(),
                "Q4 Plan".into(),
                "File · Ada".into(),
                Some(pdf.clone()),
                cx,
            );
            v.add_todo("Personal task".into(), cx);

            // Initially both messages are InProgress, and F0PDF is an active saved file.
            assert_eq!(v.saved_in(0).len(), 2);
            assert!(v.saved_files_in(0).contains("F0PDF"));
            assert_eq!(v.file_for(0, "F0PDF").map(|f| f.id), Some(pdf.id.clone()));

            // Completing ts2 and archiving F0PDF removes them from saved_in / saved_files_in.
            let k_msg = LaterKey {
                workspace: 0,
                channel: ch.clone(),
                ts: ts2.clone(),
            };
            let k_file = LaterKey {
                workspace: 0,
                channel: ChannelId::from("F0PDF"),
                ts: Ts::from(""),
            };
            v.set_state(&k_msg, LaterState::Completed, cx);
            v.set_state(&k_file, LaterState::Archived, cx);
            assert_eq!(v.saved_in(0), vec![(ch.clone(), ts1.clone())]);
            assert!(v.saved_files_in(0).is_empty());

            // Restoring F0PDF brings it back into saved_files_in; removing drops it.
            v.set_state(&k_file, LaterState::InProgress, cx);
            assert!(v.saved_files_in(0).contains("F0PDF"));
            v.remove_saved_file(0, "F0PDF", cx);
            assert!(v.saved_files_in(0).is_empty());
        });
    }

    #[gpui::test]
    fn later_view_clear_completed_respects_active_filter_and_emits_targeted_unsaved(
        cx: &mut gpui::TestAppContext,
    ) {
        let view = cx.update(LaterView::new);
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let ev_in = events.clone();
        let _rec = cx.new(|cx| {
            struct Rec {
                _sub: gpui::Subscription,
            }
            Rec {
                _sub: cx.subscribe(&view, move |_, _, ev: &LaterEvent, _| match ev {
                    LaterEvent::ClearCompleted { .. } => ev_in.borrow_mut().push("clear".into()),
                    LaterEvent::Unsaved { channel, ts, .. } => {
                        ev_in
                            .borrow_mut()
                            .push(format!("unsaved:{channel}:{}", ts.as_str()));
                    }
                    _ => {}
                }),
            }
        });

        let ch = ChannelId::from("C1");
        let ts_saved = Ts::from("200.1");
        let ts_moved = Ts::from("200.2");
        view.update(cx, |v, cx| {
            // One regular saved message, one moved-to-todo saved message, one personal to-do.
            v.save(
                SaveRequest {
                    channel: ch.clone(),
                    ts: ts_saved.clone(),
                    author: "Ada".into(),
                    text: "Regular saved".into(),
                    saved: true,
                    due: None,
                },
                0,
                "# eng".into(),
                cx,
            );
            v.save(
                SaveRequest {
                    channel: ch.clone(),
                    ts: ts_moved.clone(),
                    author: "Bob".into(),
                    text: "Moved to todo".into(),
                    saved: true,
                    due: None,
                },
                0,
                "# eng".into(),
                cx,
            );
            let k_moved = LaterKey {
                workspace: 0,
                channel: ch.clone(),
                ts: ts_moved.clone(),
            };
            v.toggle_todo(&k_moved, cx);
            v.add_todo("Local todo".into(), cx);
            let k_todo = v.items[0].key();
            let k_saved = LaterKey {
                workspace: 0,
                channel: ch.clone(),
                ts: ts_saved.clone(),
            };
            v.set_state(&k_saved, LaterState::Completed, cx);
            v.set_state(&k_moved, LaterState::Completed, cx);
            v.set_state(&k_todo, LaterState::Completed, cx);

            // Clearing completed while filtered to To-dos removes ONLY the personal to-do and
            // moved-to-todo saved message, keeping the regular completed saved message intact
            // and emitting Unsaved (never blanket ClearCompleted).
            v.filter = LaterFilter::Todos;
            v.clear_completed(cx);
            assert_eq!(v.items.len(), 1);
            assert_eq!(v.items[0].ts, ts_saved);
        });
        assert_eq!(
            *events.borrow(),
            vec!["unsaved:C1:200.2".to_owned()],
            "Todos filter clear_completed must emit Unsaved for moved remote items, not ClearCompleted"
        );
    }

    #[gpui::test]
    fn later_view_persists_local_todos_and_hides_toggle_todo_for_personal_todos(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::VisualTestContext;
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let slot = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let win = cx.open_window(gpui::size(px(800.), px(640.)), move |window, cx| {
            let view = LaterView::new(cx);
            *slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("mounted LaterView");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        let ch = ChannelId::from("C0ENG");
        let ts_msg = Ts::from("1700000100.000100");
        let exported = vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.save(
                    SaveRequest {
                        channel: ch.clone(),
                        ts: ts_msg.clone(),
                        author: "Alice".into(),
                        text: "Review RFC".into(),
                        saved: true,
                        due: None,
                    },
                    0,
                    "# eng".into(),
                    cx,
                );
                let k_msg = LaterKey {
                    workspace: 0,
                    channel: ch.clone(),
                    ts: ts_msg.clone(),
                };
                v.toggle_todo(&k_msg, cx);
                v.add_todo("Buy milk".into(), cx);
            });
            let _ = window.draw(cx);
            view.read(cx).export_local_todos(0)
        });

        // Personal to-do (index 0) must NOT render `later-toggle-todo-0`, while saved message
        // (index 1) DOES render `later-toggle-todo-1`.
        assert!(
            vcx.debug_bounds("later-toggle-todo-0").is_none(),
            "personal to-do must hide Move to Saved button"
        );
        assert!(
            vcx.debug_bounds("later-toggle-todo-1").is_some(),
            "saved message must still show Move to Saved/To-dos button"
        );

        // Fresh LaterView imports exported JSON and retains `is_todo` across `replace_live`.
        let restored = vcx.update(|_, cx| {
            let fresh = LaterView::new(cx);
            fresh.update(cx, |v, cx| {
                v.import_local_todos(0, &exported, cx);
                v.replace_live(
                    0,
                    vec![LaterItem {
                        workspace: 0,
                        channel: ch.clone(),
                        ts: ts_msg.clone(),
                        label: "# eng".into(),
                        author: "Alice".into(),
                        text: "Review RFC".into(),
                        state: LaterState::InProgress,
                        due: None,
                        fired: false,
                        is_todo: false,
                        file: None,
                    }],
                    cx,
                );
            });
            fresh.read(cx).items.clone()
        });
        assert!(
            restored
                .iter()
                .any(|it| it.is_personal_todo() && it.text == "Buy milk"),
            "personal to-do must survive export/import round-trip"
        );
        assert!(
            restored
                .iter()
                .any(|it| it.channel == ch && it.ts == ts_msg && it.is_todo),
            "moved-to-todo key must survive export/import + replace_live"
        );
    }

    #[gpui::test]
    fn later_todo_input_clears_and_refocuses_persisted_keys_prune_and_take_due_persists(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::Modifiers;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let changed_count = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let changed_sub = changed_count.clone();
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let view = LaterView::new(cx);
            cx.subscribe(&view, move |_, _, event, _| {
                if matches!(event, LaterEvent::Changed) {
                    changed_sub.set(changed_sub.get() + 1);
                }
            })
            .detach();
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::component::Root::new(view, window, cx)
        });
        let view = mounted.borrow_mut().take().expect("LaterView mounted");

        // 1. Opening New to-do focuses todo_input; Cancel drops todo_input; set_workspace drops todo_input;
        //    reopening focuses todo_input even when reused after Add.
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let new_pt = vcx
            .debug_bounds("later-new-todo")
            .expect("New to-do button")
            .center();
        vcx.simulate_click(new_pt, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let input = view.read(cx).todo_input.clone().expect("todo_input");
            assert!(input.read(cx).focus_handle(cx).is_focused(window));
            input.update(cx, |st, cx| st.set_value("Draft text", window, cx));
        });

        // Cancel clears `todo_input` so abandoned draft text does not leak.
        let cancel_pt = vcx
            .debug_bounds("later-todo-cancel")
            .expect("Cancel button")
            .center();
        vcx.simulate_click(cancel_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert!(!view.read(cx).creating_todo);
            assert!(view.read(cx).todo_input.is_none());
        });

        // Open again, type, add (which keeps `todo_input` empty), then reopen -> must focus again.
        vcx.simulate_click(new_pt, Modifiers::default());
        vcx.update(|window, cx| {
            let input = view
                .read(cx)
                .todo_input
                .clone()
                .expect("recreated todo_input");
            assert!(input.read(cx).value().is_empty());
            input.update(cx, |st, cx| st.set_value("Ship fix", window, cx));
            let _ = window.draw(cx);
        });
        let add_pt = vcx
            .debug_bounds("later-todo-add")
            .expect("Add button")
            .center();
        vcx.simulate_click(add_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.blur(cx);
        });
        vcx.simulate_click(new_pt, Modifiers::default());
        vcx.update(|window, cx| {
            let input = view.read(cx).todo_input.clone().expect("reused todo_input");
            assert!(
                input.read(cx).focus_handle(cx).is_focused(window),
                "reopening New to-do must refocus todo_input"
            );
        });

        // Switching workspaces clears `todo_input` so it cannot leak across workspaces.
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| v.set_workspace(1, cx));
            assert!(!view.read(cx).creating_todo);
            assert!(view.read(cx).todo_input.is_none());
        });

        // 2. `save(saved: false)` removes `(channel, ts)` from `persisted_todo_keys`.
        let ch = ChannelId::from("C0ENG");
        let ts = Ts::from("1700000100.000100");
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.set_workspace(0, cx);
                v.save(
                    SaveRequest {
                        channel: ch.clone(),
                        ts: ts.clone(),
                        author: "Alice".into(),
                        text: "Follow up".into(),
                        saved: true,
                        due: None,
                    },
                    0,
                    "# eng".into(),
                    cx,
                );
                v.toggle_todo(
                    &LaterKey {
                        workspace: 0,
                        channel: ch.clone(),
                        ts: ts.clone(),
                    },
                    cx,
                );
                assert!(
                    v.persisted_todo_keys
                        .get(&0)
                        .is_some_and(|set| set.contains(&(ch.clone(), ts.clone())))
                );
                v.save(
                    SaveRequest {
                        channel: ch.clone(),
                        ts: ts.clone(),
                        author: String::new(),
                        text: String::new(),
                        saved: false,
                        due: None,
                    },
                    0,
                    "# eng".into(),
                    cx,
                );
                assert!(
                    !v.persisted_todo_keys
                        .get(&0)
                        .is_some_and(|set| set.contains(&(ch.clone(), ts.clone()))),
                    "unsaving via save(saved: false) must prune persisted_todo_keys"
                );
            });
        });

        // 3. `take_due` emits `LaterEvent::Changed` when a personal to-do fires so `fired = true` persists.
        vcx.update(|_, cx| {
            view.update(cx, |v, _| {
                if let Some(todo) = v.items.iter_mut().find(|it| it.is_personal_todo()) {
                    todo.due = Some(1_000);
                    todo.fired = false;
                }
            });
        });
        vcx.run_until_parked();
        changed_count.set(0);
        let due = vcx.update(|_, cx| view.update(cx, |v, cx| v.take_due(2_000, cx)));
        vcx.run_until_parked();
        assert_eq!(due.len(), 1);
        assert!(due[0].is_personal_todo());
        assert_eq!(
            changed_count.get(),
            1,
            "firing a due personal to-do must emit LaterEvent::Changed so fired=true persists"
        );
    }

    #[gpui::test]
    fn later_view_preserves_and_prunes_thread_roots_for_saved_replies(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let view = cx.update(LaterView::new);
        let ch = ChannelId::from("C0ENG");
        let root = Ts::from("1700050000.000100");
        let reply = Ts::from("1700050001.000200");

        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.save(
                    SaveRequest {
                        channel: ch.clone(),
                        ts: reply.clone(),
                        author: "Alice".into(),
                        text: "Reply body".into(),
                        saved: true,
                        due: None,
                    },
                    0,
                    "# eng".into(),
                    cx,
                );
                // Recording a reply root stores it; self-root (root == ts) is ignored.
                v.set_thread_root(0, ch.clone(), reply.clone(), Some(root.clone()));
                v.set_thread_root(0, ch.clone(), root.clone(), Some(root.clone()));
                assert_eq!(v.thread_root_for(0, &ch, &reply), Some(root.clone()));
                assert_eq!(v.thread_root_for(0, &ch, &root), None);

                // `replace_live` keeps the remembered thread root when the item remains saved.
                v.replace_live(
                    0,
                    vec![LaterItem {
                        workspace: 0,
                        channel: ch.clone(),
                        ts: reply.clone(),
                        label: "# eng".into(),
                        author: "Alice".into(),
                        text: "Reply body".into(),
                        state: LaterState::InProgress,
                        due: None,
                        fired: false,
                        is_todo: false,
                        file: None,
                    }],
                    cx,
                );
                assert_eq!(
                    v.thread_root_for(0, &ch, &reply),
                    Some(root.clone()),
                    "replace_live must preserve thread_root for surviving saved replies"
                );

                // Unsaving prunes the remembered thread root.
                v.save(
                    SaveRequest {
                        channel: ch.clone(),
                        ts: reply.clone(),
                        author: String::new(),
                        text: String::new(),
                        saved: false,
                        due: None,
                    },
                    0,
                    "# eng".into(),
                    cx,
                );
                assert_eq!(
                    v.thread_root_for(0, &ch, &reply),
                    None,
                    "unsaving must prune remembered thread_root"
                );
            });
        });
    }

    #[gpui::test]
    fn later_view_exports_and_imports_thread_roots_across_restarts(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_kit::init);
        let view = cx.update(LaterView::new);
        let ch = ChannelId::from("C0ENG");
        let root = Ts::from("1700060000.000100");
        let reply = Ts::from("1700060001.000200");

        let exported = cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.save(
                    SaveRequest {
                        channel: ch.clone(),
                        ts: reply.clone(),
                        author: "Alice".into(),
                        text: "Reply body".into(),
                        saved: true,
                        due: None,
                    },
                    0,
                    "# eng".into(),
                    cx,
                );
                v.set_thread_root(0, ch.clone(), reply.clone(), Some(root.clone()));
                // Other workspace roots must not leak into workspace 0's export.
                v.set_thread_root(
                    1,
                    ch.clone(),
                    reply.clone(),
                    Some(Ts::from("1700060099.000100")),
                );
                v.export_local_todos(0)
            })
        });

        let fresh = cx.update(LaterView::new);
        cx.update(|cx| {
            fresh.update(cx, |v, cx| {
                v.import_local_todos(0, &exported, cx);
                assert_eq!(
                    v.thread_root_for(0, &ch, &reply),
                    Some(root.clone()),
                    "thread_roots must survive export/import round-trip"
                );
                assert_eq!(
                    v.thread_root_for(1, &ch, &reply),
                    None,
                    "workspace 0 export must not leak workspace 1 thread_roots"
                );

                // Surviving live item preserves the imported thread root across replace_live.
                v.replace_live(
                    0,
                    vec![LaterItem {
                        workspace: 0,
                        channel: ch.clone(),
                        ts: reply.clone(),
                        label: "# eng".into(),
                        author: "Alice".into(),
                        text: "Reply body".into(),
                        state: LaterState::InProgress,
                        due: None,
                        fired: false,
                        is_todo: false,
                        file: None,
                    }],
                    cx,
                );
                assert_eq!(
                    v.thread_root_for(0, &ch, &reply),
                    Some(root.clone()),
                    "imported thread_root must survive replace_live"
                );

                // Legacy JSON without `thread_roots` imports cleanly via `#[serde(default)]`.
                v.import_local_todos(0, r#"{"personal":[],"todo_keys":[]}"#, cx);
                assert_eq!(v.thread_root_for(0, &ch, &reply), Some(root));
            });
        });
    }

    #[gpui::test]
    fn custom_datetime_dialog_submits_on_enter_in_date_and_time_inputs(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let view = LaterView::new(cx);
            gpui_kit::base::Root::new(view, window, cx)
        });

        // 1. Default Time input is focused on open; pressing Enter submits and closes dialog.
        let confirmed: Rc<RefCell<Vec<(u64, String, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let confirmed_in = confirmed.clone();
        vcx.update(|window, cx| {
            open_custom_datetime_dialog(
                "Set a custom reminder",
                "Enter a local date and time.",
                "Set reminder",
                window,
                cx,
                move |at, d, t, _, _| {
                    confirmed_in.borrow_mut().push((at, d, t));
                },
            );
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(
                !window.has_active_dialog(cx),
                "PressEnter in Time input must submit and close dialog"
            );
        });
        assert_eq!(
            confirmed.borrow().len(),
            1,
            "PressEnter in Time input must invoke on_confirm"
        );

        // 2. Shift+Tab focuses Date input (or direct PressEnter on Date input) and submits too.
        let confirmed2: Rc<RefCell<Vec<(u64, String, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let confirmed2_in = confirmed2.clone();
        vcx.update(|window, cx| {
            let on_confirm: OnCustomDatetimeConfirm = Rc::new(move |at, d, t, _, _| {
                confirmed2_in.borrow_mut().push((at, d, t));
            });
            let (default_date, default_time) = crate::messages::default_custom_datetime();
            let view = cx.new(|cx| {
                let date_state = cx.new(|cx| {
                    let mut s = InputState::new(window, cx);
                    s.set_value(default_date, window, cx);
                    s
                });
                let time_state = cx.new(|cx| {
                    let mut s = InputState::new(window, cx);
                    s.set_value(default_time, window, cx);
                    s
                });
                let _subs = vec![
                    cx.subscribe_in(
                        &date_state,
                        window,
                        |this: &mut CustomDatetimeDialogView, _, event: &InputEvent, window, cx| {
                            if matches!(event, InputEvent::PressEnter { .. }) {
                                this.submit(window, cx);
                            }
                        },
                    ),
                    cx.subscribe_in(
                        &time_state,
                        window,
                        |this: &mut CustomDatetimeDialogView, _, event: &InputEvent, window, cx| {
                            if matches!(event, InputEvent::PressEnter { .. }) {
                                this.submit(window, cx);
                            }
                        },
                    ),
                ];
                CustomDatetimeDialogView {
                    subtitle: "Enter a local date and time.",
                    confirm_label: "Set reminder",
                    date_state,
                    time_state,
                    on_confirm,
                    _subs,
                }
            });
            let date_focus = view.read(cx).date_state.read(cx).focus_handle(cx);
            crate::ui::open_dialog_focused(window, cx, date_focus, move |dialog, _, _| {
                dialog.title("Schedule").w(px(400.)).child(view.clone())
            });
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(
                !window.has_active_dialog(cx),
                "PressEnter in Date input must submit and close dialog"
            );
        });
        assert_eq!(
            confirmed2.borrow().len(),
            1,
            "PressEnter in Date input must invoke on_confirm"
        );
    }

    #[gpui::test]
    fn later_view_filtered_tab_counts_todo_empty_copy_and_composer_enter_escape(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::Modifiers;
        use gpui_kit::VisualTestContext;
        use std::cell::RefCell;

        assert_eq!(
            empty_state_copy(LaterState::InProgress, LaterFilter::All).1,
            "Nothing saved yet"
        );
        assert_eq!(
            empty_state_copy(LaterState::InProgress, LaterFilter::Saved).1,
            "Nothing saved yet"
        );
        assert_eq!(
            empty_state_copy(LaterState::InProgress, LaterFilter::Todos).1,
            "No to-dos yet"
        );
        assert_eq!(
            empty_state_copy(LaterState::Archived, LaterFilter::Todos).1,
            "Archived to-dos show up here."
        );
        assert_eq!(
            empty_state_copy(LaterState::Completed, LaterFilter::Todos).1,
            "Completed to-dos show up here."
        );

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let slot: Rc<RefCell<Option<Entity<LaterView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let win = cx.open_window(gpui::size(px(800.), px(640.)), move |window, cx| {
            let view = LaterView::new(cx);
            *slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("mounted LaterView");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        let ch = ChannelId::from("C0LATER");
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                // 2 saved messages (1 InProgress, 1 Completed) + 2 personal to-dos (1 InProgress, 1 Archived).
                v.save(
                    SaveRequest {
                        channel: ch.clone(),
                        ts: Ts::from("100.1"),
                        author: "Ada".into(),
                        text: "Active saved".into(),
                        saved: true,
                        due: None,
                    },
                    0,
                    "# general".into(),
                    cx,
                );
                v.save(
                    SaveRequest {
                        channel: ch.clone(),
                        ts: Ts::from("100.2"),
                        author: "Lin".into(),
                        text: "Done saved".into(),
                        saved: true,
                        due: None,
                    },
                    0,
                    "# general".into(),
                    cx,
                );
                let done_key = LaterKey {
                    workspace: 0,
                    channel: ch.clone(),
                    ts: Ts::from("100.2"),
                };
                v.set_state(&done_key, LaterState::Completed, cx);
                v.add_todo("Active todo".into(), cx);
                v.add_todo("Archived todo".into(), cx);
                let archived_key = v.items[0].key();
                v.set_state(&archived_key, LaterState::Archived, cx);
            });
            let _ = window.draw(cx);
        });

        // Under All: In progress=2, Archived=1, Completed=1.
        assert!(vcx.debug_bounds("later-tab-count-In progress-2").is_some());
        assert!(vcx.debug_bounds("later-tab-count-Archived-1").is_some());
        assert!(vcx.debug_bounds("later-tab-count-Completed-1").is_some());

        // Under Saved: In progress=1, Archived=0 (hidden), Completed=1.
        let saved_pt = vcx
            .debug_bounds("later-filter-Saved")
            .expect("Saved filter pill")
            .center();
        vcx.simulate_click(saved_pt, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("later-tab-count-In progress-1").is_some());
        assert!(vcx.debug_bounds("later-tab-count-Archived-1").is_none());
        assert!(vcx.debug_bounds("later-tab-count-Completed-1").is_some());

        // Under To-dos: In progress=1, Archived=1, Completed=0 (hidden).
        let todos_pt = vcx
            .debug_bounds("later-filter-To-dos")
            .expect("To-dos filter pill")
            .center();
        vcx.simulate_click(todos_pt, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("later-tab-count-In progress-1").is_some());
        assert!(vcx.debug_bounds("later-tab-count-Archived-1").is_some());
        assert!(vcx.debug_bounds("later-tab-count-Completed-1").is_none());

        // Completed tab under To-dos filter renders empty state.
        let completed_pt = vcx
            .debug_bounds("later-tab-Completed")
            .expect("Completed tab")
            .center();
        vcx.simulate_click(completed_pt, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("later-empty-state").is_some());

        // Personal to-do composer: Shift+Enter inserts newline without submitting,
        // Enter submits and closes composer, Escape cancels and discards draft.
        let new_pt = vcx
            .debug_bounds("later-new-todo")
            .expect("New to-do button")
            .center();
        vcx.simulate_click(new_pt, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_input("First line");
        vcx.simulate_keystrokes("shift-enter");
        vcx.simulate_input("Second line");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                view.read(cx).creating_todo,
                "Shift+Enter must keep the personal to-do composer open"
            );
            let val = view
                .read(cx)
                .todo_input
                .as_ref()
                .expect("todo_input")
                .read(cx)
                .value();
            assert!(
                val.contains('\n'),
                "Shift+Enter must insert a newline in the to-do composer; got {val:?}"
            );
        });

        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let v = view.read(cx);
            assert!(
                !v.creating_todo,
                "Enter without Shift must submit and close the to-do composer"
            );
            assert!(
                v.items
                    .iter()
                    .any(|it| it.is_personal_todo() && it.text == "First line\nSecond line"),
                "Enter must add the personal to-do"
            );
        });

        // Reopen composer, type draft, press Escape -> cancels and clears todo_input without adding.
        vcx.simulate_click(new_pt, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_input("Abandoned todo");
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let v = view.read(cx);
            assert!(!v.creating_todo, "Escape must dismiss the to-do composer");
            assert!(
                v.todo_input.is_none(),
                "Escape must discard todo_input draft state"
            );
            assert!(
                !v.items.iter().any(|it| it.text == "Abandoned todo"),
                "Escape must not submit the abandoned to-do"
            );
        });
    }

    #[gpui::test]
    fn later_view_virtualizes_200_plus_items_and_preserves_scroll_on_complete_and_archive(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::Modifiers;
        use gpui_kit::VisualTestContext;
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let slot: Rc<RefCell<Option<Entity<LaterView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let win = cx.open_window(gpui::size(px(800.), px(500.)), move |window, cx| {
            let view = LaterView::new(cx);
            *slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("mounted LaterView");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        let ch = ChannelId::from("C0VIRT");
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                for i in 0..160usize {
                    v.save(
                        SaveRequest {
                            channel: ch.clone(),
                            ts: Ts::from(format!("170000{i:04}.000100")),
                            author: format!("User {i}"),
                            text: format!("Saved message #{i}"),
                            saved: true,
                            due: None,
                        },
                        0,
                        "# engineering".into(),
                        cx,
                    );
                }
                for i in 0..60usize {
                    v.add_todo(format!("Personal to-do #{i}"), cx);
                }
            });
            let _ = window.draw(cx);
        });

        assert_eq!(vcx.read(|cx| view.read(cx).list_state.item_count()), 220);
        let built = (0..220usize)
            .filter(|i| {
                vcx.debug_bounds(Box::leak(format!("later-row-open-{i}").into_boxed_str()))
                    .is_some()
            })
            .count();
        assert!(
            built > 0 && built < 30,
            "220-item LaterView must virtualize per frame (< 30 rows); built {built}"
        );
        assert!(vcx.debug_bounds("later-row-open-0").is_some());
        assert!(vcx.debug_bounds("later-row-open-219").is_none());

        // Scroll midway down the list and verify virtualization follows the viewport.
        vcx.update(|window, cx| {
            view.read(cx).list_state.scroll_to(ListOffset {
                item_ix: 80,
                offset_in_item: px(12.),
            });
            let _ = window.draw(cx);
        });
        let top_before = vcx.read(|cx| view.read(cx).list_state.logical_scroll_top());
        assert_eq!(top_before.item_ix, 80);
        assert_eq!(top_before.offset_in_item, px(12.));
        assert!(vcx.debug_bounds("later-row-open-80").is_some());
        assert!(vcx.debug_bounds("later-row-open-0").is_none());

        // Completing a visible item below scroll top splices cleanly and preserves scroll position.
        let complete_pt = vcx
            .debug_bounds("later-complete-82")
            .expect("later-complete-82 must render in viewport")
            .center();
        vcx.simulate_click(complete_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert_eq!(vcx.read(|cx| view.read(cx).list_state.item_count()), 219);
        let top_after_complete = vcx.read(|cx| view.read(cx).list_state.logical_scroll_top());
        assert_eq!(
            top_after_complete, top_before,
            "completing an item below scroll top must preserve scroll position"
        );

        // Archiving a visible item below scroll top also splices cleanly and preserves scroll.
        let archive_pt = vcx
            .debug_bounds("later-archive-81")
            .expect("later-archive-81 must render in viewport")
            .center();
        vcx.simulate_click(archive_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert_eq!(vcx.read(|cx| view.read(cx).list_state.item_count()), 218);
        let top_after_archive = vcx.read(|cx| view.read(cx).list_state.logical_scroll_top());
        assert_eq!(
            top_after_archive, top_before,
            "archiving an item below scroll top must preserve scroll position"
        );

        // In-place reminder update remeasures the affected row without shifting scroll position.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                let key = v.items[80].key();
                v.set_due(&key, Some(2_000_000_000), cx);
            });
            let _ = window.draw(cx);
        });
        assert_eq!(vcx.read(|cx| view.read(cx).list_state.item_count()), 218);
        assert_eq!(
            vcx.read(|cx| view.read(cx).list_state.logical_scroll_top()),
            top_before,
            "in-place due-chip update must preserve scroll position"
        );

        // Archiving an item ABOVE scroll top shifts item_ix by -1 so the viewport stays anchored.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                let key = v.items[50].key();
                v.set_state(&key, LaterState::Archived, cx);
            });
            let _ = window.draw(cx);
        });
        assert_eq!(vcx.read(|cx| view.read(cx).list_state.item_count()), 217);
        assert_eq!(
            vcx.read(|cx| view.read(cx).list_state.logical_scroll_top().item_ix),
            79,
            "archiving an item above scroll top must shift scroll anchor smoothly to keep the same row visible"
        );

        // Switching filter resets scroll cleanly to top.
        let saved_f = vcx
            .debug_bounds("later-filter-Saved")
            .expect("Saved filter pill")
            .center();
        vcx.simulate_click(saved_f, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert_eq!(
            vcx.read(|cx| view.read(cx).list_state.logical_scroll_top().item_ix),
            0,
            "switching filter must reset scroll position to top"
        );

        // Switching tab resets scroll cleanly to top.
        vcx.update(|window, cx| {
            view.read(cx).list_state.scroll_to(ListOffset {
                item_ix: 40,
                offset_in_item: px(0.),
            });
            let _ = window.draw(cx);
            assert_eq!(view.read(cx).list_state.logical_scroll_top().item_ix, 40);
            view.update(cx, |v, cx| v.show(LaterState::Archived, cx));
            let _ = window.draw(cx);
            assert_eq!(
                view.read(cx).list_state.logical_scroll_top().item_ix,
                0,
                "switching tab must reset scroll position to top"
            );
        });
    }

    #[gpui::test]
    fn replace_live_preserves_unfired_due_reminders_while_suppressing_cold_overdue(
        cx: &mut gpui::TestAppContext,
    ) {
        let view = cx.update(LaterView::new);
        let ch = ChannelId::from("C0LATER");
        let ts_tracked = Ts::from("1700090001.000100");
        let ts_cold = Ts::from("1700090002.000100");
        let ts_resched = Ts::from("1700090003.000100");

        let mk_item = |ts: &Ts, due: Option<u64>| LaterItem {
            workspace: 0,
            channel: ch.clone(),
            ts: ts.clone(),
            label: "#general".into(),
            author: "Ada".into(),
            text: "Follow up".into(),
            state: LaterState::InProgress,
            due,
            fired: false,
            is_todo: false,
            file: None,
        };

        // 1. Cold initial load at t=1_000:
        //    - `ts_tracked` is in the future (`due = 1_010`) -> unfired (`fired == false`).
        //    - `ts_cold` is already historically overdue (`due = 500`) -> suppressed (`fired == true`).
        //    - `ts_resched` is in the future (`due = 1_020`) -> unfired (`fired == false`).
        view.update(cx, |v, cx| {
            v.replace_live_at(
                0,
                vec![
                    mk_item(&ts_tracked, Some(1_010)),
                    mk_item(&ts_cold, Some(500)),
                    mk_item(&ts_resched, Some(1_020)),
                ],
                1_000,
                cx,
            );
        });
        view.read_with(cx, |v, _| {
            let tracked = v
                .items
                .iter()
                .find(|i| i.ts == ts_tracked)
                .expect("tracked item");
            assert!(!tracked.fired, "future reminder starts unfired");
            let cold = v.items.iter().find(|i| i.ts == ts_cold).expect("cold item");
            assert!(
                cold.fired,
                "cold initial load with historical overdue item must start fired"
            );
        });

        // 2. Time advances to t=1_015 (past `ts_tracked`'s due=1_010) and `saved.list` refreshes
        //    BEFORE `take_due` runs: `ts_tracked` was already tracked as unfired, so
        //    `replace_live` MUST keep `fired = false` and `take_due(1_015)` MUST return it.
        view.update(cx, |v, cx| {
            v.replace_live_at(
                0,
                vec![
                    mk_item(&ts_tracked, Some(1_010)),
                    mk_item(&ts_cold, Some(500)),
                    mk_item(&ts_resched, Some(1_050)), // edited to a later future time
                ],
                1_015,
                cx,
            );
        });
        let due = view.update(cx, |v, cx| v.take_due(1_015, cx));
        assert_eq!(
            due.iter().map(|i| &i.ts).collect::<Vec<_>>(),
            vec![&ts_tracked],
            "tracked unfired reminder whose due passed before replace_live must still fire"
        );

        // 3. Subsequent `replace_live` with same due after firing must NOT re-arm `ts_tracked`,
        //    while rescheduling `ts_tracked` to a future time DOES re-arm it.
        view.update(cx, |v, cx| {
            v.replace_live_at(
                0,
                vec![
                    mk_item(&ts_tracked, Some(1_010)),
                    mk_item(&ts_resched, Some(1_050)),
                ],
                1_020,
                cx,
            );
        });
        assert!(
            view.update(cx, |v, cx| v.take_due(1_020, cx)).is_empty(),
            "already-fired reminder with unchanged due must not double-fire"
        );

        view.update(cx, |v, cx| {
            v.replace_live_at(
                0,
                vec![
                    mk_item(&ts_tracked, Some(2_000)),
                    mk_item(&ts_resched, Some(1_050)),
                ],
                1_025,
                cx,
            );
        });
        let due_future = view.update(cx, |v, cx| v.take_due(2_000, cx));
        assert_eq!(
            due_future.len(),
            2,
            "rescheduled future reminder and edited future reminder must both fire at t=2_000"
        );
    }
}
