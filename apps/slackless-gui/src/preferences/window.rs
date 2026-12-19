//! Standalone native GPUI window wrapper hosting [`Preferences`] (`F-CORE-011`).

use gpui_kit::component::{ActiveTheme as _, TitleBar, WindowExt as _, h_flex, v_flex};
use gpui_kit::gpui::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, DisplayId, Entity, FocusHandle,
    Focusable, FontWeight, InputPreference, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Task, Window,
    WindowBounds, WindowOptions, div, point, px, size,
};

use super::Preferences;

/// Standalone native OS window wrapper hosting [`Preferences`] (`F-CORE-011`) so theme,
/// font, and layout changes can be previewed side-by-side with the main workspace window.
pub(super) struct PreferencesWindow {
    preferences: Entity<Preferences>,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for PreferencesWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl PreferencesWindow {
    pub(super) fn new(
        preferences: Entity<Preferences>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let win_handle = window.window_handle();
        let prefs_esc = preferences.clone();
        let subscriptions = vec![
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() && window.focused(cx).is_none() {
                    window.focus(&this.focus, cx);
                }
            }),
            cx.intercept_keystrokes(move |event, window, cx| {
                if window.window_handle() != win_handle
                    || event.input_preference == InputPreference::CharacterInput
                    || event.keystroke.key.as_str() != "escape"
                    || event.keystroke.modifiers.modified()
                    || window.has_active_dialog(cx)
                {
                    return;
                }
                let closed_select = prefs_esc.update(cx, |p, cx| {
                    if p.open_select.take().is_some() {
                        cx.notify();
                        true
                    } else {
                        false
                    }
                });
                cx.stop_propagation();
                if !closed_select {
                    prefs_esc.update(cx, |p, cx| p.stop_mic_probe(cx));
                    window.remove_window();
                }
            }),
        ];
        Self {
            preferences,
            focus,
            _subscriptions: subscriptions,
        }
    }
}

impl Render for PreferencesWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let prefs = self.preferences.clone();
        v_flex()
            .id("preferences-window-root")
            .track_focus(&self.focus)
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_action(move |_: &crate::menu_bar::CloseWindow, window, cx| {
                prefs.update(cx, |p, cx| p.stop_mic_probe(cx));
                window.remove_window();
            })
            .child(
                TitleBar::new()
                    .h(px(38.))
                    .bg(theme.background)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        h_flex().flex_1().h_full().pr_4().items_center().child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::BOLD)
                                .child("Preferences"),
                        ),
                    ),
            )
            .child(div().flex_1().min_h_0().child(self.preferences.clone()))
    }
}

/// Open Preferences in a standalone native GPUI window (`920 x 640`, `F-CORE-011`), centered
/// on `display_id` (the main window's display) or the primary display if `None`. The window is
/// built on a later tick; the task resolves to its handle.
pub fn open_preferences_window(
    preferences: Entity<Preferences>,
    display_id: Option<DisplayId>,
    cx: &mut App,
) -> Task<anyhow::Result<AnyWindowHandle>> {
    let bounds = Bounds::centered(display_id, size(px(920.), px(640.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id,
        titlebar: Some(crate::ui::titlebar_options(
            Some(SharedString::from("Preferences")),
            point(px(8.), px(12.)),
        )),
        ..TitleBar::window_options()
    };
    let opening = gpui_kit::open_window(options, cx, move |window, cx| {
        window.set_window_title("Preferences — slackless");
        window.activate_window();
        let prefs_close = preferences.clone();
        window.on_window_should_close(cx, move |_, cx| {
            prefs_close.update(cx, |p, cx| p.stop_mic_probe(cx));
            true
        });
        cx.new(|cx| PreferencesWindow::new(preferences, window, cx))
    });
    cx.spawn(async move |_| Ok(opening.await?.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::gpui;

    #[gpui::test]
    fn preferences_window_escape_closes_open_select_first_then_window(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let prefs_slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot_in = prefs_slot.clone();
        let handle = cx.open_window(size(px(920.), px(640.)), move |window, cx| {
            let prefs = Preferences::new(window, cx);
            *slot_in.borrow_mut() = Some(prefs.clone());
            let view = cx.new(|cx| PreferencesWindow::new(prefs, window, cx));
            gpui_kit::base::Root::new(view, window, cx)
        });
        let prefs = prefs_slot.borrow_mut().take().expect("Preferences");
        let win_any: gpui::AnyWindowHandle = handle.into();
        let mut vcx = gpui_kit::VisualTestContext::from_window(win_any, cx);

        vcx.update(|window, cx| {
            prefs.update(cx, |p, cx| {
                p.open_select = Some("appearance-font");
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert!(vcx.update(|_, cx| cx.windows().contains(&win_any)));

        // 1. First Escape closes the open select dropdown without closing the window.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(
            vcx.update(|_, cx| cx.windows().contains(&win_any)),
            "Escape with an open_select dropdown must keep the Preferences window open"
        );
        vcx.read(|cx| {
            assert_eq!(
                prefs.read(cx).open_select,
                None,
                "Escape must close the active open_select dropdown"
            );
        });

        // 2. Second Escape (no dropdown open) closes the Preferences window.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        drop(vcx);
        assert!(
            !cx.update(|cx| cx.windows()).contains(&win_any),
            "Escape with no open_select dropdown must close the Preferences window"
        );
    }
}
