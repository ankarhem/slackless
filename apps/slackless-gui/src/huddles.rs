//! The Huddles page (the sidebar's "Huddles" row): active live huddle cards, quick-start
//! suggestion, filterable recent huddles in Slack's grouped card layout, and empty state.
//!
//! `HuddlesView::new(Arc<Fixtures>, &mut App) -> Entity<HuddlesView>`
//! `HuddlesView::show_local(&mut self, &Fixtures, &mut Context<Self>)` (fixture mode)
//! `HuddlesView::set_huddles(&mut self, Vec<RecentHuddle>, &mut Context<Self>)` (live scan)
//! emits `HuddlesEvent::Open(ChannelId)` / `Join(ChannelId)` / `NewHuddle` / `OpenThread` / `Close`
//! `store_huddles(&Store, &TeamId) -> Vec<RecentHuddle>` runs the live scan off the UI thread.

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _, Window,
    div, px,
};
use slackless_core::domain::huddles::parse_huddle_room;
use slackless_core::store::Store;
use slackless_core::types::time::format_huddle_duration;
use slackless_core::types::{ChannelId, ConversationKind, MessageSubtype, TeamId, Ts, UserId};

use crate::avatars::user_chip;
use crate::fixtures::Fixtures;
use crate::huddle_state;
use crate::messages::list_stamp;

/// Newest stored huddle trails listed on the live Huddles page.
const RECENT_LIMIT: usize = 200;

/// One recent or live huddle: where it ran, who joined, duration, and thread replies.
#[derive(Clone)]
pub struct RecentHuddle {
    pub channel: ChannelId,
    /// When the huddle started (its trail message ts).
    pub ts: Ts,
    pub participants: Vec<UserId>,
    pub live: bool,
    pub duration_secs: Option<u64>,
    pub reply_count: u32,
    /// Local archived transcript call ID & line count when captions were captured.
    pub transcript_call_id: Option<String>,
    pub transcript_lines: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HuddleFilter {
    All,
    Channels,
    Dms,
}

pub enum HuddlesEvent {
    /// Open the huddle's conversation.
    Open(ChannelId),
    /// Join an active huddle or start a huddle in a channel/DM immediately.
    Join(ChannelId),
    /// Start a new huddle from the "+ New Huddle" header action.
    NewHuddle,
    /// Open the huddle's dedicated thread (`F-COLLAB-014`).
    OpenThread(ChannelId, Ts),
    /// Open the huddle's locally archived text-only transcript viewer.
    OpenTranscript(String, ChannelId),
    Close,
}

pub struct HuddlesView {
    fixtures: Arc<Fixtures>,
    huddles: Vec<RecentHuddle>,
    filter: HuddleFilter,
    loading: bool,
}

impl EventEmitter<HuddlesEvent> for HuddlesView {}

impl HuddlesView {
    pub fn new(fixtures: Arc<Fixtures>, cx: &mut App) -> Entity<HuddlesView> {
        cx.new(|_| HuddlesView {
            fixtures,
            huddles: Vec::new(),
            filter: HuddleFilter::All,
            loading: false,
        })
    }

    /// Live refresh: keep the rows, label them from `fixtures`.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        cx.notify();
    }

