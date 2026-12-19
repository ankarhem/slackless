//! Local / BYO-key AI Summary dialog (`SummaryDialogView`) and `App` entry points for
//! summarizing threads, channels, Catch-Up briefings, and video/audio transcripts.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};

use gpui_kit::gpui::WeakEntity;
use slackless_core::summarize::{AiProvider, SummaryMessage, SummaryResult, SummaryTarget};
use slackless_core::types::{FileId, TranscriptCue};

use super::*;

/// Disjoint selection document order for selectable summary text inside the dialog.
const SUMMARY_DIALOG_ORDER: u64 = (1u64 << 62) + 1_000_000;

/// Monotonic counter guarding async summary completions against stale writes.
static SUMMARY_GEN: AtomicU64 = AtomicU64::new(1);

/// Current UI state of [`SummaryDialogView`].
#[derive(Clone, Debug)]
pub(in crate::app) enum SummaryDialogState {
    /// AI summaries are disabled or missing endpoint/model configuration.
    NotConfigured {
        target_title: String,
        reason: String,
    },
    /// Summary request is in flight off the UI thread.
    Loading {
        target_title: String,
        provider: AiProvider,
        model: String,
        source_items: usize,
    },
    /// Summary completed successfully.
    Ready(SummaryResult),
    /// Summary failed (network, HTTP, auth, or empty input).
    Error {
        target_title: String,
        provider: AiProvider,
        model: String,
        message: String,
    },
}

/// Reactive GPUI dialog card presenting an AI summary with selectable text, Copy button,
/// provider/model pill, inline close button, and a "Configure in Preferences" CTA when
/// unconfigured or errored.
pub(in crate::app) struct SummaryDialogView {
    app: WeakEntity<App>,
    request: SummaryRequest,
    state: SummaryDialogState,
    generation: u64,
    from_cache: bool,
    copied: bool,
}

impl SummaryDialogView {
    pub(in crate::app) fn new(
        app: WeakEntity<App>,
        request: SummaryRequest,
        state: SummaryDialogState,
        generation: u64,
        cx: &mut gpui::App,
    ) -> Entity<Self> {
        Self::new_with_cached(app, request, state, generation, false, cx)
    }

    pub(in crate::app) fn new_with_cached(
        app: WeakEntity<App>,
        request: SummaryRequest,
        state: SummaryDialogState,
        generation: u64,
        from_cache: bool,
        cx: &mut gpui::App,
    ) -> Entity<Self> {
        cx.new(|_| Self {
            app,
            request,
            state,
            generation,
            from_cache,
            copied: false,
        })
    }

    pub(in crate::app) fn apply_result(
        &mut self,
        generation: u64,
        result: Result<SummaryResult, String>,
        provider: AiProvider,
        model: String,
        cx: &mut Context<Self>,
    ) {
        if self.generation != generation {
            return;
        }
        self.copied = false;
        self.from_cache = false;
        self.state = match result {
            Ok(res) => SummaryDialogState::Ready(res),
            Err(message) => SummaryDialogState::Error {
                target_title: self.request.display_title(),
                provider,
                model,
                message,
            },
        };
        cx.notify();
    }

    #[cfg(test)]
    pub(in crate::app) fn state(&self) -> &SummaryDialogState {
        &self.state
    }

    #[cfg(test)]
    pub(in crate::app) fn is_from_cache(&self) -> bool {
        self.from_cache
    }
}

