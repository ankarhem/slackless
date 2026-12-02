//! Keyboard shortcuts help (Cmd+/), mounted in a dialog by the root: Slack desktop's
//! shortcut sheet grouped by area. Shortcuts the app does not handle yet are listed dimmed
//! with a "soon" tag so the sheet never promises more than the app does.
//!
//! `pub fn shortcuts_view(&App) -> Stateful<Div>`

use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    Action, App, Div, FontWeight, InteractiveElement as _, KeyBinding, KeyBindingContextPredicate,
    ParentElement as _, Stateful, StatefulInteractiveElement as _, Styled as _, div, px,
};

/// Build a GPUI [`KeyBinding`] using [`KeyBinding::load`] so `"secondary-"` resolves natively to
/// `Cmd` on macOS and `Ctrl` on Linux/Windows via `cx.platform_info().os`.
pub fn bind(combo: &str, action: impl Action, context: Option<&str>, cx: &App) -> KeyBinding {
    let predicate = context.map(|ctx| {
        KeyBindingContextPredicate::parse(ctx)
            .expect("static keybinding context predicate")
            .into()
    });
    KeyBinding::load(combo, Box::new(action), predicate, false, None, cx)
        .expect("static keybinding")
}

/// Format a primary-modifier keystroke string (`"cmd-<suffix>"` on macOS, `"ctrl-<suffix>"`
/// elsewhere) for tests that simulate platform-native secondary chords.
#[cfg(test)]
pub fn primary_key(cx: &App, suffix: &str) -> String {
    let prefix = if cx.platform_info().is_mac() {
        "cmd"
    } else {
        "ctrl"
    };
    format!("{prefix}-{suffix}")
}

/// Platform-native primary command modifier keycap (`⌘` on macOS, `Ctrl` on Linux/Windows).
pub const PRIMARY_MOD: &str = if cfg!(target_os = "macos") {
    "\u{2318}"
} else {
    "Ctrl"
};
/// Platform-native Shift modifier keycap (`⇧` on macOS, `Shift` on Linux/Windows).
pub const SHIFT_MOD: &str = if cfg!(target_os = "macos") {
    "\u{21e7}"
} else {
    "Shift"
};
/// Platform-native Alt / Option modifier keycap (`⌥` on macOS, `Alt` on Linux/Windows).
pub const ALT_MOD: &str = if cfg!(target_os = "macos") {
    "\u{2325}"
} else {
    "Alt"
};
/// Platform-native spelled-out Alt / Option word for tooltips (`Option` on macOS, `Alt` elsewhere).
pub const ALT_WORD: &str = if cfg!(target_os = "macos") {
    "Option"
} else {
    "Alt"
};
/// Platform-native Control modifier keycap (`⌃` on macOS, `Ctrl` on Linux/Windows).
pub const CTRL_MOD: &str = if cfg!(target_os = "macos") {
    "\u{2303}"
} else {
    "Ctrl"
};

const CONV_TAB_KEYS: &[&str] = if cfg!(target_os = "macos") {
    &[CTRL_MOD, "1\u{2013}9"]
} else {
    &[ALT_MOD, "1\u{2013}9"]
};

const FULLSCREEN_KEYS: &[&str] = if cfg!(target_os = "macos") {
    &[CTRL_MOD, PRIMARY_MOD, "F"]
} else {
    &["F11"]
};

/// `(keys, what it does, handled by this app)`.
type Shortcut = (&'static [&'static str], &'static str, bool);

