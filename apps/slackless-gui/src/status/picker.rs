//! Two-step custom status picker and scheduled-status editor dialog.

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::base::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Enter, Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};

use crate::fixtures::Fixtures;
use crate::messages::clock;

use super::{
    CLEAR_AFTER, EMOJI_CHOICES, PauseLength, SUGGESTED, ScheduledStatus, StatusEmoji, StatusSource,
    UserStatus, resolve_status_emoji, resolve_status_emoji_or,
};

pub enum StatusEvent {
    /// The status to set; `None` clears it.
    Save(Option<UserStatus>),
    /// Schedule a status to activate automatically at a future time (`F-SHELL-018`).
    Schedule(ScheduledStatus),
    /// Remove a pending scheduled status by value (`F-SHELL-019`).
    RemoveScheduled(ScheduledStatus),
    Cancel,
}

/// The "Set a status" dialog body. Like Slack's it has two steps: an empty field over the
/// workspace's suggestions, then (once a suggestion is picked or text typed) the status with
/// its Duration select and the pause checkbox.
pub struct StatusPicker {
    fixtures: Arc<Fixtures>,
    emoji: String,
    /// An emoji was chosen (or loaded): until then the field shows Slack's smiley outline.
    emoji_set: bool,
    text: Entity<InputState>,
    has_text: bool,
    /// Whether the dialog opened with an existing status so clearing it keeps Save enabled.
    had_initial_status: bool,
    clear_after: usize,
    pause: bool,
    /// The workspace the suggestions are for ("For Norce").
    workspace: SharedString,
    /// Workspace-configured status presets (`F-SHELL-015`); falls back to [`SUGGESTED`] when empty.
    presets: Vec<(String, String, usize)>,
    /// Recently saved custom statuses in this session (newest first, max 3).
    recent: Vec<(String, String, usize)>,
    /// Upcoming scheduled statuses shown for management (`F-SHELL-019`).
    scheduled: Vec<ScheduledStatus>,
    /// Origin of the currently loaded status (automatic vs manual; `F-SHELL-020`).
    source: StatusSource,
    emoji_open: bool,
    clear_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<StatusEvent> for StatusPicker {}

impl StatusPicker {
    pub fn new(fixtures: Arc<Fixtures>, window: &mut Window, cx: &mut App) -> Entity<StatusPicker> {
        cx.new(|cx| {
            let text = cx.new(|cx| InputState::new(window, cx).placeholder("What's your status?"));
            let subscriptions = vec![cx.subscribe_in(
                &text,
                window,
                |this: &mut StatusPicker, text, event: &InputEvent, _, cx| match event {
                    InputEvent::Change => {
                        this.has_text = !text.read(cx).value().trim().is_empty();
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => this.save(cx),
                    _ => {}
                },
            )];
            StatusPicker {
                fixtures,
                emoji: EMOJI_CHOICES[0].to_owned(),
                emoji_set: false,
                text,
                has_text: false,
                had_initial_status: false,
                clear_after: 0,
                pause: false,
                workspace: SharedString::default(),
                presets: Vec::new(),
                recent: Vec::new(),
                scheduled: Vec::new(),
                source: StatusSource::Manual,
                emoji_open: false,
                clear_open: false,
                _subscriptions: subscriptions,
            }
        })
    }

    /// Update workspace fixtures (custom emoji and aliases) when snapshots reload or workspaces switch.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        cx.notify();
    }

    /// Workspace switch: drop the outgoing workspace's recent statuses, presets, and scheduled
    /// entries, and update fixtures to the incoming workspace.
    pub fn clear_for_workspace(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        self.recent.clear();
        self.presets.clear();
        self.scheduled.clear();
        self.emoji_open = false;
        self.clear_open = false;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn recent_count(&self) -> usize {
        self.recent.len()
    }

    #[cfg(test)]
    pub(crate) fn seed_recent_for_test(&mut self, emoji: &str, text: &str) {
        self.recent.push((emoji.to_owned(), text.to_owned(), 0));
    }

    /// Install workspace-configured suggested statuses (`team.prefs.custom_status_default_suggestions`).
    pub fn set_presets(&mut self, presets: Vec<(String, String, usize)>, cx: &mut Context<Self>) {
        self.presets = presets;
        cx.notify();
    }

    /// Sync upcoming scheduled statuses so the picker can display and cancel them (`F-SHELL-019`).
    pub fn set_scheduled(&mut self, scheduled: Vec<ScheduledStatus>, cx: &mut Context<Self>) {
        self.scheduled = scheduled;
        cx.notify();
    }

    fn effective_suggestions(&self) -> Vec<(String, String, usize)> {
        if !self.presets.is_empty() {
            self.presets.clone()
        } else {
            SUGGESTED
                .iter()
                .map(|(code, text, clear)| ((*code).to_owned(), (*text).to_owned(), *clear))
                .collect()
        }
    }

    /// Load `status` (or a blank draft) for `workspace` before the dialog opens.
    pub fn edit(
        &mut self,
        status: Option<&UserStatus>,
        workspace: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace = workspace;
        self.had_initial_status = status.is_some();
        self.load(status, window, cx);
    }

    /// Put the caret in the status field (once the dialog is up).
    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.text.read(cx).focus_handle(cx).focus(window, cx);
    }