/// Format integer counts with comma thousands separators (`1734` -> `"1,734"`).
fn format_thousands(n: u32) -> String {
    let digits = n.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Human-friendly metadata line shown beneath a completed AI summary.
fn format_summary_meta(res: &SummaryResult, from_cache: bool) -> String {
    let mut parts = Vec::with_capacity(5);
    if from_cache {
        parts.push("Last generated".to_owned());
    }
    parts.push(if res.source_items == 1 {
        "1 item".to_owned()
    } else {
        format!("{} items", res.source_items)
    });
    if let Some(tokens) = res.total_tokens {
        parts.push(format!("{} tokens", format_thousands(tokens)));
    }
    if res.elapsed_ms >= 1_000 {
        parts.push(format!("{:.1} s", res.elapsed_ms as f64 / 1_000.0));
    } else {
        parts.push(format!("{} ms", res.elapsed_ms));
    }
    if res.truncated {
        parts.push("input truncated to fit budget".to_owned());
    }
    parts.join(" \u{b7} ")
}

/// Render summary text as cleanly spaced, selectable paragraphs so multi-line markdown summaries
/// read comfortably while keeping drag-select and `Cmd+C` working across every block.
fn render_summary_body(summary: &str, fg: gpui::Hsla, cx: &gpui::App) -> AnyElement {
    let blocks: Vec<String> = summary
        .replace("\r\n", "\n")
        .split("\n\n")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if blocks.is_empty() {
        return crate::messages::selectable_text(
            "summary-dialog-text",
            0,
            summary.to_owned(),
            Some(fg),
            SUMMARY_DIALOG_ORDER,
            cx,
        );
    }
    v_flex()
        .w_full()
        .min_w_0()
        .gap_2p5()
        .children(blocks.into_iter().enumerate().map(|(ix, block)| {
            div()
                .w_full()
                .min_w_0()
                .child(crate::messages::selectable_text(
                    "summary-dialog-text",
                    ix,
                    block,
                    Some(fg),
                    SUMMARY_DIALOG_ORDER + ix as u64,
                    cx,
                ))
        }))
        .into_any_element()
}

impl SummaryDialogView {
    #[inline(never)]
    fn render_header(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (fg, muted, border, secondary, primary) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.secondary,
            theme.primary,
        );

        let (title, pill): (String, Option<String>) = match &self.state {
            SummaryDialogState::NotConfigured { target_title, .. } => (target_title.clone(), None),
            SummaryDialogState::Loading {
                target_title,
                provider,
                model,
                ..
            } => (
                target_title.clone(),
                Some(format!("{} · {model}", provider.short_label())),
            ),
            SummaryDialogState::Ready(res) => (
                res.title.clone(),
                Some(format!("{} · {}", res.provider.short_label(), res.model)),
            ),
            SummaryDialogState::Error {
                target_title,
                provider,
                model,
                ..
            } => (
                target_title.clone(),
                Some(format!("{} · {model}", provider.short_label())),
            ),
        };

        h_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .justify_between()
            .gap_3()
            .pb_3()
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2p5()
                    .child(
                        div()
                            .size(px(30.))
                            .flex_none()
                            .rounded_md()
                            .bg(primary.opacity(0.14))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(IconName::Sparkles)
                                    .size(px(15.))
                                    .text_color(primary),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(fg)
                                    .truncate()
                                    .child(format!("Summary · {title}")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child("Local / BYO-key AI summary"),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .gap_1p5()
                    .when_some(pill, |row, pill_text| {
                        row.child(
                            div()
                                .id("summary-provider-pill")
                                .flex_none()
                                .max_w(px(210.))
                                .truncate()
                                .px_2p5()
                                .py(px(3.))
                                .rounded_full()
                                .border_1()
                                .border_color(border)
                                .bg(secondary.opacity(0.55))
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(fg)
                                .child(pill_text),
                        )
                    })
                    .child(
                        Button::new("summary-header-close")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::X)
                            .tooltip("Close (Esc)")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
            .into_any_element()
    }

    #[inline(never)]
    fn render_not_configured(&self, reason: &str, cx: &Context<Self>) -> (AnyElement, AnyElement) {
        let theme = cx.theme();
        let (fg, muted, border, secondary) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.secondary,
        );
        let app_prefs = self.app.clone();
        let body = v_flex()
            .gap_2p5()
            .py_3()
            .px_3p5()
            .rounded_md()
            .border_1()
            .border_color(border)
            .bg(secondary.opacity(0.35))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child("AI summaries are not configured yet"),
            )
            .child(div().text_sm().text_color(muted).child(reason.to_owned()))
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("Point Slackless at local Ollama (http://localhost:11434/v1), LM Studio, OpenAI, or any OpenAI-compatible server in Preferences -> Advanced."),
            )
            .into_any_element();

        let footer = h_flex()
            .items_center()
            .justify_end()
            .gap_2()
            .pt_2()
            .child(
                Button::new("summary-close-unconfigured")
                    .ghost()
                    .with_size(Size::Small)
                    .label("Close")
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            )
            .child(
                Button::new("summary-open-prefs")
                    .debug_selector(|| "summary-open-prefs".to_owned())
                    .primary()
                    .with_size(Size::Small)
                    .icon(IconName::SlidersHorizontal)
                    .label("Configure in Preferences")
                    .on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        let _ = app_prefs.update(cx, |app, cx| {
                            app.open_preferences(Some(Section::Advanced), window, cx);
                        });
                    }),
            )
            .into_any_element();
        (body, footer)
    }

    #[inline(never)]
    fn render_loading(
        provider: AiProvider,
        model: &str,
        source_items: usize,
        cx: &Context<Self>,
    ) -> (AnyElement, AnyElement) {
        let theme = cx.theme();
        let (fg, muted, primary) = (theme.foreground, theme.muted_foreground, theme.primary);
        let item_note = if source_items > 0 {
            format!(
                "Summarizing {source_items} item(s) with {} ({model})\u{2026}",
                provider.short_label()
            )
        } else {
            format!(
                "Generating summary with {} ({model})\u{2026}",
                provider.short_label()
            )
        };
        let body =
            v_flex()
                .items_center()
                .justify_center()
                .gap_2()
                .py_8()
                .px_4()
                .child(
                    Icon::new(IconName::Sparkles)
                        .size(px(22.))
                        .text_color(primary),
                )
                .child(div().text_sm().text_color(fg).child(item_note))
                .child(div().text_xs().text_color(muted).child(
                    "Running off the UI thread — you can keep browsing or close this dialog.",
                ))
                .into_any_element();

        let footer = h_flex()
            .items_center()
            .justify_end()
            .gap_2()
            .pt_2()
            .child(
                Button::new("summary-cancel-loading")
                    .outline()
                    .with_size(Size::Small)
                    .label("Close")
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            )
            .into_any_element();
        (body, footer)
    }

    #[inline(never)]
    fn render_ready(
        &self,
        res: &SummaryResult,
        cx: &mut Context<Self>,
    ) -> (AnyElement, AnyElement) {
        let theme = cx.theme();
        let (fg, muted, border, secondary) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.secondary,
        );
        let app_prefs = self.app.clone();
        let app_retry = self.app.clone();
        let retry_request = self.request.clone();
        let copy_text = res.summary.clone();
        let copied = self.copied;
        let meta_line = format_summary_meta(res, self.from_cache);

        let body = v_flex()
            .gap_2()
            .child(
                div()
                    .id("summary-body-scroll")
                    .w_full()
                    .max_h(px(440.))
                    .overflow_y_scroll()
                    .px_4()
                    .py_3p5()
                    .rounded_lg()
                    .border_1()
                    .border_color(border)
                    .bg(secondary.opacity(0.24))
                    .text_sm()
                    .line_height(px(22.))
                    .text_color(fg)
                    .child(render_summary_body(&res.summary, fg, cx)),
            )
            .child(div().text_xs().text_color(muted).child(meta_line))
            .into_any_element();

        let footer = h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_2()
            .pt_2()
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Button::new("summary-copy")
                            .debug_selector(|| "summary-copy".to_owned())
                            .outline()
                            .with_size(Size::Small)
                            .icon(if copied {
                                IconName::Check
                            } else {
                                IconName::Copy
                            })
                            .label(if copied { "Copied" } else { "Copy" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                                this.copied = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("summary-regenerate")
                            .debug_selector(|| "summary-regenerate".to_owned())
                            .ghost()
                            .with_size(Size::Small)
                            .icon(IconName::RefreshCw)
                            .label("Regenerate")
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                let _ = app_retry.update(cx, |app, cx| {
                                    app.run_summary_request_with_options(
                                        retry_request.clone(),
                                        true,
                                        window,
                                        cx,
                                    );
                                });
                            }),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Button::new("summary-prefs-link")
                            .ghost()
                            .with_size(Size::Small)
                            .label("Preferences")
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                let _ = app_prefs.update(cx, |app, cx| {
                                    app.open_preferences(Some(Section::Advanced), window, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new("summary-close-ready")
                            .primary()
                            .with_size(Size::Small)
                            .label("Done")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
            .into_any_element();
        (body, footer)
    }

    #[inline(never)]
    fn render_error(&self, message: &str, cx: &Context<Self>) -> (AnyElement, AnyElement) {
        let theme = cx.theme();
        let (fg, danger) = (theme.foreground, theme.danger);
        let app_prefs = self.app.clone();
        let app_retry = self.app.clone();
        let retry_request = self.request.clone();
        let body = v_flex()
            .gap_2()
            .py_3()
            .px_3p5()
            .rounded_md()
            .border_1()
            .border_color(danger.opacity(0.45))
            .bg(danger.opacity(0.08))
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(15.))
                            .text_color(danger),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(danger)
                            .child("Could not generate summary"),
                    ),
            )
            .child(
                div()
                    .id("summary-error-scroll")
                    .w_full()
                    .max_h(px(220.))
                    .overflow_y_scroll()
                    .text_sm()
                    .text_color(fg)
                    .child(message.to_owned()),
            )
            .into_any_element();

        let footer = h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_2()
            .pt_2()
            .child(
                Button::new("summary-error-prefs")
                    .outline()
                    .with_size(Size::Small)
                    .icon(IconName::SlidersHorizontal)
                    .label("Configure in Preferences")
                    .on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        let _ = app_prefs.update(cx, |app, cx| {
                            app.open_preferences(Some(Section::Advanced), window, cx);
                        });
                    }),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Button::new("summary-error-retry")
                            .debug_selector(|| "summary-error-retry".to_owned())
                            .primary()
                            .with_size(Size::Small)
                            .icon(IconName::RefreshCw)
                            .label("Retry")
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                let _ = app_retry.update(cx, |app, cx| {
                                    app.run_summary_request_with_options(
                                        retry_request.clone(),
                                        true,
                                        window,
                                        cx,
                                    );
                                });
                            }),
                    )
                    .child(
                        Button::new("summary-error-close")
                            .ghost()
                            .with_size(Size::Small)
                            .label("Close")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
            .into_any_element();
        (body, footer)
    }
}