    /// Workspace switch: drop the outgoing workspace's huddles, reset filter and loading state.
    pub fn clear_for_workspace(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        self.huddles.clear();
        self.filter = HuddleFilter::All;
        self.loading = false;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn test_state(&self) -> (usize, bool) {
        (self.huddles.len(), self.loading)
    }

    /// Live mode open: keep already-loaded rows visible while refreshing from SQLite, showing
    /// a loading state only on the very first empty visit.
    pub fn begin_live_load(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        if self.huddles.is_empty() {
            self.loading = true;
        }
        cx.notify();
    }

    /// Fixture mode: the bundled sample workspace's live huddle.
    pub fn show_local(&mut self, fixtures: &Fixtures, cx: &mut Context<Self>) {
        self.loading = false;
        self.huddles = huddle_state::fixture_huddle(fixtures)
            .map(|huddle| {
                let ts = fixtures
                    .messages
                    .get(&huddle.channel)
                    .and_then(|msgs| msgs.last())
                    .map(|m| m.ts.clone())
                    .unwrap_or_default();
                RecentHuddle {
                    channel: huddle.channel,
                    ts,
                    participants: huddle.participants,
                    live: true,
                    duration_secs: None,
                    reply_count: 0,
                    transcript_call_id: None,
                    transcript_lines: 0,
                }
            })
            .into_iter()
            .collect();
        cx.notify();
    }

    /// Live mode: the store scan's recent huddles.
    pub fn set_huddles(&mut self, huddles: Vec<RecentHuddle>, cx: &mut Context<Self>) {
        self.loading = false;
        self.huddles = huddles;
        cx.notify();
    }

    fn is_dm(&self, channel: &ChannelId) -> bool {
        self.fixtures
            .conversation(channel)
            .is_some_and(|c| matches!(c.kind(), ConversationKind::Im | ConversationKind::Mpim))
    }

    fn conversation_heading(&self, channel: &ChannelId) -> (Option<IconName>, String) {
        let Some(conv) = self.fixtures.conversation(channel) else {
            return (None, channel.to_string());
        };
        let label = self.fixtures.conversation_label(conv);
        match conv.kind() {
            ConversationKind::PrivateChannel => (
                Some(IconName::Lock),
                label.trim_start_matches("# ").to_owned(),
            ),
            ConversationKind::PublicChannel => {
                (None, format!("# {}", label.trim_start_matches("# ")))
            }
            ConversationKind::Im | ConversationKind::Mpim => (None, label),
        }
    }

    /// Frequent recent 1:1 DM huddle partner for Slack's quick-start card ("Start a huddle with …?").
    /// Excludes channels with an already-live huddle, group DMs, self-DMs, and deactivated users.
    fn suggested_peer(&self) -> Option<(ChannelId, UserId, usize)> {
        let live_channels: std::collections::HashSet<&ChannelId> = self
            .huddles
            .iter()
            .filter(|h| h.live)
            .map(|h| &h.channel)
            .collect();
        let mut counts: HashMap<ChannelId, (UserId, usize)> = HashMap::new();
        for h in &self.huddles {
            if h.live || live_channels.contains(&h.channel) {
                continue;
            }
            let Some(conv) = self.fixtures.conversation(&h.channel) else {
                continue;
            };
            if conv.kind() != ConversationKind::Im {
                continue;
            }
            let Some(peer) = conv.user.as_ref() else {
                continue;
            };
            if *peer == self.fixtures.self_user
                || self.fixtures.user(peer).is_some_and(|u| u.deleted)
            {
                continue;
            }
            counts
                .entry(h.channel.clone())
                .and_modify(|(_, n)| *n += 1)
                .or_insert_with(|| (peer.clone(), 1));
        }
        counts
            .into_iter()
            .max_by(|(ch_a, (_, n_a)), (ch_b, (_, n_b))| {
                n_a.cmp(n_b).then_with(|| ch_b.as_str().cmp(ch_a.as_str()))
            })
            .map(|(ch, (peer, freq))| (ch, peer, freq))
    }

    fn render_live_card(
        &self,
        ix: usize,
        huddle: &RecentHuddle,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let dark = theme.mode.is_dark();
        let (bg, border, fg, muted) = (
            theme.background,
            theme.border,
            theme.foreground,
            theme.muted_foreground,
        );
        let banner_bg = crate::theme::huddle_banner_gradient(dark);
        let (lock_icon, title) = self.conversation_heading(&huddle.channel);
        let people_label = match huddle.participants.len() {
            0 => "Live now".to_owned(),
            1 => "1 person".to_owned(),
            n => format!("{n} people"),
        };
        let elapsed = list_stamp(&huddle.ts);
        let join_ch = huddle.channel.clone();
        let open_ch = huddle.channel.clone();

        v_flex()
            .id(("live-huddle-card", ix))
            .w(px(276.))
            .rounded_xl()
            .overflow_hidden()
            .border_1()
            .border_color(border)
            .bg(bg)
            .shadow_xs()
            .child(
                div()
                    .id(("live-huddle-banner", ix))
                    .relative()
                    .w_full()
                    .h(px(78.))
                    .rounded_tl(px(11.))
                    .rounded_tr(px(11.))
                    .overflow_hidden()
                    .bg(banner_bg)
                    .cursor_pointer()
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(HuddlesEvent::Open(open_ch.clone()));
                    }))
                    .when(!elapsed.is_empty(), |el| {
                        el.child(
                            div()
                                .absolute()
                                .left_2()
                                .top_2()
                                .px_2()
                                .py_0p5()
                                .rounded_full()
                                .bg(crate::theme::media_backdrop_bg().opacity(0.75))
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(crate::theme::media_overlay_fg())
                                .child(elapsed),
                        )
                    })
                    .child(
                        h_flex()
                            .size_full()
                            .items_center()
                            .justify_center()
                            .children(huddle.participants.iter().take(4).enumerate().map(
                                |(pix, uid)| {
                                    div()
                                        .when(pix > 0, |el| el.ml(px(-6.)))
                                        .rounded_lg()
                                        .overflow_hidden()
                                        .border_2()
                                        .border_color(bg)
                                        .child(user_chip(&self.fixtures, uid, 36.))
                                },
                            )),
                    ),
            )
            .child(
                v_flex()
                    .p_3()
                    .gap_2p5()
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .when_some(lock_icon, |row, ic| {
                                        row.child(Icon::new(ic).size(px(13.)).text_color(fg))
                                    })
                                    .child(
                                        div()
                                            .truncate()
                                            .text_sm()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(fg)
                                            .child(title),
                                    ),
                            )
                            .child(div().text_xs().text_color(muted).child(people_label)),
                    )
                    .child(
                        Button::new(("live-huddle-join", ix))
                            .primary()
                            .w_full()
                            .with_size(Size::Small)
                            .label("Join Huddle")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(HuddlesEvent::Join(join_ch.clone()));
                            })),
                    ),
            )
    }

    fn render_quick_start_card(
        &self,
        channel: ChannelId,
        peer: UserId,
        count: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (muted_bg, border, fg, muted, hover) = (
            theme.muted,
            theme.border,
            theme.foreground,
            theme.muted_foreground,
            theme.accent,
        );
        let peer_name = self.fixtures.user_name(&peer).to_owned();
        let subtitle = if count == 1 {
            format!("You huddled with {peer_name} recently")
        } else {
            format!("You huddled with {peer_name} {count} times recently")
        };
        v_flex()
            .id("huddle-quick-start-card")
            .w(px(276.))
            .min_h(px(176.))
            .p_4()
            .gap_3()
            .items_center()
            .justify_center()
            .rounded_xl()
            .border_1()
            .border_color(border)
            .bg(muted_bg)
            .hover(move |el| el.bg(hover))
            .cursor_pointer()
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(HuddlesEvent::Join(channel.clone()));
            }))
            .child(
                h_flex()
                    .items_center()
                    .child(
                        div()
                            .rounded_lg()
                            .overflow_hidden()
                            .border_2()
                            .border_color(muted_bg)
                            .child(user_chip(&self.fixtures, &self.fixtures.self_user, 36.)),
                    )
                    .child(
                        div()
                            .ml(px(-6.))
                            .rounded_lg()
                            .overflow_hidden()
                            .border_2()
                            .border_color(muted_bg)
                            .child(user_chip(&self.fixtures, &peer, 36.)),
                    ),
            )
            .child(
                v_flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::BOLD)
                            .text_color(fg)
                            .text_center()
                            .child(format!("Start a huddle with {peer_name}?")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .text_center()
                            .child(subtitle),
                    ),
            )
    }

    fn recent_row(
        &self,
        ix: usize,
        is_last: bool,
        huddle: &RecentHuddle,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (border, muted, muted_bg, fg, link, hover, bg) = (
            theme.border,
            theme.muted_foreground,
            theme.muted,
            theme.foreground,
            theme.link,
            theme.accent,
            theme.background,
        );
        let (lock_icon, title) = self.conversation_heading(&huddle.channel);
        let stamp = list_stamp(&huddle.ts);
        let duration = huddle.duration_secs.map(format_huddle_duration);
        let mut meta_parts: Vec<String> = Vec::new();
        if !stamp.is_empty() {
            meta_parts.push(stamp);
        }
        if let Some(d) = duration {
            meta_parts.push(d);
        }
        let meta = meta_parts.join(" · ");

        let open = huddle.channel.clone();
        let transcript_target = huddle
            .transcript_call_id
            .clone()
            .filter(|_| huddle.transcript_lines > 0)
            .map(|cid| (cid, huddle.channel.clone(), huddle.transcript_lines));
        let thread_target =
            (!huddle.ts.as_str().is_empty()).then(|| (huddle.channel.clone(), huddle.ts.clone()));
        let visible_avatars: Vec<&UserId> = huddle.participants.iter().take(3).collect();
        let overflow = huddle.participants.len().saturating_sub(3);

        h_flex()
            .id(("huddle-row", ix))
            .items_center()
            .gap_3()
            .px_4()
            .py_3()
            .when(!is_last, |row| row.border_b_1().border_color(border))
            .cursor_pointer()
            .hover(move |row| row.bg(hover))
            .child(
                div()
                    .size(px(36.))
                    .flex_none()
                    .rounded_lg()
                    .bg(muted_bg)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(IconName::Headphones)
                            .text_color(fg.opacity(0.8))
                            .size(px(17.)),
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
                            .gap_1()
                            .when_some(lock_icon, |row, ic| {
                                row.child(Icon::new(ic).size(px(13.)).text_color(fg))
                            })
                            .child(
                                div()
                                    .truncate()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(fg)
                                    .child(title),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .text_color(muted)
                            .when(!meta.is_empty(), |row| row.child(meta))
                            .when_some(
                                (huddle.reply_count > 0)
                                    .then(|| thread_target.clone())
                                    .flatten(),
                                |row, (ch, ts)| {
                                    let replies_text = if huddle.reply_count == 1 {
                                        "1 reply".to_owned()
                                    } else {
                                        format!("{} replies", huddle.reply_count)
                                    };
                                    row.child("·").child(
                                        div()
                                            .id(("huddle-row-replies", ix))
                                            .text_color(link)
                                            .font_weight(FontWeight::MEDIUM)
                                            .hover(|el| el.underline())
                                            .child(replies_text)
                                            .on_click(cx.listener(move |_, _, _, cx| {
                                                cx.stop_propagation();
                                                cx.emit(HuddlesEvent::OpenThread(
                                                    ch.clone(),
                                                    ts.clone(),
                                                ));
                                            })),
                                    )
                                },
                            ),
                    ),
            )
            .when(!visible_avatars.is_empty(), |row| {
                row.child(
                    h_flex()
                        .flex_none()
                        .items_center()
                        .children(visible_avatars.into_iter().enumerate().map(|(aix, uid)| {
                            div()
                                .when(aix > 0, |el| el.ml(px(-4.)))
                                .rounded_md()
                                .overflow_hidden()
                                .border_1()
                                .border_color(bg)
                                .child(user_chip(&self.fixtures, uid, 24.))
                        }))
                        .when(overflow > 0, |el| {
                            el.child(
                                div()
                                    .ml(px(-4.))
                                    .size(px(24.))
                                    .rounded_md()
                                    .bg(theme.secondary)
                                    .border_1()
                                    .border_color(bg)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(format!("+{overflow}")),
                            )
                        }),
                )
            })
            .when_some(transcript_target, |row, (call_id, ch, lines)| {
                row.child(
                    Button::new(("huddle-transcript", ix))
                        .outline()
                        .with_size(Size::XSmall)
                        .icon(IconName::Captions)
                        .label(format!("Transcript ({lines})"))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.stop_propagation();
                            cx.emit(HuddlesEvent::OpenTranscript(call_id.clone(), ch.clone()));
                        })),
                )
            })
            .when_some(thread_target, |row, (ch, ts)| {
                row.child(
                    Button::new(("huddle-thread", ix))
                        .ghost()
                        .with_size(Size::XSmall)
                        .icon(IconName::EllipsisVertical)
                        .tooltip("Open huddle thread")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.stop_propagation();
                            cx.emit(HuddlesEvent::OpenThread(ch.clone(), ts.clone()));
                        })),
                )
            })
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(HuddlesEvent::Open(open.clone()))))
    }
}

