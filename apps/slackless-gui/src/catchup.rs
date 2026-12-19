//! Local Catch-Up / Daily Briefing view: fast local-store summary of direct mentions, unread
//! channels with counts & top excerpts, active threads, and newly transcribed clips/huddles
//! across the active workspace or all signed-in workspaces.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, Size, h_flex, v_flex,
};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use slackless_core::catchup::{
    CatchUpBriefing, CatchUpMention, CatchUpThread, CatchUpTranscript, CatchUpUnreadChannel,
    CatchUpWindow, MentionKind, TranscriptKind,
};
use slackless_core::types::{ChannelId, TeamId, Ts};

/// Events emitted upward from [`CatchUpView`] to the root [`crate::app::App`].
pub enum CatchUpEvent {
    Close,
    OpenChannel {
        workspace: TeamId,
        channel: ChannelId,
        ts: Option<Ts>,
    },
    OpenThread {
        workspace: TeamId,
        channel: ChannelId,
        thread_ts: Ts,
    },
    OpenHuddleTranscript {
        workspace: TeamId,
        call_id: String,
        channel: Option<ChannelId>,
    },
    WindowChanged,
    ScopeChanged,
    Refresh,
    MarkCaughtUp,
    Summarize,
}

/// Interactive Local Catch-Up / Daily Briefing main-column page.
pub struct CatchUpView {
    briefing: CatchUpBriefing,
    window: CatchUpWindow,
    all_workspaces: bool,
    multi_workspace_available: bool,
    loading: bool,
    error: Option<String>,
}

impl EventEmitter<CatchUpEvent> for CatchUpView {}

impl CatchUpView {
    pub fn new(cx: &mut App) -> Entity<Self> {
        let now = slackless_core::types::time::now_epoch_secs();
        cx.new(|_| Self {
            briefing: CatchUpBriefing::empty(CatchUpWindow::SinceLastVisit, now),
            window: CatchUpWindow::SinceLastVisit,
            all_workspaces: false,
            multi_workspace_available: false,
            loading: false,
            error: None,
        })
    }

    pub fn window(&self) -> CatchUpWindow {
        self.window
    }

    pub fn all_workspaces(&self) -> bool {
        self.all_workspaces
    }

    /// Update whether multi-workspace Catch-Up is available. Returns `true` if `all_workspaces`
    /// was forced from `true` back to `false` without emitting [`CatchUpEvent::ScopeChanged`],
    /// so callers like `refresh_catchup` can run a single refresh directly.
    pub fn set_multi_workspace_available(
        &mut self,
        available: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut scope_reset = false;
        if self.multi_workspace_available != available {
            self.multi_workspace_available = available;
            if !available && self.all_workspaces {
                self.all_workspaces = false;
                scope_reset = true;
            }
            cx.notify();
        }
        scope_reset
    }

    pub fn set_loading(&mut self, loading: bool, cx: &mut Context<Self>) {
        self.loading = loading;
        if loading {
            self.error = None;
        }
        cx.notify();
    }

    pub fn set_briefing(&mut self, briefing: CatchUpBriefing, cx: &mut Context<Self>) {
        self.briefing = briefing;
        self.loading = false;
        self.error = None;
        cx.notify();
    }

    pub fn set_error(&mut self, error: String, cx: &mut Context<Self>) {
        self.error = Some(error);
        self.loading = false;
        cx.notify();
    }

    /// Drop the outgoing workspace's briefing, loading state, and error on a workspace switch so
    /// Workspace A's mentions, unread channels, threads, or transcripts never flash or get
    /// summarized in Workspace B.
    pub fn clear_for_workspace(&mut self, cx: &mut Context<Self>) {
        let now = slackless_core::types::time::now_epoch_secs();
        self.briefing = CatchUpBriefing::empty(self.window, now);
        self.loading = false;
        self.error = None;
        cx.notify();
    }

    pub fn select_window(&mut self, window: CatchUpWindow, cx: &mut Context<Self>) {
        if self.window != window {
            self.window = window;
            cx.emit(CatchUpEvent::WindowChanged);
            cx.notify();
        }
    }

    pub fn select_scope(&mut self, all_workspaces: bool, cx: &mut Context<Self>) {
        let all_workspaces = all_workspaces && self.multi_workspace_available;
        if self.all_workspaces != all_workspaces {
            self.all_workspaces = all_workspaces;
            cx.emit(CatchUpEvent::ScopeChanged);
            cx.notify();
        }
    }

    pub fn current_briefing(&self) -> CatchUpBriefing {
        self.briefing.clone()
    }

    #[cfg(test)]
    pub fn briefing(&self) -> &CatchUpBriefing {
        &self.briefing
    }

    fn format_relative(ts_secs: i64, now_secs: i64) -> String {
        if ts_secs <= 0 {
            return String::new();
        }
        let delta = now_secs.saturating_sub(ts_secs).max(0);
        if delta < 60 {
            "just now".to_owned()
        } else if delta < 3_600 {
            format!("{}m ago", delta / 60)
        } else if delta < 86_400 {
            format!("{}h ago", delta / 3_600)
        } else {
            format!("{}d ago", delta / 86_400)
        }
    }