impl Render for SummaryDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx);
        let (body, footer) = match &self.state {
            SummaryDialogState::NotConfigured { reason, .. } => {
                self.render_not_configured(reason, cx)
            }
            SummaryDialogState::Loading {
                provider,
                model,
                source_items,
                ..
            } => Self::render_loading(*provider, model, *source_items, cx),
            SummaryDialogState::Ready(res) => self.render_ready(res, cx),
            SummaryDialogState::Error { message, .. } => self.render_error(message, cx),
        };

        v_flex()
            .w_full()
            .min_w_0()
            .gap_3()
            .child(header)
            .child(body)
            .child(footer)
    }
}

fn fixture_message_to_summary(
    fixtures: &Fixtures,
    msg: &Message,
    is_thread_root: bool,
) -> Option<SummaryMessage> {
    let text = slackless_core::domain::mrkdwn::mrkdwn_to_plain(&msg.text)
        .trim()
        .to_owned();
    if text.is_empty() {
        return None;
    }
    let author = msg
        .user
        .as_ref()
        .map(|u| fixtures.user_name(u).to_owned())
        .or_else(|| {
            msg.username
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            msg.bot_profile
                .as_ref()
                .map(|bp| bp.name.clone())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "Unknown".to_owned());
    Some(SummaryMessage {
        author,
        timestamp: msg.ts.secs().map(|secs| crate::messages::clock(secs, None)),
        text,
        is_thread_root,
    })
}

fn hash_catchup_window<H: Hasher>(window: slackless_core::CatchUpWindow, state: &mut H) {
    match window {
        slackless_core::CatchUpWindow::SinceLastVisit => 0u8.hash(state),
        slackless_core::CatchUpWindow::Last24h => 1u8.hash(state),
        slackless_core::CatchUpWindow::Last7d => 2u8.hash(state),
        slackless_core::CatchUpWindow::Custom { since_secs } => {
            3u8.hash(state);
            since_secs.hash(state);
        }
    }
}

fn catchup_briefing_fingerprint(
    briefing: &slackless_core::CatchUpBriefing,
    all_workspaces: bool,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    hash_catchup_window(briefing.window, &mut hasher);
    all_workspaces.hash(&mut hasher);
    briefing.cutoff_secs.hash(&mut hasher);

    briefing.workspaces.len().hash(&mut hasher);
    for ws in &briefing.workspaces {
        ws.team_id.as_str().hash(&mut hasher);
        ws.name.hash(&mut hasher);
        ws.cutoff_secs.hash(&mut hasher);
    }

    briefing.mentions.len().hash(&mut hasher);
    for m in &briefing.mentions {
        m.workspace.as_str().hash(&mut hasher);
        m.channel.as_str().hash(&mut hasher);
        m.ts.as_str().hash(&mut hasher);
        m.thread_ts.as_ref().map(|t| t.as_str()).hash(&mut hasher);
        m.author_name.hash(&mut hasher);
        m.excerpt.hash(&mut hasher);
        m.created_at.hash(&mut hasher);
        m.kind.label().hash(&mut hasher);
    }

    briefing.unread_channels.len().hash(&mut hasher);
    for u in &briefing.unread_channels {
        u.workspace.as_str().hash(&mut hasher);
        u.channel.as_str().hash(&mut hasher);
        u.is_dm.hash(&mut hasher);
        u.message_count.hash(&mut hasher);
        u.mention_count.hash(&mut hasher);
        u.latest_ts.as_str().hash(&mut hasher);
        u.latest_at.hash(&mut hasher);
        u.excerpts.len().hash(&mut hasher);
        for ex in &u.excerpts {
            ex.ts.as_str().hash(&mut hasher);
            ex.author_name.hash(&mut hasher);
            ex.text.hash(&mut hasher);
            ex.created_at.hash(&mut hasher);
        }
    }

    briefing.active_threads.len().hash(&mut hasher);
    for t in &briefing.active_threads {
        t.workspace.as_str().hash(&mut hasher);
        t.channel.as_str().hash(&mut hasher);
        t.thread_ts.as_str().hash(&mut hasher);
        t.root_author.hash(&mut hasher);
        t.root_excerpt.hash(&mut hasher);
        t.new_reply_count.hash(&mut hasher);
        t.total_reply_count.hash(&mut hasher);
        t.latest_reply_ts.as_str().hash(&mut hasher);
        t.latest_reply_author.hash(&mut hasher);
        t.latest_reply_excerpt.hash(&mut hasher);
        t.latest_reply_at.hash(&mut hasher);
    }

    briefing.transcripts.len().hash(&mut hasher);
    for tr in &briefing.transcripts {
        tr.workspace.as_str().hash(&mut hasher);
        tr.kind.label().hash(&mut hasher);
        tr.channel.as_ref().map(|c| c.as_str()).hash(&mut hasher);
        tr.message_ts.as_ref().map(|t| t.as_str()).hash(&mut hasher);
        tr.file_id.as_ref().map(|f| f.as_str()).hash(&mut hasher);
        tr.call_id.hash(&mut hasher);
        tr.title.hash(&mut hasher);
        tr.source.hash(&mut hasher);
        tr.excerpt.hash(&mut hasher);
        tr.updated_at.hash(&mut hasher);
    }

    hasher.finish()
}

/// Stable per-workspace cache key for the most recently generated AI summary of a target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum SummaryCacheKey {
    Channel(ChannelId),
    Thread(ChannelId, Ts),
    CatchUp(slackless_core::CatchUpWindow, bool, u64),
    Transcript(String),
}

impl Hash for SummaryCacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            Self::Channel(ch) => ch.hash(state),
            Self::Thread(ch, ts) => {
                ch.hash(state);
                ts.hash(state);
            }
            Self::CatchUp(window, all_workspaces, briefing_fingerprint) => {
                hash_catchup_window(*window, state);
                all_workspaces.hash(state);
                briefing_fingerprint.hash(state);
            }
            Self::Transcript(id) => id.hash(state),
        }
    }
}