    fn load(&mut self, status: Option<&UserStatus>, window: &mut Window, cx: &mut Context<Self>) {
        let (emoji, text, clear_after, pause, source) = match status {
            Some(status) => (
                status.emoji.clone(),
                status.text.clone(),
                status.clear_after,
                status.pause,
                status.source,
            ),
            None => (
                EMOJI_CHOICES[0].to_owned(),
                String::new(),
                0,
                false,
                StatusSource::Manual,
            ),
        };
        self.emoji = emoji;
        self.emoji_set = status.is_some();
        self.clear_after = clear_after;
        self.pause = pause;
        self.source = source;
        self.has_text = !text.trim().is_empty();
        self.emoji_open = false;
        self.clear_open = false;
        self.text
            .update(cx, |state, cx| state.set_value(text, window, cx));
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let text = self.text.read(cx).value().trim().to_owned();
        let has_status = !text.is_empty() || self.emoji_set;
        if !has_status && !self.had_initial_status {
            return;
        }
        let status = has_status.then(|| {
            let mut s = UserStatus {
                emoji: self.emoji.clone(),
                text: text.clone(),
                clear_after: self.clear_after,
                pause: self.pause,
                expiration: None,
                source: StatusSource::Manual,
            };
            s.expiration = s.clears_at();
            self.recent.retain(|(e, t, _)| {
                if text.is_empty() {
                    !(t.is_empty() && e == &self.emoji)
                } else {
                    t != &text
                }
            });
            self.recent
                .insert(0, (self.emoji.clone(), text, self.clear_after));
            self.recent.truncate(3);
            s
        });
        cx.emit(StatusEvent::Save(status));
    }

    fn pick_suggestion(
        &mut self,
        emoji: String,
        text: String,
        clear_after: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load(
            Some(&UserStatus {
                emoji,
                text,
                clear_after,
                pause: false,
                expiration: None,
                source: StatusSource::Manual,
            }),
            window,
            cx,
        );
    }
}

impl Render for StatusPicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let m = crate::preferences::control_metrics(cx);
        let focused = self.text.read(cx).focus_handle(cx).is_focused(window);
        let theme = cx.theme();
        let (border, muted, hover, popover, ring, accent_fg, accent) = (
            theme.input,
            theme.muted_foreground,
            theme.accent,
            theme.popover,
            theme.ring,
            theme.sidebar_accent_foreground,
            theme.sidebar_accent,
        );
        let foreground = theme.foreground;
        let current_emoji = resolve_status_emoji(self.emoji.as_str(), &self.fixtures);
        let current_is_image = matches!(current_emoji, StatusEmoji::Image(_));
        let has_status = self.has_text || self.emoji_set;
        let show_glyph = has_status;