const GROUPS: [(&str, &[Shortcut]); 5] = [
    (
        "Navigation",
        &[
            (&[PRIMARY_MOD, "K"], "Jump to a conversation", true),
            (&[PRIMARY_MOD, "J"], "Jump to unread messages", true),
            (&[PRIMARY_MOD, SHIFT_MOD, "H"], "Open Home", true),
            (&[PRIMARY_MOD, SHIFT_MOD, "K"], "Open direct messages", true),
            (&[PRIMARY_MOD, SHIFT_MOD, "M"], "Open activity", true),
            (&[PRIMARY_MOD, SHIFT_MOD, "A"], "Open All unreads", true),
            (
                &[PRIMARY_MOD, SHIFT_MOD, "B"],
                "Open Catch-Up briefing",
                true,
            ),
            (&[PRIMARY_MOD, SHIFT_MOD, "T"], "Open threads", true),
            (&[PRIMARY_MOD, SHIFT_MOD, "D"], "Open drafts & sent", true),
            (&[PRIMARY_MOD, SHIFT_MOD, "L"], "Browse channels", true),
            (
                &[PRIMARY_MOD, SHIFT_MOD, "E"],
                "Open people & user groups",
                true,
            ),
            (&[PRIMARY_MOD, SHIFT_MOD, "J"], "View all downloads", true),
            (&[PRIMARY_MOD, "G"], "Search", true),
            (&[PRIMARY_MOD, "F"], "Search current conversation", true),
            (&[PRIMARY_MOD, "["], "Go back in history", true),
            (&[PRIMARY_MOD, "]"], "Go forward in history", true),
            (
                &[ALT_MOD, "\u{2191}/\u{2193}"],
                "Previous / next conversation",
                true,
            ),
            (
                &[ALT_MOD, SHIFT_MOD, "\u{2191}/\u{2193}"],
                "Previous / next unread conversation",
                true,
            ),
            (&[PRIMARY_MOD, "1\u{2026}9"], "Switch workspace", true),
            (&[PRIMARY_MOD, "{ / }"], "Previous / next workspace", true),
            (&[CTRL_MOD, "Tab"], "Next / previous navigation tab", true),
            (&["F6"], "Cycle focus between panes", true),
        ],
    ),
    (
        "Messages",
        &[
            (&[PRIMARY_MOD, "N"], "New message", true),
            (
                &[PRIMARY_MOD, SHIFT_MOD, "\u{21b5}"],
                "Create a text or code snippet",
                true,
            ),
            (&["\u{21b5}"], "Send message", true),
            (&[SHIFT_MOD, "\u{21b5}"], "New line in message", true),
            (&["/"], "Slash commands (at the start of a message)", true),
            (&["\u{2191}"], "Edit your last message", true),
            (
                &[PRIMARY_MOD, SHIFT_MOD, "\u{232b}"],
                "Unsend your last message",
                true,
            ),
            (
                &[PRIMARY_MOD, SHIFT_MOD, "\\"],
                "Add a reaction to the last message",
                false,
            ),
            (&["Esc"], "Mark conversation as read", true),
            (&[SHIFT_MOD, "Esc"], "Mark all messages as read", true),
            (
                &[PRIMARY_MOD, SHIFT_MOD, "Space"],
                "Mute or unmute active huddle",
                true,
            ),
        ],
    ),
    (
        "Take actions on messages",
        // Slack's message focus: hovered or keyboard-selected with Up/Down while no field
        // holds the focus (messages.rs focus_action / step_focus).
        &[
            (
                &["\u{2191}", "\u{2193}"],
                "Browse messages / activity items",
                true,
            ),
            (&["\u{2190}"], "Exit open thread back to channel", true),
            (&["Home", "End"], "Jump to oldest / newest message", true),
            (&["E"], "Edit message", true),
            (&["\u{232b}"], "Delete message", true),
            (&["T", "\u{2192}"], "Open or reply in thread", true),
            (&["F"], "Forward message", true),
            (&["P"], "Pin or unpin a message", true),
            (&["A"], "Save or unsave a message", true),
            (&["U"], "Mark all messages above as unread", true),
            (&["M"], "Set a reminder", true),
            (&["R"], "Add a reaction", true),
        ],
    ),
    (
        "Formatting",
        &[
            (&[PRIMARY_MOD, "B"], "Bold", true),
            (&[PRIMARY_MOD, "I"], "Italic", true),
            (&[PRIMARY_MOD, "U"], "Underline", true),
            (&[PRIMARY_MOD, SHIFT_MOD, "X"], "Strikethrough", true),
            (&[PRIMARY_MOD, SHIFT_MOD, "C"], "Code", true),
            (&[PRIMARY_MOD, ALT_MOD, SHIFT_MOD, "C"], "Code block", true),
            (&[PRIMARY_MOD, "\\"], "Clear formatting", true),
            (&[PRIMARY_MOD, SHIFT_MOD, "U"], "Link", true),
            (&[PRIMARY_MOD, SHIFT_MOD, "7"], "Numbered list", true),
            (&[PRIMARY_MOD, SHIFT_MOD, "8"], "Bulleted list", true),
            (&[PRIMARY_MOD, SHIFT_MOD, "9"], "Quote", true),
        ],
    ),
    (
        "General",
        &[
            (&[PRIMARY_MOD, ","], "Preferences", true),
            (&[PRIMARY_MOD, SHIFT_MOD, "Y"], "Set a status", true),
            (
                &[PRIMARY_MOD, SHIFT_MOD, "S"],
                "Toggle workspace switcher",
                true,
            ),
            (&[PRIMARY_MOD, "."], "Toggle right sidebar", true),
            (CONV_TAB_KEYS, "Switch conversation tab", true),
            (&[PRIMARY_MOD, "/"], "Keyboard shortcuts", true),
            (FULLSCREEN_KEYS, "Toggle full screen", true),
            (&[PRIMARY_MOD, "+ / -"], "Zoom in / out", true),
            (&[PRIMARY_MOD, "0"], "Actual size", true),
            (
                &[CTRL_MOD, SHIFT_MOD, "U"],
                "Cross-workspace unread summary",
                true,
            ),
            (
                &[CTRL_MOD, SHIFT_MOD, "R"],
                "Replay focused message announcement",
                true,
            ),
        ],
    ),
];