/// Specification of what to summarize: either an already-materialized [`SummaryTarget`] or a
/// lazy live SQLite store loader run off the UI thread so channel/thread reads never block frames.
#[derive(Clone)]
pub(in crate::app) enum SummaryRequest {
    Direct(SummaryTarget),
    CatchUp {
        briefing: slackless_core::CatchUpBriefing,
        all_workspaces: bool,
    },
    LiveChannel {
        store: SharedStore,
        workspace: slackless_core::types::TeamId,
        channel: ChannelId,
        channel_label: String,
    },
    LiveThread {
        store: SharedStore,
        workspace: slackless_core::types::TeamId,
        channel: ChannelId,
        thread_ts: Ts,
        channel_label: String,
    },
}

impl SummaryRequest {
    pub(in crate::app) fn cache_key(&self) -> SummaryCacheKey {
        match self {
            Self::LiveChannel { channel, .. } => SummaryCacheKey::Channel(channel.clone()),
            Self::LiveThread {
                channel, thread_ts, ..
            } => SummaryCacheKey::Thread(channel.clone(), thread_ts.clone()),
            Self::CatchUp {
                briefing,
                all_workspaces,
            } => SummaryCacheKey::CatchUp(
                briefing.window,
                *all_workspaces,
                catchup_briefing_fingerprint(briefing, *all_workspaces),
            ),
            Self::Direct(SummaryTarget::Channel { channel_label, .. }) => {
                SummaryCacheKey::Channel(ChannelId::from(channel_label.as_str()))
            }
            Self::Direct(SummaryTarget::Thread {
                channel_label,
                thread_ts,
                ..
            }) => SummaryCacheKey::Thread(
                ChannelId::from(channel_label.as_str()),
                Ts::from(thread_ts.as_deref().unwrap_or("")),
            ),
            Self::Direct(SummaryTarget::CatchUp { briefing }) => {
                let all_workspaces = briefing.workspaces.len() > 1;
                SummaryCacheKey::CatchUp(
                    briefing.window,
                    all_workspaces,
                    catchup_briefing_fingerprint(briefing, all_workspaces),
                )
            }
            Self::Direct(SummaryTarget::Transcript { file_id, title, .. }) => {
                SummaryCacheKey::Transcript(file_id.clone().unwrap_or_else(|| title.clone()))
            }
        }
    }

    fn display_title(&self) -> String {
        match self {
            Self::Direct(target) => target.display_title(),
            Self::CatchUp { briefing, .. } => format!("Catch-Up ({})", briefing.window.label()),
            Self::LiveChannel { channel_label, .. } => channel_label.clone(),
            Self::LiveThread { channel_label, .. } => format!("Thread in {channel_label}"),
        }
    }

    fn known_item_count(&self) -> usize {
        match self {
            Self::Direct(SummaryTarget::Thread { messages, .. })
            | Self::Direct(SummaryTarget::Channel { messages, .. }) => messages.len(),
            Self::Direct(SummaryTarget::CatchUp { briefing }) | Self::CatchUp { briefing, .. } => {
                briefing.total_items()
            }
            Self::Direct(SummaryTarget::Transcript { cues, text, .. }) => {
                if !cues.is_empty() {
                    cues.len()
                } else if !text.trim().is_empty() {
                    1
                } else {
                    0
                }
            }
            Self::LiveChannel { .. } | Self::LiveThread { .. } => 0,
        }
    }

    fn resolve(self) -> Result<SummaryTarget, String> {
        match self {
            Self::Direct(target) => Ok(target),
            Self::CatchUp { briefing, .. } => Ok(SummaryTarget::CatchUp { briefing }),
            Self::LiveChannel {
                store,
                workspace,
                channel,
                ..
            } => {
                let guard = store
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                slackless_core::summarize::load_channel_target(
                    &guard,
                    &workspace,
                    &channel,
                    slackless_core::summarize::DEFAULT_SUMMARY_MESSAGE_LIMIT,
                )
                .map_err(|e| e.to_string())
            }
            Self::LiveThread {
                store,
                workspace,
                channel,
                thread_ts,
                ..
            } => {
                let guard = store
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                slackless_core::summarize::load_thread_target(
                    &guard, &workspace, &channel, &thread_ts,
                )
                .map_err(|e| e.to_string())
            }
        }
    }
}

impl App {
    /// Summarize recent messages in the currently open conversation.
    pub(in crate::app) fn open_summary_for_channel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let channel = self.channel.clone();
        let conv = self.fixtures.conversation(&channel);
        let channel_label = conv
            .map(|c| self.fixtures.conversation_label(c))
            .unwrap_or_else(|| channel.as_str().to_owned());

        if let Some(store) = self
            .bridge
            .read_store_clone()
            .or_else(|| self.bridge.store().cloned())
            && let Some(workspace) = self.bridge.team_id().cloned()
        {
            self.run_summary_request(
                SummaryRequest::LiveChannel {
                    store,
                    workspace,
                    channel,
                    channel_label,
                },
                window,
                cx,
            );
            return;
        }

        let topic = conv
            .and_then(|c| c.topic.as_ref())
            .map(|t| t.value.trim().to_owned())
            .filter(|s| !s.is_empty());
        let messages: Vec<SummaryMessage> = self
            .fixtures
            .messages
            .get(&channel)
            .map(|list| {
                list.iter()
                    .rev()
                    .take(slackless_core::summarize::DEFAULT_SUMMARY_MESSAGE_LIMIT)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .filter_map(|m| fixture_message_to_summary(&self.fixtures, m, false))
                    .collect()
            })
            .unwrap_or_default();