    fn render_section_header(icon: IconName, title: &'static str, count: usize, cx: &App) -> Div {
        let theme = cx.theme();
        h_flex().items_center().justify_between().pb_1().child(
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    Icon::new(icon)
                        .size(px(14.))
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.muted_foreground)
                        .child(title.to_uppercase()),
                )
                .child(
                    Self::chip(count.to_string())
                        .bg(theme.secondary)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground),
                ),
        )
    }

    /// The briefing's card: a hairline-bordered rounded row that highlights on hover. Its
    /// rows sit 4px apart (an unread channel's 6px).
    fn card(id: SharedString, cx: &App) -> Stateful<Div> {
        let theme = cx.theme();
        v_flex()
            .id(id)
            .w_full()
            .min_w_0()
            .gap_1()
            .px_3()
            .py_2()
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border.opacity(0.7))
            .bg(theme.background)
            .cursor_pointer()
            .hover(move |el| el.bg(theme.secondary.opacity(0.65)))
    }

    /// A card's header line: `lead` (the title group) at its left, `tail` (the chips and
    /// the relative time) at its right end.
    fn card_header(lead: Div, tail: Div) -> Div {
        h_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .justify_between()
            .gap_2()
            .child(lead)
            .child(tail)
    }

    /// The left of a card's header: the title, then its "in #channel" and workspace chips.
    fn card_lead() -> Div {
        h_flex().flex_1().min_w_0().items_center().gap_1p5()
    }

    /// The right of a card's header: the chips, then the relative time.
    fn card_tail() -> Div {
        h_flex().flex_none().items_center().gap_2()
    }

    /// A card's semibold truncated title: an author, a channel, a transcript's name.
    fn card_title(text: String, cx: &App) -> Div {
        div()
            .min_w_0()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(cx.theme().foreground)
            .truncate()
            .child(text)
    }

    /// The muted "in #channel" after a mention's author or a transcript's title.
    fn card_place(label: &str, cx: &App) -> Div {
        div()
            .min_w_0()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .truncate()
            .child(format!("in {label}"))
    }

    /// The workspace chip a card carries when the briefing spans several workspaces.
    fn workspace_badge(label: String, cx: &App) -> Div {
        div()
            .flex_none()
            .px_1p5()
            .py(px(1.))
            .rounded(px(4.))
            .bg(cx.theme().secondary)
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(label)
    }

    /// A rounded chip (a count, a kind); the caller colors and weights it.
    fn chip(text: String) -> Div {
        div()
            .px_1p5()
            .py(px(1.))
            .rounded_full()
            .text_xs()
            .child(text)
    }

    /// The relative time at a card's right end.
    fn card_stamp(ts_secs: i64, now_secs: i64, cx: &App) -> Div {
        div()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(Self::format_relative(ts_secs, now_secs))
    }

    fn render_mention_row(
        &self,
        ix: usize,
        m: &CatchUpMention,
        show_workspace: bool,
        now_secs: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let badge_color = match m.kind {
            MentionKind::DirectMention => cx.theme().danger,
            MentionKind::DirectMessage => cx.theme().primary,
            MentionKind::Broadcast => cx.theme().warning,
        };
        let ws = m.workspace.clone();
        let ch = m.channel.clone();
        let ts = m.ts.clone();
        let thread_ts = m.thread_ts.clone();

        Self::card(SharedString::from(format!("catchup-mention-{ix}")), cx)
            .debug_selector(move || format!("catchup-mention-{ix}"))
            .on_click(cx.listener(move |_, _, _, cx| {
                if let Some(root_ts) = thread_ts.clone() {
                    cx.emit(CatchUpEvent::OpenThread {
                        workspace: ws.clone(),
                        channel: ch.clone(),
                        thread_ts: root_ts,
                    });
                } else {
                    cx.emit(CatchUpEvent::OpenChannel {
                        workspace: ws.clone(),
                        channel: ch.clone(),
                        ts: Some(ts.clone()),
                    });
                }
            }))
            .child(Self::card_header(
                Self::card_lead()
                    .child(Self::card_title(m.author_name.clone(), cx))
                    .child(Self::card_place(&m.channel_label, cx))
                    .when(show_workspace, |row| {
                        row.child(Self::workspace_badge(
                            workspace_label(&m.workspace_name, &m.workspace),
                            cx,
                        ))
                    }),
                Self::card_tail()
                    .child(
                        Self::chip(m.kind.label().to_owned())
                            .bg(badge_color.opacity(0.16))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(badge_color),
                    )
                    .child(Self::card_stamp(m.created_at, now_secs, cx)),
            ))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_sm()
                    .text_color(cx.theme().foreground.opacity(0.9))
                    .truncate()
                    .child(m.excerpt.clone()),
            )
            .into_any_element()
    }

    fn render_unread_card(
        &self,
        ix: usize,
        u: &CatchUpUnreadChannel,
        show_workspace: bool,
        now_secs: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (ws, ch, latest_ts) = (u.workspace.clone(), u.channel.clone(), u.latest_ts.clone());

        Self::card(SharedString::from(format!("catchup-unread-{ix}")), cx)
            .gap_1p5()
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(CatchUpEvent::OpenChannel {
                    workspace: ws.clone(),
                    channel: ch.clone(),
                    ts: Some(latest_ts.clone()),
                });
            }))
            .child(Self::card_header(
                Self::card_lead()
                    .child(
                        Icon::new(if u.is_dm {
                            IconName::User
                        } else {
                            IconName::Hash
                        })
                        .flex_none()
                        .size(px(13.))
                        .text_color(theme.muted_foreground),
                    )
                    .child(Self::card_title(u.channel_label.clone(), cx))
                    .when(show_workspace, |row| {
                        row.child(Self::workspace_badge(
                            workspace_label(&u.workspace_name, &u.workspace),
                            cx,
                        ))
                    }),
                Self::card_tail()
                    .gap_1p5()
                    .when(u.mention_count > 0, |row| {
                        row.child(
                            Self::chip(format!("@{}", u.mention_count))
                                .bg(theme.danger)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.danger_foreground),
                        )
                    })
                    .child(
                        Self::chip(format!(
                            "{} {}",
                            u.message_count,
                            if u.message_count == 1 { "msg" } else { "msgs" }
                        ))
                        .bg(theme.secondary)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground),
                    )
                    .child(Self::card_stamp(u.latest_at, now_secs, cx)),
            ))
            .children(u.excerpts.iter().map(|ex| {
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_baseline()
                    .gap_1p5()
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child(format!("{}:", ex.author_name)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.foreground.opacity(0.88))
                            .truncate()
                            .child(ex.text.clone()),
                    )
            }))
            .into_any_element()
    }

    fn render_thread_row(
        &self,
        ix: usize,
        t: &CatchUpThread,
        show_workspace: bool,
        now_secs: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (ws, ch, thread_ts) = (t.workspace.clone(), t.channel.clone(), t.thread_ts.clone());

        Self::card(SharedString::from(format!("catchup-thread-{ix}")), cx)
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(CatchUpEvent::OpenThread {
                    workspace: ws.clone(),
                    channel: ch.clone(),
                    thread_ts: thread_ts.clone(),
                });
            }))
            .child(Self::card_header(
                Self::card_lead()
                    .child(Self::card_title(t.channel_label.clone(), cx))
                    .when(show_workspace, |row| {
                        row.child(Self::workspace_badge(
                            workspace_label(&t.workspace_name, &t.workspace),
                            cx,
                        ))
                    }),
                Self::card_tail()
                    .child(
                        Self::chip(format!(
                            "+{} new ({} total)",
                            t.new_reply_count, t.total_reply_count
                        ))
                        .bg(theme.primary.opacity(0.16))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.primary),
                    )
                    .child(Self::card_stamp(t.latest_reply_at, now_secs, cx)),
            ))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .truncate()
                    .child(format!("{}: {}", t.root_author, t.root_excerpt)),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_sm()
                    .text_color(theme.foreground.opacity(0.92))
                    .truncate()
                    .child(format!(
                        "Latest \u{2014} {}: {}",
                        t.latest_reply_author, t.latest_reply_excerpt
                    )),
            )
            .into_any_element()
    }

    fn render_transcript_row(
        &self,
        ix: usize,
        tr: &CatchUpTranscript,
        show_workspace: bool,
        now_secs: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let icon = match tr.kind {
            TranscriptKind::FileClip => IconName::Video,
            TranscriptKind::Huddle => IconName::Headphones,
        };
        let (ws, ch, ts, call_id, kind) = (
            tr.workspace.clone(),
            tr.channel.clone(),
            tr.message_ts.clone(),
            tr.call_id.clone(),
            tr.kind,
        );

        Self::card(SharedString::from(format!("catchup-transcript-{ix}")), cx)
            .debug_selector(move || format!("catchup-transcript-{ix}"))
            .on_click(cx.listener(move |_, _, _, cx| match kind {
                TranscriptKind::Huddle => {
                    if let Some(cid) = call_id.clone() {
                        cx.emit(CatchUpEvent::OpenHuddleTranscript {
                            workspace: ws.clone(),
                            call_id: cid,
                            channel: ch.clone(),
                        });
                    } else if let Some(channel) = ch.clone() {
                        cx.emit(CatchUpEvent::OpenChannel {
                            workspace: ws.clone(),
                            channel,
                            ts: ts.clone(),
                        });
                    }
                }
                TranscriptKind::FileClip => {
                    if let Some(channel) = ch.clone() {
                        cx.emit(CatchUpEvent::OpenChannel {
                            workspace: ws.clone(),
                            channel,
                            ts: ts.clone(),
                        });
                    }
                }
            }))
            .child(Self::card_header(
                Self::card_lead()
                    .child(
                        Icon::new(icon)
                            .flex_none()
                            .size(px(14.))
                            .text_color(theme.primary),
                    )
                    .child(Self::card_title(tr.title.clone(), cx))
                    .when_some(tr.channel_label.clone(), |row, label| {
                        row.child(Self::card_place(&label, cx))
                    })
                    .when(show_workspace, |row| {
                        row.child(Self::workspace_badge(
                            workspace_label(&tr.workspace_name, &tr.workspace),
                            cx,
                        ))
                    }),
                Self::card_tail()
                    .child(
                        Self::chip(format!("{} \u{00B7} {}", tr.kind.label(), tr.source))
                            .bg(theme.secondary)
                            .text_color(theme.muted_foreground),
                    )
                    .child(Self::card_stamp(tr.updated_at, now_secs, cx)),
            ))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_sm()
                    .text_color(theme.foreground.opacity(0.9))
                    .truncate()
                    .child(tr.excerpt.clone()),
            )
            .into_any_element()
    }
}