fn key_cap(key: &'static str, cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .min_w(px(22.))
        .h(px(22.))
        .px_1p5()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .child(key)
}

pub fn shortcuts_view(cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    let (muted, border, foreground) = (theme.muted_foreground, theme.border, theme.foreground);
    let groups = GROUPS.map(|(title, shortcuts)| {
        v_flex()
            .gap_1()
            .child(
                div()
                    .pb_1()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(muted)
                    .child(title.to_uppercase()),
            )
            .children(shortcuts.iter().map(|(keys, label, wired)| {
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .py_1()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .text_color(if *wired { foreground } else { muted })
                            .child(*label)
                            .when(!wired, |row| {
                                row.child(div().text_xs().text_color(muted).child("soon"))
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .children(keys.iter().map(|key| key_cap(key, cx))),
                    )
            }))
    });
    let [navigation, messages, take_actions, formatting, general] = groups;
    div()
        .id("shortcuts")
        .max_h(px(560.))
        .overflow_y_scroll()
        .child(
            h_flex()
                .items_start()
                .gap_6()
                .child(v_flex().flex_1().gap_5().child(navigation).child(general))
                .child(
                    v_flex()
                        .flex_1()
                        .gap_5()
                        .child(messages)
                        .child(take_actions)
                        .child(formatting),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_groups_have_non_empty_labels_and_primary_modifier() {
        assert_eq!(GROUPS.len(), 5);
        let mut saw_primary_mod = false;
        for (title, rows) in GROUPS {
            assert!(!title.is_empty());
            assert!(!rows.is_empty());
            for (keys, desc, _) in rows {
                assert!(!keys.is_empty(), "shortcut {desc:?} must list keys");
                assert!(!desc.is_empty());
                if keys.contains(&PRIMARY_MOD) {
                    saw_primary_mod = true;
                }
                for pair in keys.windows(2) {
                    assert_ne!(
                        pair[0], pair[1],
                        "shortcut {desc:?} must not repeat keycap {:?}",
                        pair[0]
                    );
                }
            }
        }
        assert!(
            saw_primary_mod,
            "shortcuts sheet must include primary modifier shortcuts"
        );
    }
}
