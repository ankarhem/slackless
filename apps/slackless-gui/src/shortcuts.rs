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

#[cfg(any(target_os = "macos", test))]
const CONV_TAB_KEYS_MAC: &[&str] = &["\u{2303}", "1\u{2013}9"];
#[cfg(any(not(target_os = "macos"), test))]
const CONV_TAB_KEYS_OTHER: &[&str] = &["Alt", "1\u{2013}9"];
#[cfg(target_os = "macos")]
const CONV_TAB_KEYS: &[&str] = CONV_TAB_KEYS_MAC;
#[cfg(not(target_os = "macos"))]
const CONV_TAB_KEYS: &[&str] = CONV_TAB_KEYS_OTHER;

#[cfg(any(target_os = "macos", test))]
const FULLSCREEN_KEYS_MAC: &[&str] = &["\u{2303}", "\u{2318}", "F"];
#[cfg(any(not(target_os = "macos"), test))]
const FULLSCREEN_KEYS_OTHER: &[&str] = &["F11"];
#[cfg(target_os = "macos")]
const FULLSCREEN_KEYS: &[&str] = FULLSCREEN_KEYS_MAC;
#[cfg(not(target_os = "macos"))]
const FULLSCREEN_KEYS: &[&str] = FULLSCREEN_KEYS_OTHER;

#[cfg(any(target_os = "macos", test))]
const CROSS_WORKSPACE_KEYS_MAC: &[&str] = &["\u{2303}", "\u{21e7}", "U"];
#[cfg(any(not(target_os = "macos"), test))]
const CROSS_WORKSPACE_KEYS_OTHER: &[&str] = &["Alt", "Shift", "U"];
#[cfg(target_os = "macos")]
const CROSS_WORKSPACE_KEYS: &[&str] = CROSS_WORKSPACE_KEYS_MAC;
#[cfg(not(target_os = "macos"))]
const CROSS_WORKSPACE_KEYS: &[&str] = CROSS_WORKSPACE_KEYS_OTHER;

/// `(keys, what it does, handled by this app)`.
type Shortcut = (&'static [&'static str], &'static str, bool);