impl Render for HuddlesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (bg, border, muted, fg, secondary) = (
            theme.background,
            theme.border,
            theme.muted_foreground,
            theme.foreground,
            theme.secondary,
        );
        let live_huddles: Vec<&RecentHuddle> = self.huddles.iter().filter(|h| h.live).collect();
        let recent_huddles: Vec<&RecentHuddle> = self
            .huddles
            .iter()
            .filter(|h| !h.live)
            .filter(|h| match self.filter {
                HuddleFilter::All => true,
                HuddleFilter::Channels => !self.is_dm(&h.channel),
                HuddleFilter::Dms => self.is_dm(&h.channel),
            })
            .collect();
        let suggested = self.suggested_peer();

        let recent_count = recent_huddles.len();
        let recent_rows: Vec<_> = recent_huddles
            .into_iter()
            .enumerate()
            .map(|(ix, huddle)| self.recent_row(ix, ix + 1 == recent_count, huddle, cx))
            .collect();
        let live_cards: Vec<_> = live_huddles
            .into_iter()
            .enumerate()
            .map(|(ix, huddle)| self.render_live_card(ix, huddle, cx))
            .collect();
        let quick_start =
            suggested.map(|(ch, peer, count)| self.render_quick_start_card(ch, peer, count, cx));
        let has_hero = !live_cards.is_empty() || quick_start.is_some();

        let filter_pill =
            |id: &'static str, label: &'static str, kind: HuddleFilter, cx: &mut Context<Self>| {
                let active = self.filter == kind;
                div()
                    .id(id)
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(if active { fg.opacity(0.45) } else { border })
                    .bg(if active { secondary } else { bg })
                    .cursor_pointer()
                    .text_xs()
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(fg)
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.filter = kind;
                        cx.notify();
                    }))
            };
        let filter_all = filter_pill("huddle-filter-all", "All huddles", HuddleFilter::All, cx);
        let filter_channels = filter_pill(
            "huddle-filter-channels",
            "Channels",
            HuddleFilter::Channels,
            cx,
        );
        let filter_dms = filter_pill(
            "huddle-filter-dms",
            "Direct messages",
            HuddleFilter::Dms,
            cx,
        );

        v_flex()
            .size_full()
            .bg(bg)
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .px_6()
                    .h(px(52.))
                    .border_b_1()
                    .border_color(border)
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .text_color(fg)
                            .child("Huddles"),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("huddles-new")
                                    .outline()
                                    .with_size(Size::Small)
                                    .icon(IconName::Plus)
                                    .label("New Huddle")
                                    .on_click(
                                        cx.listener(|_, _, _, cx| cx.emit(HuddlesEvent::NewHuddle)),
                                    ),
                            )
                            .child(
                                Button::new("huddles-close")
                                    .ghost()
                                    .with_size(Size::Small)
                                    .icon(IconName::X)
                                    .tooltip("Close")
                                    .on_click(
                                        cx.listener(|_, _, _, cx| cx.emit(HuddlesEvent::Close)),
                                    ),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .id("huddles-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .items_center()
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(860.))
                            .px_6()
                            .py_5()
                            .gap_5()
                            .when(has_hero, |col| {
                                col.child(
                                    h_flex()
                                        .flex_wrap()
                                        .gap_4()
                                        .children(live_cards)
                                        .children(quick_start),
                                )
                            })
                            .when(!self.huddles.is_empty(), |col| {
                                col.child(
                                    v_flex()
                                        .gap_3()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(fg)
                                                .child("Recent huddles"),
                                        )
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .gap_2()
                                                .child(filter_all)
                                                .child(filter_channels)
                                                .child(filter_dms),
                                        )
                                        .child(if recent_rows.is_empty() {
                                            div()
                                                .p_6()
                                                .rounded_xl()
                                                .border_1()
                                                .border_color(border)
                                                .text_xs()
                                                .text_color(muted)
                                                .child("No matching recent huddles.")
                                                .into_any_element()
                                        } else {
                                            v_flex()
                                                .rounded_xl()
                                                .border_1()
                                                .border_color(border)
                                                .bg(bg)
                                                .overflow_hidden()
                                                .children(recent_rows)
                                                .into_any_element()
                                        }),
                                )
                            })
                            .when(self.huddles.is_empty(), |col| {
                                let loading = self.loading;
                                col.child(
                                    v_flex()
                                        .items_center()
                                        .gap_2()
                                        .py_10()
                                        .text_sm()
                                        .text_color(muted)
                                        .child(
                                            Icon::new(IconName::Headphones)
                                                .text_color(muted)
                                                .size(px(28.)),
                                        )
                                        .child(if loading {
                                            "Loading huddles…"
                                        } else {
                                            "No recent huddles."
                                        })
                                        .when(!loading, |col| {
                                            col.child(div().text_xs().child(
                                                "Start one from a conversation's headphones button.",
                                            ))
                                        }),
                                )
                            }),
                    ),
            )
    }
}