        let field = h_flex()
            .items_center()
            .gap_1()
            .px_1p5()
            .h(m.height)
            .rounded_md()
            .border_1()
            .border_color(if focused { ring } else { border })
            .on_action(|_: &Enter, _, _| {})
            .child(
                div()
                    .id("status-emoji")
                    .debug_selector(|| "status-emoji".to_owned())
                    .size(px(if m.compact { 22. } else { 24. }))
                    .flex_none()
                    .rounded_sm()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|el| el.bg(hover))
                    .when(show_glyph, |button| {
                        button.child(
                            div()
                                .debug_selector(move || {
                                    if current_is_image {
                                        "status-emoji-image".to_owned()
                                    } else {
                                        "status-emoji-glyph".to_owned()
                                    }
                                })
                                .child(current_emoji.element(px(16.))),
                        )
                    })
                    .when(!show_glyph, |button| {
                        button.child(
                            Icon::new(IconName::FaceSlightlySmiling)
                                .text_color(muted)
                                .size(px(16.)),
                        )
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.emoji_open = !this.emoji_open;
                        if this.emoji_open {
                            this.clear_open = false;
                        }
                        cx.notify();
                    })),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.text)
                        .with_size(m.input_size)
                        .appearance(false)
                        .bordered(false),
                ),
            )
            .when(has_status, |row| {
                row.child(
                    div()
                        .id("status-clear")
                        .debug_selector(|| "status-clear".to_owned())
                        .size(px(if m.compact { 22. } else { 24. }))
                        .flex_none()
                        .rounded_sm()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|el| el.bg(hover))
                        .child(
                            Icon::new(IconName::CircleX)
                                .text_color(foreground)
                                .size(px(15.)),
                        )
                        .on_click(cx.listener(|this, _, window, cx| this.load(None, window, cx))),
                )
            });

        let emoji_grid = self.emoji_open.then(|| {
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(border)
                .bg(popover)
                .children(EMOJI_CHOICES.iter().enumerate().map(|(ix, &code)| {
                    div()
                        .id(("status-emoji-choice", ix))
                        .debug_selector(|| format!("status-emoji-choice-{ix}"))
                        .size(px(32.))
                        .rounded_sm()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_lg()
                        .hover(|el| el.bg(hover))
                        .child(resolve_status_emoji_or(code, &self.fixtures, "?").element(px(18.)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.emoji = code.to_owned();
                            this.emoji_set = true;
                            this.emoji_open = false;
                            cx.notify();
                        }))
                }))
        });

        let suggestions = (!has_status).then(|| {
            let workspace_list = self.effective_suggestions();
            let recent_list = self.recent.clone();
            v_flex()
                .gap_0p5()
                .when(!recent_list.is_empty(), |col| {
                    col.child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(muted)
                            .pb_1()
                            .child("Recent"),
                    )
                    .children(recent_list.into_iter().enumerate().map(
                        |(ix, (code, text, clear))| {
                            let clear_label =
                                CLEAR_AFTER.get(clear).copied().unwrap_or(CLEAR_AFTER[0]);
                            let (c_click, t_click) = (code.clone(), text.clone());
                            h_flex()
                                .id(("status-recent", ix))
                                .debug_selector(|| format!("status-recent-{ix}"))
                                .items_center()
                                .gap_2()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .text_sm()
                                .hover(|el| el.bg(hover))
                                .child(resolve_status_emoji(&code, &self.fixtures).element(px(14.)))
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(text))
                                .child(
                                    div()
                                        .text_color(muted)
                                        .child(format!("\u{2014} {clear_label}")),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.pick_suggestion(
                                        c_click.clone(),
                                        t_click.clone(),
                                        clear,
                                        window,
                                        cx,
                                    )
                                }))
                        },
                    ))
                    .child(div().h(px(6.)))
                })
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(muted)
                        .pb_1()
                        .child(format!("For {}", self.workspace)),
                )
                .children(workspace_list.into_iter().enumerate().map(
                    |(ix, (code, text, clear))| {
                        let clear_label = CLEAR_AFTER.get(clear).copied().unwrap_or(CLEAR_AFTER[0]);
                        let (c_click, t_click) = (code.clone(), text.clone());
                        h_flex()
                            .id(("status-suggestion", ix))
                            .debug_selector(|| format!("status-suggestion-{ix}"))
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .text_sm()
                            .hover(|el| el.bg(hover))
                            .child(resolve_status_emoji(&code, &self.fixtures).element(px(14.)))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(text))
                            .child(
                                div()
                                    .text_color(muted)
                                    .child(format!("\u{2014} {clear_label}")),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.pick_suggestion(
                                    c_click.clone(),
                                    t_click.clone(),
                                    clear,
                                    window,
                                    cx,
                                )
                            }))
                    },
                ))
        });

        // Step two: once there is a status, its Duration and the pause checkbox.
        let this = cx.entity().downgrade();
        let pause = Checkbox::new("status-pause")
            .label("Pause notifications until status is cleared")
            .checked(self.pause)
            .on_click(move |checked, _, cx| {
                this.update(cx, |picker, cx| {
                    picker.pause = *checked;
                    cx.notify();
                })
                .ok();
            });
        let clear_select = v_flex()
            .gap_1p5()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::BOLD)
                    .child("Duration"),
            )
            .child(
                h_flex()
                    .id("status-clear-after")
                    .debug_selector(|| "status-clear-after".to_owned())
                    .w_full()
                    .h(m.height)
                    .items_center()
                    .justify_between()
                    .px_3()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .cursor_pointer()
                    .text_sm()
                    .child(
                        CLEAR_AFTER
                            .get(self.clear_after)
                            .copied()
                            .unwrap_or(CLEAR_AFTER[0]),
                    )
                    .child(
                        Icon::new(IconName::ChevronDown)
                            .text_color(muted)
                            .size(px(14.)),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.clear_open = !this.clear_open;
                        if this.clear_open {
                            this.emoji_open = false;
                        }
                        cx.notify();
                    })),
            )
            .when(self.clear_open, |col| {
                col.child(
                    v_flex()
                        .w_full()
                        .p_1()
                        .rounded_md()
                        .border_1()
                        .border_color(border)
                        .bg(popover)
                        .children(CLEAR_AFTER.iter().enumerate().map(|(ix, label)| {
                            let on = ix == self.clear_after;
                            div()
                                .id(("status-clear-option", ix))
                                .debug_selector(|| format!("status-clear-option-{ix}"))
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .cursor_pointer()
                                .text_sm()
                                .when(on, |row| row.bg(accent).text_color(accent_fg))
                                .when(!on, |row| row.hover(|el| el.bg(hover)))
                                .child(*label)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.clear_after = ix;
                                    this.clear_open = false;
                                    cx.notify();
                                }))
                        })),
                )
            });

        let footer = h_flex()
            .justify_end()
            .gap_2()
            .pt_2()
            .child(
                crate::preferences::form_button(
                    Button::new("status-cancel")
                        .debug_selector(|| "status-cancel".to_owned())
                        .outline()
                        .label("Cancel"),
                    cx,
                )
                .on_click(cx.listener(|_, _, _, cx| cx.emit(StatusEvent::Cancel))),
            )
            .child(
                crate::preferences::form_button(
                    Button::new("status-save")
                        .debug_selector(|| "status-save".to_owned())
                        .primary()
                        .label("Save")
                        .disabled(!(has_status || self.had_initial_status)),
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
            );
        let schedule_row = v_flex()
            .gap_1p5()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(muted)
                    .child("Or schedule for later"),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1p5()
                    .child(
                        Button::new("status-sched-1h")
                            .debug_selector(|| "status-sched-1h".to_owned())
                            .outline()
                            .with_size(gpui_kit::component::Size::XSmall)
                            .label("In 1 hour")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let text = this.text.read(cx).value().trim().to_owned();
                                if !text.is_empty() || this.emoji_set {
                                    cx.emit(StatusEvent::Schedule(ScheduledStatus {
                                        emoji: this.emoji.clone(),
                                        text,
                                        starts_at: PauseLength::Seconds(3_600).until(),
                                        clear_after: this.clear_after,
                                        pause: this.pause,
                                    }));
                                }
                            })),
                    )
                    .child(
                        Button::new("status-sched-tomorrow")
                            .debug_selector(|| "status-sched-tomorrow".to_owned())
                            .outline()
                            .with_size(gpui_kit::component::Size::XSmall)
                            .label("Tomorrow 9:00 AM")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let text = this.text.read(cx).value().trim().to_owned();
                                if !text.is_empty() || this.emoji_set {
                                    cx.emit(StatusEvent::Schedule(ScheduledStatus {
                                        emoji: this.emoji.clone(),
                                        text,
                                        starts_at: PauseLength::Days(1).until(),
                                        clear_after: this.clear_after,
                                        pause: this.pause,
                                    }));
                                }
                            })),
                    )
                    .child(
                        Button::new("status-sched-next-week")
                            .debug_selector(|| "status-sched-next-week".to_owned())
                            .outline()
                            .with_size(gpui_kit::component::Size::XSmall)
                            .label("Next week 9:00 AM")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let text = this.text.read(cx).value().trim().to_owned();
                                if !text.is_empty() || this.emoji_set {
                                    cx.emit(StatusEvent::Schedule(ScheduledStatus {
                                        emoji: this.emoji.clone(),
                                        text,
                                        starts_at: PauseLength::Days(7).until(),
                                        clear_after: this.clear_after,
                                        pause: this.pause,
                                    }));
                                }
                            })),
                    ),
            );
        let details = has_status.then(|| {
            v_flex()
                .gap_3()
                .child(clear_select)
                .child(pause)
                .child(schedule_row)
        });

        let upcoming = (!self.scheduled.is_empty()).then(|| {
            v_flex()
                .gap_1()
                .pt_1()
                .border_t_1()
                .border_color(border)
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(muted)
                        .child("Scheduled statuses"),
                )
                .children(self.scheduled.iter().enumerate().map(|(ix, sched)| {
                    let emoji = resolve_status_emoji(&sched.emoji, &self.fixtures).element(px(14.));
                    let when = clock(sched.starts_at, None);
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .bg(hover.opacity(0.45))
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .min_w_0()
                                .child(emoji)
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .truncate()
                                        .child(sched.text.clone()),
                                )
                                .child(
                                    div().text_xs().text_color(muted).child(format!("· {when}")),
                                ),
                        )
                        .child({
                            let target = sched.clone();
                            Button::new(("status-sched-remove", ix))
                                .ghost()
                                .with_size(gpui_kit::component::Size::XSmall)
                                .icon(IconName::X)
                                .tooltip("Cancel scheduled status")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(pos) =
                                        this.scheduled.iter().position(|s| s == &target)
                                    {
                                        this.scheduled.remove(pos);
                                    }
                                    cx.emit(StatusEvent::RemoveScheduled(target.clone()));
                                    cx.notify();
                                }))
                        })
                }))
        });

        let auto_source_cue = self.source.badge_label().map(|label| {
            h_flex()
                .items_center()
                .gap_2()
                .px_2p5()
                .py_1p5()
                .rounded_md()
                .border_1()
                .border_color(border)
                .bg(hover.opacity(0.45))
                .text_xs()
                .text_color(muted)
                .child(
                    Icon::new(IconName::Sparkles)
                        .flex_none()
                        .size(px(13.))
                        .text_color(muted),
                )
                .child(div().flex_1().min_w_0().child(format!(
                    "{label} \u{b7} Editing replaces this automatic status with a manual one"
                )))
        });

        let visibility_cue = {
            let ws = if self.workspace.is_empty() {
                "your workspace".to_owned()
            } else {
                self.workspace.to_string()
            };
            h_flex()
                .items_center()
                .gap_1p5()
                .text_xs()
                .text_color(muted)
                .child(
                    Icon::new(IconName::Globe)
                        .flex_none()
                        .size(px(12.))
                        .text_color(muted),
                )
                .child(div().flex_1().min_w_0().child(format!(
                    "Visible to everyone in {ws} and connected Slack Connect channels"
                )))
        };

        v_flex()
            .w_full()
            .gap_3()
            .child(field)
            .children(auto_source_cue)
            .children(emoji_grid)
            .children(suggestions)
            .children(details)
            .children(upcoming)
            .child(visibility_cue)
            .child(footer)
    }
}