macro_rules! shortcut_groups {
    (
        primary: $primary:expr,
        shift: $shift:expr,
        alt: $alt:expr,
        ctrl: $ctrl:expr,
        conv_tab: $conv_tab:expr,
        fullscreen: $fullscreen:expr,
        cross_workspace: $cross_workspace:expr $(,)?
    ) => {
        [
            (
                "Navigation",
                &[
                    (&[$primary, "K"], "Jump to a conversation", true),
                    (&[$primary, "J"], "Jump to unread messages", true),
                    (&[$primary, $shift, "H"], "Open Home", true),
                    (&[$primary, $shift, "K"], "Open direct messages", true),
                    (&[$primary, $shift, "M"], "Open activity", true),
                    (&[$primary, $shift, "A"], "Open All unreads", true),
                    (&[$primary, $shift, "B"], "Open Catch-Up briefing", true),
                    (&[$primary, $shift, "T"], "Open threads", true),
                    (&[$primary, $shift, "D"], "Open drafts & sent", true),
                    (&[$primary, $shift, "L"], "Browse channels", true),
                    (&[$primary, $shift, "E"], "Open people & user groups", true),
                    (&[$primary, $shift, "J"], "View all downloads", true),
                    (&[$primary, "G"], "Search", true),
                    (&[$primary, "F"], "Search current conversation", true),
                    (&[$primary, "["], "Go back in history", true),
                    (&[$primary, "]"], "Go forward in history", true),
                    (
                        &[$alt, "\u{2191}/\u{2193}"],
                        "Previous / next conversation",
                        true,
                    ),
                    (
                        &[$alt, $shift, "\u{2191}/\u{2193}"],
                        "Previous / next unread conversation",
                        true,
                    ),
                    (&[$primary, "1\u{2026}9"], "Switch workspace", true),
                    (&[$primary, "{ / }"], "Previous / next workspace", true),
                    (&[$ctrl, "Tab"], "Next / previous navigation tab", true),
                    (&["F6"], "Cycle focus between panes", true),
                ],
            ),
            (
                "Messages",
                &[
                    (&[$primary, "N"], "New message", true),
                    (
                        &[$primary, $shift, "\u{21b5}"],
                        "Create a text or code snippet",
                        true,
                    ),
                    (&["\u{21b5}"], "Send message", true),
                    (&[$shift, "\u{21b5}"], "New line in message", true),
                    (&["/"], "Slash commands (at the start of a message)", true),
                    (&["\u{2191}"], "Edit your last message", true),
                    (
                        &[$primary, $shift, "\u{232b}"],
                        "Unsend your last message",
                        true,
                    ),
                    (
                        &[$primary, $shift, "\\"],
                        "Add a reaction to the last message",
                        false,
                    ),
                    (&["Esc"], "Mark conversation as read", true),
                    (&[$shift, "Esc"], "Mark all messages as read", true),
                    (
                        &[$primary, $shift, "Space"],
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
                    (&[$primary, "B"], "Bold", true),
                    (&[$primary, "I"], "Italic", true),
                    (&[$primary, "U"], "Underline", true),
                    (&[$primary, $shift, "X"], "Strikethrough", true),
                    (&[$primary, $shift, "C"], "Code", true),
                    (&[$primary, $alt, $shift, "C"], "Code block", true),
                    (&[$primary, "\\"], "Clear formatting", true),
                    (&[$primary, $shift, "U"], "Link", true),
                    (&[$primary, $shift, "7"], "Numbered list", true),
                    (&[$primary, $shift, "8"], "Bulleted list", true),
                    (&[$primary, $shift, "9"], "Quote", true),
                ],
            ),
            (
                "General",
                &[
                    (&[$primary, ","], "Preferences", true),
                    (&[$primary, $shift, "Y"], "Set a status", true),
                    (&[$primary, $shift, "S"], "Toggle workspace switcher", true),
                    (&[$primary, "."], "Toggle right sidebar", true),
                    ($conv_tab, "Switch conversation tab", true),
                    (&[$primary, "/"], "Keyboard shortcuts", true),
                    ($fullscreen, "Toggle full screen", true),
                    (&[$primary, "+ / -"], "Zoom in / out", true),
                    (&[$primary, "0"], "Actual size", true),
                    ($cross_workspace, "Cross-workspace unread summary", true),
                    (
                        &[$ctrl, $shift, "R"],
                        "Replay focused message announcement",
                        true,
                    ),
                ],
            ),
        ]
    };
}

const GROUPS: [(&str, &[Shortcut]); 5] = shortcut_groups!(
    primary: PRIMARY_MOD,
    shift: SHIFT_MOD,
    alt: ALT_MOD,
    ctrl: CTRL_MOD,
    conv_tab: CONV_TAB_KEYS,
    fullscreen: FULLSCREEN_KEYS,
    cross_workspace: CROSS_WORKSPACE_KEYS,
);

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

    #[test]
    fn no_two_shortcuts_share_the_same_keycap_sequence_on_any_platform() {
        use std::collections::HashMap;

        const MAC_GROUPS: [(&str, &[Shortcut]); 5] = shortcut_groups!(
            primary: "\u{2318}",
            shift: "\u{21e7}",
            alt: "\u{2325}",
            ctrl: "\u{2303}",
            conv_tab: CONV_TAB_KEYS_MAC,
            fullscreen: FULLSCREEN_KEYS_MAC,
            cross_workspace: CROSS_WORKSPACE_KEYS_MAC,
        );
        const OTHER_GROUPS: [(&str, &[Shortcut]); 5] = shortcut_groups!(
            primary: "Ctrl",
            shift: "Shift",
            alt: "Alt",
            ctrl: "Ctrl",
            conv_tab: CONV_TAB_KEYS_OTHER,
            fullscreen: FULLSCREEN_KEYS_OTHER,
            cross_workspace: CROSS_WORKSPACE_KEYS_OTHER,
        );

        assert_eq!(CROSS_WORKSPACE_KEYS_MAC, &["\u{2303}", "\u{21e7}", "U"]);
        assert_eq!(CROSS_WORKSPACE_KEYS_OTHER, &["Alt", "Shift", "U"]);

        for (platform, groups) in [
            ("current", GROUPS),
            ("macos", MAC_GROUPS),
            ("non-macos", OTHER_GROUPS),
        ] {
            let mut seen: HashMap<&[&str], &str> = HashMap::new();
            for (_, rows) in groups {
                for (keys, desc, _) in rows {
                    if let Some(prev) = seen.insert(*keys, *desc) {
                        panic!(
                            "duplicate shortcut keycaps {keys:?} on {platform}: {prev:?} vs {desc:?}"
                        );
                    }
                }
            }
        }
    }
}