/// The name a card shows for a workspace: its own, else its id.
fn workspace_label(name: &Option<String>, workspace: &TeamId) -> String {
    name.clone()
        .unwrap_or_else(|| workspace.as_str().to_owned())
}

impl Render for CatchUpView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let border = theme.border;
        let secondary = theme.secondary;

        let now_secs = self.briefing.generated_at_secs;
        let show_workspace = self.all_workspaces && self.briefing.workspaces.len() > 1;
        let ws_summary = if self.briefing.workspaces.is_empty() {
            "Local archive".to_owned()
        } else if self.briefing.workspaces.len() == 1 {
            self.briefing.workspaces[0]
                .name
                .clone()
                .unwrap_or_else(|| self.briefing.workspaces[0].team_id.as_str().to_owned())
        } else {
            format!("{} workspaces", self.briefing.workspaces.len())
        };
        let subtitle = if self.loading {
            format!(
                "{} \u{00B7} {} \u{00B7} Refreshing…",
                ws_summary,
                self.window.label()
            )
        } else if self.error.is_some() {
            format!("{} \u{00B7} {}", ws_summary, self.window.label())
        } else {
            format!(
                "{} \u{00B7} {} \u{00B7} {} mentions, {} unread channels, {} threads, {} transcripts",
                ws_summary,
                self.briefing.window.label(),
                self.briefing.mentions.len(),
                self.briefing.unread_channels.len(),
                self.briefing.active_threads.len(),
                self.briefing.transcripts.len(),
            )
        };

        let window_buttons = [
            (
                CatchUpWindow::SinceLastVisit,
                "catchup-win-visit",
                "Since last visit",
            ),
            (CatchUpWindow::Last24h, "catchup-win-24h", "Last 24h"),
            (CatchUpWindow::Last7d, "catchup-win-7d", "Last 7d"),
        ];

        let active_window = self.window;
        let all_ws = self.all_workspaces;

        let header = v_flex()
            .flex_none()
            .w_full()
            .gap_2()
            .px_5()
            .py_3()
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::Sparkles)
                                    .flex_none()
                                    .size(px(18.))
                                    .text_color(theme.primary),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(fg)
                                            .child("Catch-Up"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .truncate()
                                            .child(subtitle),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Button::new("catchup-summarize")
                                    .debug_selector(|| "catchup-summarize".to_owned())
                                    .outline()
                                    .with_size(Size::Small)
                                    .icon(IconName::Sparkles)
                                    .label("Summarize")
                                    .tooltip("Summarize Catch-Up briefing")
                                    .disabled(
                                        self.loading
                                            || self.error.is_some()
                                            || self.briefing.is_empty(),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if !this.loading
                                            && this.error.is_none()
                                            && !this.briefing.is_empty()
                                        {
                                            cx.emit(CatchUpEvent::Summarize);
                                        }
                                    })),
                            )
                            .child(
                                Button::new("catchup-refresh")
                                    .ghost()
                                    .with_size(Size::Small)
                                    .icon(IconName::RefreshCw)
                                    .tooltip("Refresh briefing")
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(CatchUpEvent::Refresh);
                                    })),
                            )
                            .child(
                                Button::new("catchup-mark-caught-up")
                                    .outline()
                                    .with_size(Size::Small)
                                    .icon(IconName::CheckCheck)
                                    .label("Mark caught up")
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(CatchUpEvent::MarkCaughtUp);
                                    })),
                            )
                            .child(
                                Button::new("catchup-close")
                                    .ghost()
                                    .with_size(Size::Small)
                                    .icon(IconName::X)
                                    .tooltip("Close Catch-Up")
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(CatchUpEvent::Close);
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .p(px(2.))
                            .rounded(px(7.))
                            .bg(secondary.opacity(0.6))
                            .children(window_buttons.into_iter().map(|(win, id, label)| {
                                let selected = active_window == win;
                                let btn = Button::new(id)
                                    .with_size(Size::XSmall)
                                    .label(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_window(win, cx);
                                    }));
                                if selected { btn.primary() } else { btn.ghost() }
                            })),
                    )
                    .when(self.multi_workspace_available, |row| {
                        let btn_this = Button::new("catchup-scope-this")
                            .with_size(Size::XSmall)
                            .label("This workspace")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.select_scope(false, cx);
                            }));
                        let btn_all = Button::new("catchup-scope-all")
                            .with_size(Size::XSmall)
                            .label("All workspaces")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.select_scope(true, cx);
                            }));
                        row.child(
                            h_flex()
                                .items_center()
                                .gap_1()
                                .p(px(2.))
                                .rounded(px(7.))
                                .bg(secondary.opacity(0.6))
                                .child(if !all_ws {
                                    btn_this.primary()
                                } else {
                                    btn_this.ghost()
                                })
                                .child(if all_ws {
                                    btn_all.primary()
                                } else {
                                    btn_all.ghost()
                                }),
                        )
                    }),
            );

        let body = if self.loading {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .p_8()
                .child(
                    Icon::new(IconName::RefreshCw)
                        .size(px(22.))
                        .text_color(muted),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("Building your Catch-Up briefing from local archive\u{2026}"),
                )
                .into_any_element()
        } else if let Some(err) = &self.error {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .p_8()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .size(px(22.))
                        .text_color(theme.danger),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(fg)
                        .child("Could not build Catch-Up"),
                )
                .child(div().text_xs().text_color(muted).child(err.clone()))
                .into_any_element()
        } else if self.briefing.is_empty() {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .p_8()
                .child(
                    Icon::new(IconName::CheckCheck)
                        .size(px(26.))
                        .text_color(theme.primary),
                )
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(fg)
                        .child("You\u{2019}re all caught up"),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("No new mentions, unread channels, active threads, or transcripts in this window."),
                )
                .into_any_element()
        } else {
            let mut mentions = Vec::with_capacity(self.briefing.mentions.len());
            for (ix, m) in self.briefing.mentions.iter().enumerate() {
                mentions.push(self.render_mention_row(ix, m, show_workspace, now_secs, cx));
            }
            let mut unreads = Vec::with_capacity(self.briefing.unread_channels.len());
            for (ix, u) in self.briefing.unread_channels.iter().enumerate() {
                unreads.push(self.render_unread_card(ix, u, show_workspace, now_secs, cx));
            }
            let mut threads = Vec::with_capacity(self.briefing.active_threads.len());
            for (ix, t) in self.briefing.active_threads.iter().enumerate() {
                threads.push(self.render_thread_row(ix, t, show_workspace, now_secs, cx));
            }
            let mut transcripts = Vec::with_capacity(self.briefing.transcripts.len());
            for (ix, tr) in self.briefing.transcripts.iter().enumerate() {
                transcripts.push(self.render_transcript_row(ix, tr, show_workspace, now_secs, cx));
            }

            v_flex()
                .id("catchup-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px_5()
                .py_4()
                .gap_5()
                .when(!mentions.is_empty(), |col| {
                    col.child(
                        v_flex()
                            .gap_2()
                            .child(Self::render_section_header(
                                IconName::Bell,
                                "Direct mentions & DMs",
                                mentions.len(),
                                cx,
                            ))
                            .children(mentions),
                    )
                })
                .when(!unreads.is_empty(), |col| {
                    col.child(
                        v_flex()
                            .gap_2()
                            .child(Self::render_section_header(
                                IconName::Inbox,
                                "Unread channels",
                                unreads.len(),
                                cx,
                            ))
                            .children(unreads),
                    )
                })
                .when(!threads.is_empty(), |col| {
                    col.child(
                        v_flex()
                            .gap_2()
                            .child(Self::render_section_header(
                                IconName::MessageSquareText,
                                "Active threads",
                                threads.len(),
                                cx,
                            ))
                            .children(threads),
                    )
                })
                .when(!transcripts.is_empty(), |col| {
                    col.child(
                        v_flex()
                            .gap_2()
                            .child(Self::render_section_header(
                                IconName::Headphones,
                                "New transcripts",
                                transcripts.len(),
                                cx,
                            ))
                            .children(transcripts),
                    )
                })
                .into_any_element()
        };

        v_flex()
            .id("catchup-view")
            .size_full()
            .min_w_0()
            .bg(bg)
            .child(header)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::gpui::TestAppContext;
    use slackless_core::catchup::{
        CatchUpExcerpt, CatchUpMention, CatchUpThread, CatchUpTranscript, CatchUpUnreadChannel,
        CatchUpWorkspaceSummary,
    };

    use super::*;

    #[gpui_kit::gpui::test]
    fn catchup_view_emits_window_and_scope_changes_and_renders_briefing(cx: &mut TestAppContext) {
        let view = cx.update(CatchUpView::new);
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let events_sub = events.clone();
        cx.update(|cx| {
            let _sub = cx.subscribe(&view, move |view, event, cx| match event {
                CatchUpEvent::WindowChanged => {
                    let label = view.read(cx).window.label();
                    events_sub.borrow_mut().push(format!("window:{label}"));
                }
                CatchUpEvent::ScopeChanged => {
                    let all = view.read(cx).all_workspaces;
                    events_sub.borrow_mut().push(format!("scope:{all}"));
                }
                _ => {}
            });
            _sub.detach();
        });

        let now = 1_750_000_000;
        let briefing = CatchUpBriefing {
            generated_at_secs: now,
            window: CatchUpWindow::Last24h,
            cutoff_secs: now - 86_400,
            workspaces: vec![CatchUpWorkspaceSummary {
                team_id: TeamId::from("T1"),
                name: Some("Acme".into()),
                cutoff_secs: now - 86_400,
            }],
            mentions: vec![CatchUpMention {
                workspace: TeamId::from("T1"),
                workspace_name: Some("Acme".into()),
                channel: ChannelId::from("C1"),
                channel_label: "#general".into(),
                ts: Ts::from("1749999000.000100"),
                thread_ts: None,
                author_id: None,
                author_name: "Alice".into(),
                excerpt: "Check the release notes".into(),
                created_at: now - 1000,
                kind: MentionKind::DirectMention,
            }],
            unread_channels: vec![CatchUpUnreadChannel {
                workspace: TeamId::from("T1"),
                workspace_name: Some("Acme".into()),
                channel: ChannelId::from("C1"),
                channel_label: "#general".into(),
                is_dm: false,
                message_count: 3,
                mention_count: 1,
                latest_ts: Ts::from("1749999000.000100"),
                latest_at: now - 1000,
                excerpts: vec![CatchUpExcerpt {
                    ts: Ts::from("1749999000.000100"),
                    author_name: "Alice".into(),
                    text: "Check the release notes".into(),
                    created_at: now - 1000,
                }],
            }],
            active_threads: vec![CatchUpThread {
                workspace: TeamId::from("T1"),
                workspace_name: Some("Acme".into()),
                channel: ChannelId::from("C1"),
                channel_label: "#general".into(),
                thread_ts: Ts::from("1749998000.000100"),
                root_author: "Bob".into(),
                root_excerpt: "Deploy plan".into(),
                new_reply_count: 2,
                total_reply_count: 5,
                latest_reply_ts: Ts::from("1749999500.000100"),
                latest_reply_author: "Alice".into(),
                latest_reply_excerpt: "Green on staging".into(),
                latest_reply_at: now - 500,
            }],
            transcripts: vec![CatchUpTranscript {
                workspace: TeamId::from("T1"),
                workspace_name: Some("Acme".into()),
                kind: TranscriptKind::Huddle,
                channel: Some(ChannelId::from("C1")),
                channel_label: Some("#general".into()),
                message_ts: None,
                file_id: None,
                call_id: Some("R1".into()),
                title: "Huddle in #general".into(),
                source: "local".into(),
                excerpt: "Agreed on Friday launch".into(),
                updated_at: now - 200,
            }],
        };

        view.update(cx, |v, cx| {
            v.set_multi_workspace_available(true, cx);
            v.select_window(CatchUpWindow::Last7d, cx);
            v.select_scope(true, cx);
            v.set_briefing(briefing, cx);
        });

        view.read_with(cx, |v, _| {
            assert_eq!(v.window(), CatchUpWindow::Last7d);
            assert!(v.all_workspaces());
            assert_eq!(v.briefing().mentions.len(), 1);
            assert_eq!(v.briefing().unread_channels.len(), 1);
            assert_eq!(v.briefing().active_threads.len(), 1);
            assert_eq!(v.briefing().transcripts.len(), 1);
        });
        assert_eq!(
            *events.borrow(),
            vec!["window:Last 7d".to_owned(), "scope:true".to_owned()]
        );
    }

    #[gpui_kit::gpui::test]
    fn catchup_view_guards_single_workspace_scope_and_formats_relative_boundaries(
        cx: &mut TestAppContext,
    ) {
        let now = 1_750_000_000;
        assert_eq!(CatchUpView::format_relative(0, now), "");
        assert_eq!(CatchUpView::format_relative(-10, now), "");
        assert_eq!(CatchUpView::format_relative(now + 30, now), "just now");
        assert_eq!(CatchUpView::format_relative(now, now), "just now");
        assert_eq!(CatchUpView::format_relative(now - 59, now), "just now");
        assert_eq!(CatchUpView::format_relative(now - 60, now), "1m ago");
        assert_eq!(CatchUpView::format_relative(now - 3_599, now), "59m ago");
        assert_eq!(CatchUpView::format_relative(now - 3_600, now), "1h ago");
        assert_eq!(CatchUpView::format_relative(now - 86_399, now), "23h ago");
        assert_eq!(CatchUpView::format_relative(now - 86_400, now), "1d ago");

        let view = cx.update(CatchUpView::new);
        view.update(cx, |v, cx| {
            // Single-workspace mode ignores `select_scope(true)`.
            v.select_scope(true, cx);
            assert!(!v.all_workspaces());

            // Enabling then disabling multi-workspace resets `all_workspaces` back to false.
            v.set_multi_workspace_available(true, cx);
            v.select_scope(true, cx);
            assert!(v.all_workspaces());
            v.set_multi_workspace_available(false, cx);
            assert!(!v.all_workspaces());

            // `set_loading(true)` clears any previous error; `set_error` stops loading.
            v.set_error("disk locked".into(), cx);
            assert!(!v.loading);
            assert_eq!(v.error.as_deref(), Some("disk locked"));
            v.set_loading(true, cx);
            assert!(v.loading);
            assert!(v.error.is_none());
        });
    }

    #[gpui_kit::gpui::test]
    fn catchup_view_renders_briefing_cards_and_emits_navigation_events_on_click(
        cx: &mut TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use gpui_kit::Modifiers;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let now = 1_750_000_000;
        let briefing = CatchUpBriefing {
            generated_at_secs: now,
            window: CatchUpWindow::Last24h,
            cutoff_secs: now - 86_400,
            workspaces: vec![CatchUpWorkspaceSummary {
                team_id: TeamId::from("T1"),
                name: Some("Acme".into()),
                cutoff_secs: now - 86_400,
            }],
            mentions: vec![CatchUpMention {
                workspace: TeamId::from("T1"),
                workspace_name: Some("Acme".into()),
                channel: ChannelId::from("C1"),
                channel_label: "#general".into(),
                ts: Ts::from("1749999000.000100"),
                thread_ts: None,
                author_id: None,
                author_name: "Alice".into(),
                excerpt: "Please check deployment".into(),
                created_at: now - 1000,
                kind: MentionKind::DirectMention,
            }],
            unread_channels: vec![CatchUpUnreadChannel {
                workspace: TeamId::from("T1"),
                workspace_name: Some("Acme".into()),
                channel: ChannelId::from("C2"),
                channel_label: "#ops".into(),
                is_dm: false,
                message_count: 3,
                mention_count: 1,
                latest_ts: Ts::from("1749999100.000100"),
                latest_at: now - 1000,
                excerpts: vec![CatchUpExcerpt {
                    ts: Ts::from("1749999100.000100"),
                    author_name: "Bob".into(),
                    text: "Rollout healthy".into(),
                    created_at: now - 1000,
                }],
            }],
            active_threads: vec![CatchUpThread {
                workspace: TeamId::from("T1"),
                workspace_name: Some("Acme".into()),
                channel: ChannelId::from("C1"),
                channel_label: "#general".into(),
                thread_ts: Ts::from("1749998000.000100"),
                root_author: "Bob".into(),
                root_excerpt: "Launch checklist".into(),
                new_reply_count: 2,
                total_reply_count: 5,
                latest_reply_ts: Ts::from("1749999500.000100"),
                latest_reply_author: "Alice".into(),
                latest_reply_excerpt: "Green on staging".into(),
                latest_reply_at: now - 500,
            }],
            transcripts: vec![
                CatchUpTranscript {
                    workspace: TeamId::from("T1"),
                    workspace_name: Some("Acme".into()),
                    kind: TranscriptKind::Huddle,
                    channel: Some(ChannelId::from("C1")),
                    channel_label: Some("#general".into()),
                    message_ts: None,
                    file_id: None,
                    call_id: Some("R1".into()),
                    title: "Huddle in #general".into(),
                    source: "local".into(),
                    excerpt: "Agreed on Friday launch".into(),
                    updated_at: now - 200,
                },
                CatchUpTranscript {
                    workspace: TeamId::from("T1"),
                    workspace_name: Some("Acme".into()),
                    kind: TranscriptKind::FileClip,
                    channel: Some(ChannelId::from("C2")),
                    channel_label: Some("#ops".into()),
                    message_ts: Some(Ts::from("1749999200.000100")),
                    file_id: Some(slackless_core::types::FileId::from("F0CLIP1")),
                    call_id: None,
                    title: "demo.mov".into(),
                    source: "parakeet".into(),
                    excerpt: "Clip walkthrough".into(),
                    updated_at: now - 100,
                },
            ],
        };

        let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        let slot: Rc<RefCell<Option<Entity<CatchUpView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let win = cx.open_window(
            gpui_kit::size(gpui_kit::px(900.), gpui_kit::px(1200.)),
            move |window, cx| {
                let v = CatchUpView::new(cx);
                *slot_in.borrow_mut() = Some(v.clone());
                gpui_kit::component::Root::new(v, window, cx)
            },
        );
        let view = slot.borrow_mut().take().expect("mounted CatchUpView");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            cx.subscribe(&view, move |_, ev: &CatchUpEvent, _| match ev {
                CatchUpEvent::OpenChannel { channel, .. } => {
                    ev_sub.borrow_mut().push(format!("ch:{}", channel.as_str()))
                }
                CatchUpEvent::OpenHuddleTranscript { call_id, .. } => {
                    ev_sub.borrow_mut().push(format!("huddle:{call_id}"))
                }
                CatchUpEvent::OpenThread { channel, .. } => {
                    ev_sub.borrow_mut().push(format!("th:{}", channel.as_str()))
                }
                CatchUpEvent::WindowChanged => ev_sub.borrow_mut().push("window".into()),
                CatchUpEvent::ScopeChanged => ev_sub.borrow_mut().push("scope".into()),
                _ => {}
            })
            .detach();
            view.update(cx, |v, cx| {
                v.set_multi_workspace_available(true, cx);
                v.select_scope(true, cx);
                v.set_loading(true, cx);
            });
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("catchup-mention-0").is_none());

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| v.set_error("archive locked".into(), cx));
            let _ = window.draw(cx);
            assert_eq!(view.read(cx).error.as_deref(), Some("archive locked"));
        });
        assert!(vcx.debug_bounds("catchup-mention-0").is_none());

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.set_briefing(CatchUpBriefing::empty(CatchUpWindow::Last24h, now), cx);
            });
            let _ = window.draw(cx);
            assert!(view.read(cx).error.is_none());
            assert!(!view.read(cx).loading);
        });
        assert!(vcx.debug_bounds("catchup-mention-0").is_none());

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.select_window(CatchUpWindow::Last7d, cx);
                v.select_scope(false, cx);
                v.set_briefing(briefing, cx);
            });
            let _ = window.draw(cx);
            assert_eq!(view.read(cx).window(), CatchUpWindow::Last7d);
            assert!(!view.read(cx).all_workspaces());
        });

        for sel in [
            "catchup-mention-0",
            "catchup-transcript-0",
            "catchup-transcript-1",
        ] {
            let pt = vcx
                .debug_bounds(sel)
                .unwrap_or_else(|| panic!("{sel} card must render"))
                .center();
            vcx.simulate_click(pt, Modifiers::default());
        }
        vcx.run_until_parked();
        let log = events.borrow();
        assert!(log.contains(&"window".to_owned()), "got {log:?}");
        assert!(log.contains(&"scope".to_owned()), "got {log:?}");
        assert!(log.contains(&"ch:C1".to_owned()), "got {log:?}");
        assert!(log.contains(&"huddle:R1".to_owned()), "got {log:?}");
        assert!(log.contains(&"ch:C2".to_owned()), "got {log:?}");
    }

    #[gpui_kit::gpui::test]
    fn set_multi_workspace_available_false_flips_all_workspaces_without_emitting_scope_changed(
        cx: &mut TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        let view = cx.update(CatchUpView::new);
        let scope_events: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
        let scope_sub = scope_events.clone();
        cx.update(|cx| {
            cx.subscribe(&view, move |view, ev: &CatchUpEvent, cx| {
                if matches!(ev, CatchUpEvent::ScopeChanged) {
                    scope_sub.borrow_mut().push(view.read(cx).all_workspaces());
                }
            })
            .detach();
        });

        view.update(cx, |v, cx| {
            assert!(!v.set_multi_workspace_available(true, cx));
            v.select_scope(true, cx);
            assert!(v.all_workspaces());
        });
        view.update(cx, |v, cx| {
            // Losing multi-workspace availability resets `all_workspaces` and returns `true`
            // without emitting `ScopeChanged` (so `refresh_catchup` does not trigger a duplicate refresh).
            assert!(v.set_multi_workspace_available(false, cx));
            assert!(!v.all_workspaces());
        });
        view.update(cx, |v, cx| {
            // Calling again while already false returns `false`.
            assert!(!v.set_multi_workspace_available(false, cx));
            // Toggling availability when `all_workspaces` is already false returns `false`.
            assert!(!v.set_multi_workspace_available(true, cx));
            assert!(!v.set_multi_workspace_available(false, cx));
        });
        cx.run_until_parked();

        assert_eq!(*scope_events.borrow(), vec![true]);
    }

    #[gpui_kit::gpui::test]
    fn summarize_button_is_disabled_when_empty_loading_or_errored_and_emits_with_items(
        cx: &mut TestAppContext,
    ) {
        use std::cell::Cell;
        use std::cell::RefCell;
        use std::rc::Rc;

        use gpui_kit::Modifiers;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let summarize_clicks = Rc::new(Cell::new(0usize));
        let clicks_sub = summarize_clicks.clone();
        let slot: Rc<RefCell<Option<Entity<CatchUpView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let win = cx.open_window(
            gpui_kit::size(gpui_kit::px(900.), gpui_kit::px(600.)),
            move |window, cx| {
                let v = CatchUpView::new(cx);
                *slot_in.borrow_mut() = Some(v.clone());
                gpui_kit::component::Root::new(v, window, cx)
            },
        );
        let view = slot.borrow_mut().take().expect("mounted CatchUpView");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            cx.subscribe(&view, move |_, ev: &CatchUpEvent, _| {
                if matches!(ev, CatchUpEvent::Summarize) {
                    clicks_sub.set(clicks_sub.get() + 1);
                }
            })
            .detach();
            let _ = window.draw(cx);
        });

        // 1. Empty briefing: clicking Summarize must NOT emit CatchUpEvent::Summarize.
        let btn_pt = vcx
            .debug_bounds("catchup-summarize")
            .expect("catchup-summarize button must render")
            .center();
        vcx.simulate_click(btn_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            summarize_clicks.get(),
            0,
            "empty briefing must disable Summarize"
        );

        let now = 1_750_000_000;
        let populated = CatchUpBriefing {
            generated_at_secs: now,
            window: CatchUpWindow::Last24h,
            cutoff_secs: now - 86_400,
            workspaces: vec![CatchUpWorkspaceSummary {
                team_id: TeamId::from("T1"),
                name: Some("Acme".into()),
                cutoff_secs: now - 86_400,
            }],
            mentions: vec![CatchUpMention {
                workspace: TeamId::from("T1"),
                workspace_name: Some("Acme".into()),
                channel: ChannelId::from("C1"),
                channel_label: "#general".into(),
                ts: Ts::from("1749999000.000100"),
                thread_ts: None,
                author_id: None,
                author_name: "Alice".into(),
                excerpt: "Check the release notes".into(),
                created_at: now - 1000,
                kind: MentionKind::DirectMention,
            }],
            unread_channels: Vec::new(),
            active_threads: Vec::new(),
            transcripts: Vec::new(),
        };

        // 2. Populated briefing while loading: clicking Summarize must NOT emit.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.set_briefing(populated.clone(), cx);
                v.set_loading(true, cx);
            });
            let _ = window.draw(cx);
        });
        let btn_pt = vcx
            .debug_bounds("catchup-summarize")
            .expect("catchup-summarize button")
            .center();
        vcx.simulate_click(btn_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            summarize_clicks.get(),
            0,
            "loading state must disable Summarize"
        );

        // 3. Populated briefing with error: clicking Summarize must NOT emit.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| v.set_error("sqlite busy".into(), cx));
            let _ = window.draw(cx);
        });
        let btn_pt = vcx
            .debug_bounds("catchup-summarize")
            .expect("catchup-summarize button")
            .center();
        vcx.simulate_click(btn_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            summarize_clicks.get(),
            0,
            "error state must disable Summarize"
        );

        // 4. Populated briefing (ready): clicking Summarize MUST emit CatchUpEvent::Summarize.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| v.set_briefing(populated, cx));
            let _ = window.draw(cx);
        });
        let btn_pt = vcx
            .debug_bounds("catchup-summarize")
            .expect("catchup-summarize button")
            .center();
        vcx.simulate_click(btn_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            summarize_clicks.get(),
            1,
            "ready non-empty briefing must emit Summarize"
        );
    }
}