/// Recent huddles from the stored `huddle_thread` trail messages, newest first.
pub fn store_huddles(store: &Store, team: &TeamId) -> Vec<RecentHuddle> {
    let Ok(rows) =
        store.recent_messages_by_subtype(team, &MessageSubtype::HuddleThread, RECENT_LIMIT)
    else {
        return Vec::new();
    };
    let transcript_counts = store
        .huddle_transcript_counts_by_thread(team)
        .unwrap_or_default();
    rows.into_iter()
        .map(|row| {
            let message = row.message;
            let (live, participants, duration_secs) = match parse_huddle_room(&message) {
                Some(room) => (room.live, room.participants, room.duration_secs),
                None => (false, Vec::new(), None),
            };
            let (transcript_call_id, transcript_lines) = transcript_counts
                .get(&(row.channel.clone(), message.ts.clone()))
                .map_or((None, 0), |(cid, count)| (Some(cid.clone()), *count));
            RecentHuddle {
                channel: row.channel,
                ts: message.ts,
                participants,
                live,
                duration_secs,
                reply_count: message.reply_count.unwrap_or(0),
                transcript_call_id,
                transcript_lines,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{HuddlesView, RecentHuddle, store_huddles};
    use serde_json::json;
    use slackless_core::store::Store;
    use slackless_core::types::{
        ChannelId, Conversation, Message, MessageSubtype, TeamId, Ts, UserId,
    };
    use std::sync::Arc;

    #[test]
    fn store_huddles_filters_huddle_threads_computes_live_duration_and_sorts_newest_first() {
        let mut store = Store::open_in_memory().expect("in-memory store");
        let team = TeamId::from("T1");
        let ch1 = ChannelId::from("C1");
        let ch2 = ChannelId::from("C2");
        for id in [&ch1, &ch2] {
            store
                .upsert_conversation(
                    &team,
                    &Conversation {
                        id: id.clone(),
                        name: Some(id.to_string()),
                        is_channel: true,
                        ..Default::default()
                    },
                )
                .unwrap();
        }

        // Normal message (ignored)
        let plain = Message {
            ts: Ts::from("1700000100.000100"),
            text: "not a huddle".into(),
            ..Default::default()
        };
        store.upsert_message(&team, &ch1, &plain).unwrap();

        // Deleted huddle thread (ignored)
        let mut deleted = Message {
            ts: Ts::from("1700000150.000100"),
            subtype: Some(MessageSubtype::HuddleThread),
            ..Default::default()
        };
        deleted.extra.insert(
            "room".into(),
            json!({ "has_ended": false, "participants": ["U1"] }),
        );
        store.upsert_message(&team, &ch1, &deleted).unwrap();
        store
            .record_deletion(&team, &ch1, &Ts::from("1700000150.000100"), None, None)
            .unwrap();

        // Ended huddle with participant_history and duration
        let mut ended = Message {
            ts: Ts::from("1700000200.000100"),
            subtype: Some(MessageSubtype::HuddleThread),
            reply_count: Some(3),
            ..Default::default()
        };
        ended.extra.insert(
            "room".into(),
            json!({
                "has_ended": true,
                "participants": [],
                "participant_history": ["U1", "U2"],
                "date_start": 1000,
                "date_end": 1600
            }),
        );
        store.upsert_message(&team, &ch1, &ended).unwrap();

        // Live huddle (newer) with active participants
        let mut live = Message {
            ts: Ts::from("1700000500.000100"),
            subtype: Some(MessageSubtype::HuddleThread),
            ..Default::default()
        };
        live.extra.insert(
            "room".into(),
            json!({
                "has_ended": false,
                "participants": ["U3"],
                "participant_history": ["U1", "U3"],
                "date_start": 2000,
                "date_end": 2000
            }),
        );
        store.upsert_message(&team, &ch2, &live).unwrap();

        // Abandoned huddle (has_ended: false, but empty participants -> not live)
        let mut abandoned = Message {
            ts: Ts::from("1700000300.000100"),
            subtype: Some(MessageSubtype::HuddleThread),
            ..Default::default()
        };
        abandoned.extra.insert(
            "room".into(),
            json!({
                "has_ended": false,
                "participants": [],
                "participant_history": ["U9"]
            }),
        );
        store.upsert_message(&team, &ch2, &abandoned).unwrap();

        let huddles = store_huddles(&store, &team);
        assert_eq!(huddles.len(), 3);

        // Sorted newest first: 500 -> 300 -> 200
        assert_eq!(huddles[0].channel, ch2);
        assert_eq!(huddles[0].ts.as_str(), "1700000500.000100");
        assert!(huddles[0].live);
        assert_eq!(huddles[0].participants, vec![UserId::from("U3")]);
        assert_eq!(huddles[0].duration_secs, None);

        assert_eq!(huddles[1].ts.as_str(), "1700000300.000100");
        assert!(!huddles[1].live);
        assert_eq!(huddles[1].participants, vec![UserId::from("U9")]);

        assert_eq!(huddles[2].channel, ch1);
        assert_eq!(huddles[2].ts.as_str(), "1700000200.000100");
        assert!(!huddles[2].live);
        assert_eq!(
            huddles[2].participants,
            vec![UserId::from("U1"), UserId::from("U2")]
        );
        assert_eq!(huddles[2].duration_secs, Some(600));
        assert_eq!(huddles[2].reply_count, 3);
    }

    #[gpui_kit::gpui::test]
    fn huddles_suggested_peer_excludes_self_deleted_mpim_and_live_dms(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let mut fx = crate::fixtures::load();
        let me = fx.self_user.clone();
        let u_alice = UserId::from("U_HUD_ALICE");
        let u_gone = UserId::from("U_HUD_GONE");
        let u_live = UserId::from("U_HUD_LIVE");
        fx.users_mut().extend([
            slackless_core::types::User {
                id: u_alice.clone(),
                name: "alice".into(),
                ..Default::default()
            },
            slackless_core::types::User {
                id: u_gone.clone(),
                name: "gone".into(),
                deleted: true,
                ..Default::default()
            },
            slackless_core::types::User {
                id: u_live.clone(),
                name: "live".into(),
                ..Default::default()
            },
        ]);
        let d_self = ChannelId::from("D_SELF");
        let d_gone = ChannelId::from("D_GONE");
        let d_mpim = ChannelId::from("G_MPIM");
        let d_live = ChannelId::from("D_LIVE");
        let d_ok = ChannelId::from("D_ALICE");
        fx.dms.extend([
            slackless_core::types::Conversation {
                id: d_self.clone(),
                is_im: true,
                user: Some(me.clone()),
                ..Default::default()
            },
            slackless_core::types::Conversation {
                id: d_gone.clone(),
                is_im: true,
                user: Some(u_gone),
                ..Default::default()
            },
            slackless_core::types::Conversation {
                id: d_mpim.clone(),
                is_mpim: true,
                ..Default::default()
            },
            slackless_core::types::Conversation {
                id: d_live.clone(),
                is_im: true,
                user: Some(u_live),
                ..Default::default()
            },
            slackless_core::types::Conversation {
                id: d_ok.clone(),
                is_im: true,
                user: Some(u_alice.clone()),
                ..Default::default()
            },
        ]);

        let view = cx.update(|cx| HuddlesView::new(Arc::new(fx), cx));
        let mk = |ch: &ChannelId, ts: &str, live: bool| RecentHuddle {
            channel: ch.clone(),
            ts: Ts::from(ts),
            participants: vec![me.clone()],
            live,
            duration_secs: (!live).then_some(300),
            reply_count: 0,
            transcript_call_id: None,
            transcript_lines: 0,
        };
        view.update(cx, |v, cx| {
            v.set_huddles(
                vec![
                    mk(&d_self, "1700.1", false),
                    mk(&d_self, "1700.2", false),
                    mk(&d_gone, "1700.3", false),
                    mk(&d_gone, "1700.4", false),
                    mk(&d_mpim, "1700.5", false),
                    mk(&d_mpim, "1700.6", false),
                    mk(&d_live, "1700.7", true),
                    mk(&d_live, "1700.8", false),
                    mk(&d_live, "1700.9", false),
                    mk(&d_ok, "1700.10", false),
                ],
                cx,
            );
            assert_eq!(v.suggested_peer(), Some((d_ok.clone(), u_alice.clone(), 1)));
        });
    }

    #[gpui_kit::gpui::test]
    fn huddles_view_renders_live_recent_transcript_and_quick_start_states(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::HuddleFilter;
        use std::cell::RefCell;
        use std::rc::Rc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let ch = fx.channels[0].id.clone();
        let me = fx.self_user.clone();
        let dm = fx
            .dms
            .iter()
            .find(|c| c.user.as_ref().is_some_and(|u| *u != me))
            .or_else(|| fx.dms.first())
            .map(|c| c.id.clone())
            .unwrap_or_else(|| ch.clone());
        let six_users: Vec<UserId> = fx
            .people()
            .take(6)
            .map(|u| u.id.clone())
            .chain((0..6).map(|i| UserId::from(format!("U_OVF_{i}"))))
            .take(6)
            .collect();

        let slot: Rc<RefCell<Option<gpui_kit::Entity<HuddlesView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let fx_in = fx.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let view = HuddlesView::new(fx_in, cx);
            *slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("mounted HuddlesView");

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| v.begin_live_load(fx.clone(), cx));
            let _ = window.draw(cx);
            assert!(view.read(cx).loading);

            view.update(cx, |v, cx| {
                v.set_huddles(
                    vec![
                        RecentHuddle {
                            channel: ch.clone(),
                            ts: Ts::from("1700000200.000100"),
                            participants: six_users.clone(),
                            live: true,
                            duration_secs: None,
                            reply_count: 3,
                            transcript_call_id: Some("R0LIVE".into()),
                            transcript_lines: 12,
                        },
                        RecentHuddle {
                            channel: dm.clone(),
                            ts: Ts::from("1700000100.000100"),
                            participants: six_users,
                            live: false,
                            duration_secs: Some(640),
                            reply_count: 2,
                            transcript_call_id: Some("R0REC".into()),
                            transcript_lines: 8,
                        },
                    ],
                    cx,
                );
            });
            for filter in [HuddleFilter::All, HuddleFilter::Channels, HuddleFilter::Dms] {
                view.update(cx, |v, cx| {
                    v.filter = filter;
                    cx.notify();
                });
                let _ = window.draw(cx);
            }
            assert!(!view.read(cx).loading);
            assert_eq!(view.read(cx).huddles.len(), 2);
            assert!(view.read(cx).suggested_peer().is_some());

            view.update(cx, |v, cx| v.set_huddles(Vec::new(), cx));
            let _ = window.draw(cx);
            assert!(view.read(cx).huddles.is_empty());
        });
    }

    #[gpui_kit::gpui::test]
    fn huddles_clear_for_workspace_drops_rows_resets_filter_and_loading_and_swaps_fixtures(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::HuddleFilter;

        let fx_a = Arc::new(crate::fixtures::load());
        let fx_b = Arc::new(crate::fixtures::workspace(1));
        let ch_a = fx_a.channels[0].id.clone();
        let me_a = fx_a.self_user.clone();

        let view = cx.update(|cx| HuddlesView::new(fx_a.clone(), cx));
        view.update(cx, |v, cx| {
            v.set_huddles(
                vec![RecentHuddle {
                    channel: ch_a.clone(),
                    ts: Ts::from("1700000100.000100"),
                    participants: vec![me_a],
                    live: true,
                    duration_secs: None,
                    reply_count: 1,
                    transcript_call_id: None,
                    transcript_lines: 0,
                }],
                cx,
            );
            v.filter = HuddleFilter::Dms;
            v.loading = true;

            v.clear_for_workspace(fx_b.clone(), cx);

            assert!(
                v.huddles.is_empty(),
                "outgoing workspace huddles must be cleared"
            );
            assert_eq!(v.filter, HuddleFilter::All, "filter must reset to All");
            assert!(!v.loading, "loading flag must reset to false");
            assert!(
                Arc::ptr_eq(&v.fixtures, &fx_b),
                "fixtures must point at the incoming workspace"
            );
            assert!(v.suggested_peer().is_none());
        });
    }
}