        self.run_summary_request(
            SummaryRequest::Direct(SummaryTarget::Channel {
                channel_label,
                topic,
                messages,
            }),
            window,
            cx,
        );
    }

    /// Summarize an open thread (root + replies).
    pub(in crate::app) fn open_summary_for_thread(
        &mut self,
        channel: ChannelId,
        thread_ts: Ts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let channel_label = self
            .fixtures
            .conversation(&channel)
            .map(|c| self.fixtures.conversation_label(c))
            .unwrap_or_else(|| channel.as_str().to_owned());

        if let Some(store) = self
            .bridge
            .read_store_clone()
            .or_else(|| self.bridge.store().cloned())
            && let Some(workspace) = self.bridge.team_id().cloned()
        {
            self.run_summary_request(
                SummaryRequest::LiveThread {
                    store,
                    workspace,
                    channel,
                    thread_ts,
                    channel_label,
                },
                window,
                cx,
            );
            return;
        }

        let mut combined = Vec::new();
        if let Some(root) = self
            .fixtures
            .messages
            .get(&channel)
            .and_then(|list| list.iter().find(|m| m.ts == thread_ts))
        {
            combined.push(root.clone());
        }
        if let Some(replies) = self
            .fixtures
            .threads
            .get(&(channel.clone(), thread_ts.clone()))
        {
            for r in replies {
                if r.ts != thread_ts {
                    combined.push(r.clone());
                }
            }
        }
        let messages: Vec<SummaryMessage> = combined
            .iter()
            .filter_map(|m| fixture_message_to_summary(&self.fixtures, m, m.ts == thread_ts))
            .collect();

        self.run_summary_request(
            SummaryRequest::Direct(SummaryTarget::Thread {
                channel_label,
                thread_ts: Some(thread_ts.as_str().to_owned()),
                messages,
            }),
            window,
            cx,
        );
    }

    /// Summarize the currently loaded local Catch-Up briefing.
    pub(in crate::app) fn open_summary_for_catchup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (briefing, all_workspaces) = {
            let view = self.catchup.read(cx);
            (view.current_briefing(), view.all_workspaces())
        };
        self.run_summary_request(
            SummaryRequest::CatchUp {
                briefing,
                all_workspaces,
            },
            window,
            cx,
        );
    }

    /// Summarize a video/audio transcript (with timestamped highlights when cues exist).
    pub(in crate::app) fn open_summary_for_transcript(
        &mut self,
        file_id: FileId,
        title: String,
        text: String,
        cues: Vec<TranscriptCue>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_summary_request(
            SummaryRequest::Direct(SummaryTarget::Transcript {
                title,
                file_id: Some(file_id.as_str().to_owned()),
                text,
                cues,
            }),
            window,
            cx,
        );
    }

    /// Store a completed AI summary into `ws_slot`'s cache (whether active or parked).
    fn store_cached_summary(
        &mut self,
        ws_slot: usize,
        key: SummaryCacheKey,
        result: SummaryResult,
    ) {
        if ws_slot == self.workspace {
            self.ws.summary_cache.insert(key, result);
        } else if let Some(slot) = self.slots.get_mut(ws_slot) {
            slot.state.summary_cache.insert(key, result);
        }
    }

    /// Core dialog launcher shared by all 4 summary entry points; shows the last generated
    /// summary for the target when cached unless `force_refresh` is requested.
    pub(in crate::app) fn run_summary_request(
        &mut self,
        request: SummaryRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_summary_request_with_options(request, false, window, cx);
    }

    /// Same as [`Self::run_summary_request`], with explicit cache bypass for `Regenerate`/`Retry`.
    pub(in crate::app) fn run_summary_request_with_options(
        &mut self,
        request: SummaryRequest,
        force_refresh: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cache_key = request.cache_key();
        let origin_ws = self.workspace;
        let generation = SUMMARY_GEN.fetch_add(1, Ordering::Relaxed);
        let app_weak = cx.weak_entity();

        if !force_refresh && let Some(cached) = self.ws.summary_cache.get(&cache_key).cloned() {
            let view = SummaryDialogView::new_with_cached(
                app_weak,
                request,
                SummaryDialogState::Ready(cached),
                generation,
                true,
                cx,
            );
            window.open_dialog(cx, move |dialog, _, _| {
                dialog
                    .w(px(620.))
                    .close_button(false)
                    .overlay_closable(true)
                    .child(view.clone())
            });
            return;
        }

        let ai_settings = self.preferences.read(cx).settings().ai_summary.clone();
        let target_title = request.display_title();

        if !ai_settings.enabled {
            let view = SummaryDialogView::new(
                app_weak,
                request,
                SummaryDialogState::NotConfigured {
                    target_title,
                    reason: "Enable AI summaries in Preferences -> Advanced to summarize locally or with your own API key.".to_owned(),
                },
                generation,
                cx,
            );
            window.open_dialog(cx, move |dialog, _, _| {
                dialog
                    .w(px(580.))
                    .close_button(false)
                    .overlay_closable(true)
                    .child(view.clone())
            });
            return;
        }

        let eff_url = ai_settings.effective_base_url().to_owned();
        let eff_model = ai_settings.effective_model().to_owned();
        if eff_url.is_empty() || eff_model.is_empty() {
            let view = SummaryDialogView::new(
                app_weak,
                request,
                SummaryDialogState::NotConfigured {
                    target_title,
                    reason: "Configure an OpenAI-compatible endpoint URL and model name in Preferences -> Advanced.".to_owned(),
                },
                generation,
                cx,
            );
            window.open_dialog(cx, move |dialog, _, _| {
                dialog
                    .w(px(580.))
                    .close_button(false)
                    .overlay_closable(true)
                    .child(view.clone())
            });
            return;
        }

        let source_items = request.known_item_count();
        let provider = ai_settings.provider;
        let view = SummaryDialogView::new(
            app_weak.clone(),
            request.clone(),
            SummaryDialogState::Loading {
                target_title,
                provider,
                model: eff_model.clone(),
                source_items,
            },
            generation,
            cx,
        );
        let view_weak = view.downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .w(px(620.))
                .close_button(false)
                .overlay_closable(true)
                .child(view.clone())
        });

        cx.spawn(async move |_, cx| {
            let result: Result<SummaryResult, String> = cx
                .background_executor()
                .spawn(async move {
                    let target = request.resolve()?;
                    let api_key = slackless_core::auth::SecretStore::new()
                        .ok()
                        .and_then(|store| {
                            store
                                .get(slackless_core::auth::AI_SUMMARY_API_KEY_ACCOUNT)
                                .ok()
                                .flatten()
                        });
                    let cfg = ai_settings.to_runtime_config(api_key);
                    slackless_core::summarize::summarize_blocking(&cfg, &target)
                        .map_err(|err| err.to_string())
                })
                .await;

            // Cache successful summaries even if the user closed the dialog while generating so
            // reopening shows the completed result immediately.
            if let Ok(ref res) = result {
                let res_for_cache = res.clone();
                let _ = app_weak.update(cx, |app, _| {
                    app.store_cached_summary(origin_ws, cache_key, res_for_cache);
                });
            }

            let _ = view_weak.update(cx, |dlg, cx| {
                dlg.apply_result(generation, result, provider, eff_model, cx);
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::gpui::TestAppContext;

    use super::*;

    #[gpui_kit::gpui::test]
    fn summary_dialog_transitions_loading_to_ready_and_ignores_stale_gen(cx: &mut TestAppContext) {
        let target = SummaryTarget::Channel {
            channel_label: "#engineering".to_owned(),
            topic: None,
            messages: vec![SummaryMessage {
                author: "Alice".to_owned(),
                timestamp: Some("10:00".to_owned()),
                text: "Shipped v2".to_owned(),
                is_thread_root: false,
            }],
        };

        let view = cx.update(|cx| {
            SummaryDialogView::new(
                WeakEntity::new_invalid(),
                SummaryRequest::Direct(target),
                SummaryDialogState::Loading {
                    target_title: "#engineering".to_owned(),
                    provider: AiProvider::Ollama,
                    model: "llama3.2".to_owned(),
                    source_items: 1,
                },
                7,
                cx,
            )
        });

        // Stale generation must be ignored.
        view.update(cx, |dlg, cx| {
            dlg.apply_result(
                6,
                Err("stale error".to_owned()),
                AiProvider::Ollama,
                "llama3.2".to_owned(),
                cx,
            );
        });
        view.read_with(cx, |dlg, _| {
            assert!(matches!(dlg.state(), SummaryDialogState::Loading { .. }));
        });

        // Matching generation transitions cleanly to Ready.
        let ready = SummaryResult {
            summary: "Highlights:\n- Shipped v2".to_owned(),
            provider: AiProvider::Ollama,
            endpoint: "http://localhost:11434/v1".to_owned(),
            model: "llama3.2".to_owned(),
            target_kind: "channel".to_owned(),
            title: "#engineering".to_owned(),
            source_items: 1,
            truncated: false,
            prompt_tokens: Some(40),
            completion_tokens: Some(15),
            total_tokens: Some(55),
            elapsed_ms: 120,
        };
        view.update(cx, |dlg, cx| {
            dlg.apply_result(
                7,
                Ok(ready.clone()),
                AiProvider::Ollama,
                "llama3.2".to_owned(),
                cx,
            );
        });
        view.read_with(cx, |dlg, _| match dlg.state() {
            SummaryDialogState::Ready(res) => {
                assert_eq!(res.summary, "Highlights:\n- Shipped v2");
                assert_eq!(res.model, "llama3.2");
            }
            other => panic!("expected Ready, got {other:?}"),
        });
    }

    #[gpui_kit::gpui::test]
    fn summary_dialog_transitions_loading_to_error(cx: &mut TestAppContext) {
        let target = SummaryTarget::Transcript {
            title: "demo.mp4".to_owned(),
            file_id: Some("F1".to_owned()),
            text: "Hello world".to_owned(),
            cues: Vec::new(),
        };
        let view = cx.update(|cx| {
            SummaryDialogView::new(
                WeakEntity::new_invalid(),
                SummaryRequest::Direct(target),
                SummaryDialogState::Loading {
                    target_title: "Transcript · demo.mp4".to_owned(),
                    provider: AiProvider::OpenAi,
                    model: "gpt-4o-mini".to_owned(),
                    source_items: 1,
                },
                9,
                cx,
            )
        });
        view.update(cx, |dlg, cx| {
            dlg.apply_result(
                9,
                Err("endpoint returned HTTP 401: Invalid API key".to_owned()),
                AiProvider::OpenAi,
                "gpt-4o-mini".to_owned(),
                cx,
            );
        });
        view.read_with(cx, |dlg, _| match dlg.state() {
            SummaryDialogState::Error {
                provider,
                model,
                message,
                ..
            } => {
                assert_eq!(*provider, AiProvider::OpenAi);
                assert_eq!(model, "gpt-4o-mini");
                assert!(message.contains("401"));
            }
            other => panic!("expected Error, got {other:?}"),
        });
    }

    #[test]
    fn summary_meta_and_cache_keys_format_cleanly() {
        let res = SummaryResult {
            summary: "Overview:\n- Done".to_owned(),
            provider: AiProvider::Custom,
            endpoint: "http://localhost:11434/v1".to_owned(),
            model: "glm-5.3-flash".to_owned(),
            target_kind: "thread".to_owned(),
            title: "Thread in #eng".to_owned(),
            source_items: 16,
            truncated: false,
            prompt_tokens: Some(1200),
            completion_tokens: Some(534),
            total_tokens: Some(1734),
            elapsed_ms: 17_554,
        };
        assert_eq!(
            format_summary_meta(&res, false),
            "16 items \u{b7} 1,734 tokens \u{b7} 17.6 s"
        );
        assert_eq!(
            format_summary_meta(&res, true),
            "Last generated \u{b7} 16 items \u{b7} 1,734 tokens \u{b7} 17.6 s"
        );
        let single = SummaryResult {
            source_items: 1,
            total_tokens: None,
            elapsed_ms: 420,
            truncated: true,
            ..res
        };
        assert_eq!(
            format_summary_meta(&single, false),
            "1 item \u{b7} 420 ms \u{b7} input truncated to fit budget"
        );

        let ch_req = SummaryRequest::Direct(SummaryTarget::Channel {
            channel_label: "#eng".into(),
            topic: None,
            messages: Vec::new(),
        });
        let th_req = SummaryRequest::Direct(SummaryTarget::Thread {
            channel_label: "#eng".into(),
            thread_ts: Some("1700.1".into()),
            messages: Vec::new(),
        });
        let catchup_briefing = slackless_core::CatchUpBriefing {
            generated_at_secs: 0,
            window: slackless_core::CatchUpWindow::Last24h,
            cutoff_secs: 0,
            workspaces: Vec::new(),
            mentions: Vec::new(),
            unread_channels: Vec::new(),
            active_threads: Vec::new(),
            transcripts: Vec::new(),
        };
        let expected_fp = catchup_briefing_fingerprint(&catchup_briefing, false);
        let catchup_req = SummaryRequest::CatchUp {
            briefing: catchup_briefing,
            all_workspaces: false,
        };
        let tr_req = SummaryRequest::Direct(SummaryTarget::Transcript {
            title: "clip.mp4".into(),
            file_id: Some("F99".into()),
            text: "hi".into(),
            cues: Vec::new(),
        });
        assert_eq!(
            ch_req.cache_key(),
            SummaryCacheKey::Channel(ChannelId::from("#eng"))
        );
        assert_eq!(
            th_req.cache_key(),
            SummaryCacheKey::Thread(ChannelId::from("#eng"), Ts::from("1700.1"))
        );
        assert_eq!(
            catchup_req.cache_key(),
            SummaryCacheKey::CatchUp(slackless_core::CatchUpWindow::Last24h, false, expected_fp)
        );
        assert_eq!(
            tr_req.cache_key(),
            SummaryCacheKey::Transcript("F99".into())
        );
    }

    #[test]
    fn catchup_cache_key_distinguishes_window_scope_cutoff_and_items() {
        use std::collections::HashMap;

        use slackless_core::catchup::{
            CatchUpBriefing, CatchUpExcerpt, CatchUpMention, CatchUpThread, CatchUpTranscript,
            CatchUpUnreadChannel, CatchUpWindow, CatchUpWorkspaceSummary, MentionKind,
            TranscriptKind,
        };
        use slackless_core::types::TeamId;

        let base = CatchUpBriefing {
            generated_at_secs: 1_750_000_000,
            window: CatchUpWindow::Last24h,
            cutoff_secs: 1_749_913_600,
            workspaces: vec![CatchUpWorkspaceSummary {
                team_id: TeamId::from("T1"),
                name: Some("Acme".into()),
                cutoff_secs: 1_749_913_600,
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
                excerpt: "Shipped v2".into(),
                created_at: 1_749_999_000,
                kind: MentionKind::DirectMention,
            }],
            unread_channels: vec![CatchUpUnreadChannel {
                workspace: TeamId::from("T1"),
                workspace_name: Some("Acme".into()),
                channel: ChannelId::from("C1"),
                channel_label: "#general".into(),
                is_dm: false,
                message_count: 2,
                mention_count: 1,
                latest_ts: Ts::from("1749999000.000100"),
                latest_at: 1_749_999_000,
                excerpts: vec![CatchUpExcerpt {
                    ts: Ts::from("1749999000.000100"),
                    author_name: "Alice".into(),
                    text: "Shipped v2".into(),
                    created_at: 1_749_999_000,
                }],
            }],
            active_threads: Vec::new(),
            transcripts: Vec::new(),
        };

        let key_base = SummaryRequest::CatchUp {
            briefing: base.clone(),
            all_workspaces: false,
        }
        .cache_key();
        // Same content + same scope => identical cache key (cache hit on re-open).
        let key_same = SummaryRequest::CatchUp {
            briefing: base.clone(),
            all_workspaces: false,
        }
        .cache_key();
        assert_eq!(key_base, key_same);

        // Switching window produces a distinct cache key.
        let mut last_7d = base.clone();
        last_7d.window = CatchUpWindow::Last7d;
        let key_7d = SummaryRequest::CatchUp {
            briefing: last_7d,
            all_workspaces: false,
        }
        .cache_key();
        assert_ne!(key_base, key_7d);

        // Toggling scope produces a distinct cache key even before items differ.
        let key_all_ws = SummaryRequest::CatchUp {
            briefing: base.clone(),
            all_workspaces: true,
        }
        .cache_key();
        assert_ne!(key_base, key_all_ws);

        // Marking caught up (advancing cutoff / clearing items) produces a distinct cache key.
        let mut caught_up = base.clone();
        caught_up.cutoff_secs = 1_750_000_000;
        caught_up.mentions.clear();
        caught_up.unread_channels.clear();
        let key_caught_up = SummaryRequest::CatchUp {
            briefing: caught_up,
            all_workspaces: false,
        }
        .cache_key();
        assert_ne!(key_base, key_caught_up);

        // Refreshing with a new thread reply or transcript produces a distinct cache key.
        let mut with_thread = base.clone();
        with_thread.active_threads.push(CatchUpThread {
            workspace: TeamId::from("T1"),
            workspace_name: Some("Acme".into()),
            channel: ChannelId::from("C1"),
            channel_label: "#general".into(),
            thread_ts: Ts::from("1749998000.000100"),
            root_author: "Bob".into(),
            root_excerpt: "Plan".into(),
            new_reply_count: 1,
            total_reply_count: 2,
            latest_reply_ts: Ts::from("1749999500.000100"),
            latest_reply_author: "Alice".into(),
            latest_reply_excerpt: "Ready".into(),
            latest_reply_at: 1_749_999_500,
        });
        let key_thread = SummaryRequest::CatchUp {
            briefing: with_thread.clone(),
            all_workspaces: false,
        }
        .cache_key();
        assert_ne!(key_base, key_thread);

        // Editing a thread's root excerpt or root author invalidates the Catch-Up cache key.
        let mut edited_root = with_thread.clone();
        edited_root.active_threads[0].root_excerpt = "Updated plan".into();
        let key_edited_root = SummaryRequest::CatchUp {
            briefing: edited_root,
            all_workspaces: false,
        }
        .cache_key();
        assert_ne!(key_thread, key_edited_root);

        let mut edited_root_author = with_thread;
        edited_root_author.active_threads[0].root_author = "Carol".into();
        let key_edited_root_author = SummaryRequest::CatchUp {
            briefing: edited_root_author,
            all_workspaces: false,
        }
        .cache_key();
        assert_ne!(key_thread, key_edited_root_author);

        let mut with_transcript = base.clone();
        with_transcript.transcripts.push(CatchUpTranscript {
            workspace: TeamId::from("T1"),
            workspace_name: Some("Acme".into()),
            kind: TranscriptKind::Huddle,
            channel: Some(ChannelId::from("C1")),
            channel_label: Some("#general".into()),
            message_ts: None,
            file_id: None,
            call_id: Some("R1".into()),
            title: "Standup".into(),
            source: "local".into(),
            excerpt: "Agreed on launch".into(),
            updated_at: 1_749_999_800,
        });
        let key_transcript = SummaryRequest::CatchUp {
            briefing: with_transcript,
            all_workspaces: false,
        }
        .cache_key();
        assert_ne!(key_base, key_transcript);

        // Map lookup (same semantics as DocCache) never returns a stale summary across variants.
        let mut cache: HashMap<SummaryCacheKey, &'static str> = HashMap::new();
        cache.insert(key_base.clone(), "base-summary");
        assert_eq!(cache.get(&key_same), Some(&"base-summary"));
        for stale_candidate in [
            key_7d,
            key_all_ws,
            key_caught_up,
            key_thread,
            key_transcript,
        ] {
            assert!(
                !cache.contains_key(&stale_candidate),
                "stale summary returned for {stale_candidate:?}"
            );
        }
    }

    #[gpui_kit::gpui::test]
    fn summary_dialog_cached_flag_clears_when_fresh_result_arrives(cx: &mut TestAppContext) {
        let ready = SummaryResult {
            summary: "First paragraph\n\nSecond paragraph".to_owned(),
            provider: AiProvider::Ollama,
            endpoint: "http://localhost:11434/v1".to_owned(),
            model: "llama3.2".to_owned(),
            target_kind: "channel".to_owned(),
            title: "#eng".to_owned(),
            source_items: 3,
            truncated: false,
            prompt_tokens: Some(100),
            completion_tokens: Some(40),
            total_tokens: Some(140),
            elapsed_ms: 250,
        };
        let req = SummaryRequest::Direct(SummaryTarget::Channel {
            channel_label: "#eng".into(),
            topic: None,
            messages: Vec::new(),
        });
        let view = cx.update(|cx| {
            SummaryDialogView::new_with_cached(
                WeakEntity::new_invalid(),
                req,
                SummaryDialogState::Ready(ready.clone()),
                12,
                true,
                cx,
            )
        });
        view.read_with(cx, |dlg, _| assert!(dlg.is_from_cache()));
        view.update(cx, |dlg, cx| {
            dlg.apply_result(12, Ok(ready), AiProvider::Ollama, "llama3.2".into(), cx);
        });
        view.read_with(cx, |dlg, _| assert!(!dlg.is_from_cache()));
    }

    #[gpui_kit::gpui::test]
    fn summary_request_resolve_fixture_messages_and_dialog_copy_work(cx: &mut TestAppContext) {
        use slackless_core::store::Store;
        use slackless_core::types::{BotProfile, Conversation, TeamId, UserId};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        // 1. fixture_message_to_summary author fallbacks & empty text skip.
        let fx = crate::fixtures::load();
        assert!(fixture_message_to_summary(&fx, &Message::default(), false).is_none());
        let by_user = fixture_message_to_summary(
            &fx,
            &Message {
                ts: Ts::from("1700000100.000100"),
                user: Some(fx.self_user.clone()),
                text: "shipped".into(),
                ..Default::default()
            },
            true,
        )
        .expect("user message");
        assert!(by_user.is_thread_root && by_user.text == "shipped");
        let by_username = fixture_message_to_summary(
            &fx,
            &Message {
                username: Some("webhook-bot".into()),
                text: "alert".into(),
                ..Default::default()
            },
            false,
        )
        .expect("username fallback");
        assert_eq!(by_username.author, "webhook-bot");
        let by_bot = fixture_message_to_summary(
            &fx,
            &Message {
                bot_profile: Some(BotProfile {
                    name: "DeployBot".into(),
                    ..Default::default()
                }),
                text: "deployed".into(),
                ..Default::default()
            },
            false,
        )
        .expect("bot_profile fallback");
        assert_eq!(by_bot.author, "DeployBot");
        let unknown = fixture_message_to_summary(
            &fx,
            &Message {
                text: "mystery".into(),
                ..Default::default()
            },
            false,
        )
        .expect("unknown fallback");
        assert_eq!(unknown.author, "Unknown");

        // 2. LiveChannel & LiveThread SummaryRequest metadata and SQLite resolve().
        let mut store = Store::open_in_memory().expect("in-memory store");
        let ws = TeamId::from("T0SUM");
        let ch = ChannelId::from("C0SUM");
        let root_ts = Ts::from("1700001000.000100");
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: ch.clone(),
                    name: Some("releases".into()),
                    is_channel: true,
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_messages(
                &ws,
                &ch,
                &[
                    Message {
                        ts: root_ts.clone(),
                        user: Some(UserId::from("U1")),
                        text: "Cut release 2.0".into(),
                        ..Default::default()
                    },
                    Message {
                        ts: Ts::from("1700001010.000100"),
                        thread_ts: Some(root_ts.clone()),
                        user: Some(UserId::from("U2")),
                        text: "QA passed".into(),
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
        let shared = std::sync::Arc::new(std::sync::Mutex::new(store));

        let live_ch = SummaryRequest::LiveChannel {
            store: shared.clone(),
            workspace: ws.clone(),
            channel: ch.clone(),
            channel_label: "#releases".into(),
        };
        assert_eq!(live_ch.cache_key(), SummaryCacheKey::Channel(ch.clone()));
        assert_eq!(live_ch.display_title(), "#releases");
        assert_eq!(live_ch.known_item_count(), 0);
        let ch_target = live_ch.resolve().expect("resolve live channel");
        assert!(
            matches!(ch_target, SummaryTarget::Channel { messages, .. } if !messages.is_empty())
        );

        let live_th = SummaryRequest::LiveThread {
            store: shared,
            workspace: ws,
            channel: ch.clone(),
            thread_ts: root_ts.clone(),
            channel_label: "#releases".into(),
        };
        assert_eq!(
            live_th.cache_key(),
            SummaryCacheKey::Thread(ch.clone(), root_ts)
        );
        assert_eq!(live_th.display_title(), "Thread in #releases");
        let th_target = live_th.resolve().expect("resolve live thread");
        assert!(matches!(th_target, SummaryTarget::Thread { messages, .. } if messages.len() == 2));

        // 3. SummaryDialogView renders NotConfigured, Loading, Error, and Ready; Copy writes clipboard.
        let req = SummaryRequest::Direct(SummaryTarget::Transcript {
            title: "standup.mp4".into(),
            file_id: Some("F0SUM".into()),
            text: "All tasks green.".into(),
            cues: Vec::new(),
        });
        assert_eq!(req.known_item_count(), 1);
        let ready = SummaryResult {
            summary: "# Summary\n\n- Cut release 2.0\n- QA passed".into(),
            provider: AiProvider::Ollama,
            endpoint: "http://localhost:11434/v1".into(),
            model: "qwen3".into(),
            target_kind: "channel".into(),
            title: "#releases".into(),
            source_items: 2,
            truncated: false,
            prompt_tokens: Some(40),
            completion_tokens: Some(20),
            total_tokens: Some(60),
            elapsed_ms: 120,
        };

        let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot_in = slot.clone();
        let req_in = req.clone();
        let win = cx.open_window(gpui_kit::size(px(640.), px(640.)), move |window, cx| {
            let dlg = SummaryDialogView::new(
                WeakEntity::new_invalid(),
                req_in,
                SummaryDialogState::NotConfigured {
                    target_title: "#releases".into(),
                    reason: "Configure endpoint".into(),
                },
                1,
                cx,
            );
            *slot_in.borrow_mut() = Some(dlg.clone());
            gpui_kit::base::Root::new(dlg, window, cx)
        });
        let dlg = slot.borrow_mut().take().expect("SummaryDialogView");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        for (state, expected_sel) in [
            (
                SummaryDialogState::NotConfigured {
                    target_title: "#releases".into(),
                    reason: "Configure endpoint".into(),
                },
                Some("summary-open-prefs"),
            ),
            (
                SummaryDialogState::Loading {
                    target_title: "#releases".into(),
                    provider: AiProvider::Ollama,
                    model: "qwen3".into(),
                    source_items: 2,
                },
                None,
            ),
            (
                SummaryDialogState::Error {
                    target_title: "#releases".into(),
                    provider: AiProvider::Ollama,
                    model: "qwen3".into(),
                    message: "connection refused".into(),
                },
                Some("summary-error-retry"),
            ),
            (
                SummaryDialogState::Ready(ready.clone()),
                Some("summary-copy"),
            ),
        ] {
            vcx.update(|window, cx| {
                dlg.update(cx, |d, cx| {
                    d.state = state;
                    cx.notify();
                });
                let _ = window.draw(cx);
            });
            if let Some(sel) = expected_sel {
                assert!(
                    vcx.debug_bounds(sel).is_some(),
                    "summary dialog state must render {sel}"
                );
            }
        }
        assert!(vcx.debug_bounds("summary-regenerate").is_some());
        let copy_pt = vcx
            .debug_bounds("summary-copy")
            .expect("summary-copy")
            .center();
        vcx.simulate_click(copy_pt, gpui_kit::Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            vcx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
            Some(ready.summary.as_str())
        );
    }
}