#[cfg(test)]
mod popover_tests {
    use super::*;
    use gpui_kit::gpui;

    #[gpui::test]
    fn emoji_and_duration_popovers_are_mutually_exclusive(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let picker = StatusPicker::new(fx.clone(), window, cx);
            *slot_in.borrow_mut() = Some(picker.clone());
            gpui_kit::base::Root::new(picker, window, cx)
        });
        let picker = slot.borrow_mut().take().expect("StatusPicker");

        // Load a status so both `status-emoji` and `status-clear-after` triggers render.
        vcx.update(|window, cx| {
            picker.update(cx, |p, cx| {
                p.edit(
                    Some(&UserStatus {
                        emoji: "coffee".into(),
                        text: "On a break".into(),
                        clear_after: 0,
                        pause: false,
                        expiration: None,
                        source: StatusSource::Manual,
                    }),
                    "Acme".into(),
                    window,
                    cx,
                );
            });
            let _ = window.draw(cx);
        });

        let emoji_pt = vcx
            .debug_bounds("status-emoji")
            .expect("status-emoji trigger")
            .center();
        vcx.simulate_click(emoji_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.read(|cx| {
            let p = picker.read(cx);
            assert!(p.emoji_open && !p.clear_open);
        });

        // Opening Duration dropdown closes the emoji grid.
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let clear_pt = vcx
            .debug_bounds("status-clear-after")
            .expect("status-clear-after trigger")
            .center();
        vcx.simulate_click(clear_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.read(|cx| {
            let p = picker.read(cx);
            assert!(
                p.clear_open && !p.emoji_open,
                "opening Duration dropdown must close emoji grid"
            );
        });

        // Opening emoji grid closes the Duration dropdown.
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let emoji_pt = vcx
            .debug_bounds("status-emoji")
            .expect("status-emoji trigger")
            .center();
        vcx.simulate_click(emoji_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.read(|cx| {
            let p = picker.read(cx);
            assert!(
                p.emoji_open && !p.clear_open,
                "opening emoji grid must close Duration dropdown"
            );
        });
    }
}
