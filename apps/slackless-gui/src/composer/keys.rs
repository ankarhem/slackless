//! The composer's commands: formatting tools (toolbar buttons and their shortcuts), the keys
//! it takes before the textarea sees them (Enter, the menu keys, Undo), and the link prompt.
//!
//! Enter, the arrows, Tab, Esc and Undo are key *bindings* of the textarea, and GPUI runs a
//! binding's action before any key-down listener, so those are intercepted as actions in the
//! capture phase. The formatting shortcuts have no binding and arrive as plain key-downs.

use gpui_kit::component::input::{
    Enter, Escape, IndentInline, MoveDown, MoveUp, Redo, SelectAll, Undo,
};
use gpui_kit::gpui::{
    App, ClipboardEntry, ClipboardItem, Context, EntityInputHandler as _, Focusable as _,
    KeyDownEvent, Window,
};

use super::tokens;
use super::{Composer, ComposerEvent};
use crate::editor::{LineKind, Style};

/// A formatting command.
#[derive(Clone, Copy)]
pub(super) enum Tool {
    Style(Style),
    Block(LineKind),
    Link,
    /// Start an @mention at the caret.
    Mention,
    /// Start a slash command.
    Slash,
    /// Clear every inline format from the selection.
    Clear,
    /// A heading level 1 to 3 (big, medium, small).
    Heading(u8),
    /// Back to plain paragraphs (clears headings).
    Paragraph,
    /// Insert a horizontal divider line.
    Divider,
}

impl Composer {
    /// Whether `tool` is in effect at the selection (its button is lit).
    pub(super) fn is_active(&self, tool: Tool) -> bool {
        match tool {
            Tool::Style(style) => self.editor.active_style().contains(style),
            Tool::Block(kind) => self.editor.active_block() == Some(kind),
            Tool::Link => self.editor.active_link().is_some(),
            Tool::Mention | Tool::Slash | Tool::Clear | Tool::Paragraph | Tool::Divider => false,
            Tool::Heading(level) => self.editor.active_block() == Some(LineKind::Heading(level)),
        }
    }

    pub(super) fn run(&mut self, tool: Tool, window: &mut Window, cx: &mut Context<Self>) {
        match tool {
            Tool::Style(style) => self.editor.toggle_style(style),
            Tool::Block(kind) => self.editor.toggle_block(kind),
            Tool::Link if self.editor.active_link().is_some() => self.editor.unlink(),
            Tool::Link => return self.open_link(window, cx),
            Tool::Mention => {
                let caret = self.editor.selection().start;
                let follows_text = self.editor.doc().text()[..caret]
                    .chars()
                    .next_back()
                    .is_some_and(|before| !before.is_whitespace());
                self.editor
                    .insert_text(if follows_text { " @" } else { "@" });
            }
            Tool::Slash => self.editor.insert_text("/"),
            Tool::Clear => self.editor.clear_styles(),
            Tool::Heading(level) => self.editor.toggle_block(LineKind::Heading(level)),
            Tool::Paragraph => self.editor.paragraph(),
            Tool::Divider => self.editor.insert_divider(),
        }
        self.was_focused = true;
        self.focus_input(window, cx);
        self.push(window, cx);
        self.changed(cx);
    }

    fn open_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.link_open = true;
        self.menu = None;
        let sel = self.editor.selection();
        let selected_text = if !sel.is_empty() {
            let parsed = self.editor.doc().parse();
            let line = parsed.line_at(sel.start);
            let start = sel.start.max(line.content.start);
            let end = sel.end.min(line.content.end);
            (start < end)
                .then(|| self.editor.doc().text()[start..end].to_owned())
                .filter(|s| !s.trim().is_empty())
        } else {
            None
        };
        let has_selected = selected_text.is_some();
        let prefill = selected_text.unwrap_or_default();
        self.link_text_input
            .update(cx, |state, cx| state.set_value(prefill, window, cx));
        self.link_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        if has_selected {
            self.link_input
                .update(cx, |state, cx| state.focus(window, cx));
        } else {
            self.link_text_input
                .update(cx, |state, cx| state.focus(window, cx));
        }
        cx.notify();
    }

    pub(super) fn close_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.link_open = false;
        self.link_text_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.link_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.focus_input(window, cx);
        cx.notify();
    }

    fn toggle_link_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.link_text_input.focus_handle(cx).is_focused(window) {
            self.link_input
                .update(cx, |state, cx| state.focus(window, cx));
        } else {
            self.link_text_input
                .update(cx, |state, cx| state.focus(window, cx));
        }
    }

    /// Link the selection (or insert at the caret) with the optional Text and URL in the prompt;
    /// a bare domain gets `https://`.
    pub(super) fn apply_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.link_input.read(cx).value().trim().to_owned();
        let label = self.link_text_input.read(cx).value().trim().to_owned();
        if typed.is_empty() && self.link_text_input.focus_handle(cx).is_focused(window) {
            self.link_input
                .update(cx, |state, cx| state.focus(window, cx));
            return;
        }
        self.close_link(window, cx);
        if typed.is_empty() {
            return;
        }
        let url = if typed.contains("://") || typed.starts_with("mailto:") {
            typed
        } else {
            format!("https://{typed}")
        };
        self.was_focused = true;
        self.editor
            .set_link_with_text(&url, (!label.is_empty()).then_some(label.as_str()));
        self.push(window, cx);
        self.changed(cx);
    }

    /// Handles clipboard image/file paste (attaching them to the composer) and URL-over-selection
    /// paste (linking the selected text). Returns whether the paste was taken; otherwise the
    /// textarea pastes text as usual.
    pub(super) fn on_paste(
        &mut self,
        item: &ClipboardItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.edit_mode {
            for entry in &item.entries {
                match entry {
                    ClipboardEntry::Image(image) => {
                        self.attach_clipboard_image(image.clone(), cx);
                        return true;
                    }
                    ClipboardEntry::ExternalPaths(paths) => {
                        self.attach_paths(paths.paths().to_vec(), cx);
                        return true;
                    }
                    ClipboardEntry::String(_) => {}
                }
            }
        }
        let Some(pasted) = item.text() else {
            return false;
        };
        let url = pasted.trim();
        let is_url = (url.starts_with("https://") || url.starts_with("http://"))
            && !url.contains(char::is_whitespace);
        let sel = self.editor.selection();
        if !is_url
            || sel.is_empty()
            || matches!(
                self.editor.active_block(),
                Some(LineKind::Code | LineKind::Fence | LineKind::Divider)
            )
            || self.editor.active_style().contains(Style::CODE)
        {
            return false;
        }
        let doc = self.editor.doc();
        let parsed = doc.parse();
        let line = parsed.line_at(sel.start);
        let start = sel.start.max(line.content.start);
        let end = sel.end.min(line.content.end);
        if start >= end
            || !doc
                .text()
                .get(start..end)
                .is_some_and(|s| !s.trim().is_empty())
        {
            return false;
        }
        self.editor.set_link(url);
        self.push(window, cx);
        self.changed(cx);
        true
    }

    /// Whether the active input field currently has an active IME composition (marked text).
    fn is_composing(&self, cx: &App) -> bool {
        if self.link_open {
            self.link_text_input.read(cx).is_composing() || self.link_input.read(cx).is_composing()
        } else {
            self.input.read(cx).is_composing()
        }
    }

    pub(super) fn on_enter(&mut self, action: &Enter, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_composing(cx) {
            return;
        }
        if self.link_open {
            self.apply_link(window, cx);
        } else if action.secondary && action.shift && !self.edit_mode {
            self.open_text_snippet(window, cx);
        } else if action.secondary {
            self.submit(window, cx);
        } else if let Some(ix) = self.menu_pick(action) {
            self.pick(ix, window, cx);
        } else {
            let in_block = if action.shift {
                self.editor.soft_break()
            } else {
                self.editor.enter()
            };
            if in_block {
                self.push(window, cx);
                self.changed(cx);
            } else if self.enter_sends && !action.shift {
                self.submit(window, cx);
            } else {
                // The textarea breaks the line.
                return;
            }
        }
        cx.stop_propagation();
    }

    /// The menu row a plain Enter picks. A slash command typed in full is sent instead.
    fn menu_pick(&self, action: &Enter) -> Option<usize> {
        let menu = self.menu.as_ref().filter(|_| !action.shift)?;
        (!menu.is_typed_command(self.editor.doc().text())).then_some(menu.selected)
    }

    pub(super) fn on_up(&mut self, _: &MoveUp, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_composing(cx) {
            return;
        }
        if let Some(menu) = &mut self.menu {
            menu.step(false);
            self.menu_scroll.scroll_to_item(menu.selected);
            cx.notify();
        } else if !self.edit_mode && self.editor.doc().text().is_empty() && !self.link_open {
            cx.emit(ComposerEvent::EditLast);
        } else {
            return;
        }
        cx.stop_propagation();
    }

    pub(super) fn on_down(&mut self, _: &MoveDown, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_composing(cx) {
            return;
        }
        if let Some(menu) = &mut self.menu {
            menu.step(true);
            self.menu_scroll.scroll_to_item(menu.selected);
            cx.notify();
            cx.stop_propagation();
        }
    }

    pub(super) fn on_tab(&mut self, _: &IndentInline, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_composing(cx) {
            return;
        }
        if self.link_open {
            self.toggle_link_focus(window, cx);
            cx.stop_propagation();
        } else if let Some(ix) = self.menu.as_ref().map(|menu| menu.selected) {
            self.pick(ix, window, cx);
            cx.stop_propagation();
        }
    }

    pub(super) fn on_escape(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_composing(cx) {
            if self.link_open {
                if self.link_text_input.read(cx).is_composing() {
                    self.link_text_input
                        .update(cx, |state, cx| state.unmark_text(window, cx));
                }
                if self.link_input.read(cx).is_composing() {
                    self.link_input
                        .update(cx, |state, cx| state.unmark_text(window, cx));
                }
            } else {
                self.input
                    .update(cx, |state, cx| state.unmark_text(window, cx));
            }
            cx.stop_propagation();
            return;
        }
        if self.link_open {
            self.close_link(window, cx);
        } else if let Some(menu) = self.menu.take() {
            self.dismissed = Some(menu.range.start);
            cx.notify();
        } else if self.edit_mode {
            cx.emit(ComposerEvent::Cancel);
        } else {
            return;
        }
        cx.stop_propagation();
    }

    /// Undo is the editor's: the textarea's own history knows nothing of formatting.
    pub(super) fn on_undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        if self.link_open {
            return;
        }
        if self.editor.undo() {
            self.push(window, cx);
            self.changed(cx);
        }
        cx.stop_propagation();
    }

    pub(super) fn on_redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
        if self.link_open {
            return;
        }
        if self.editor.redo() {
            self.push(window, cx);
            self.changed(cx);
        }
        cx.stop_propagation();
    }

    /// Scoped `Cmd+A` / `Ctrl+A`: when the caret or selection sits inside a fenced code block
    /// or inline code span (and does not already span that entire code region), first select
    /// just the code body; pressing `Cmd+A` a second time falls through to select the whole
    /// draft.
    pub(super) fn on_select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        if self.link_open {
            return;
        }
        let doc = self.editor.doc();
        let (matches_doc, sel) = {
            let state = self.input.read(cx);
            (*state.text() == doc.text(), state.selected_range())
        };
        if !matches_doc {
            return;
        }
        let scoped = tokens::fenced_code_block_body_at(doc, sel.start)
            .filter(|block| sel.end <= block.end && *block != sel)
            .or_else(|| tokens::inline_code_inner_at(doc, &sel).filter(|inner| *inner != sel));
        let Some(range) = scoped else {
            return;
        };
        self.input.update(cx, |state, cx| {
            state.set_selected_range(range.clone(), cx);
        });
        self.editor.select(range);
        self.sync_presentation(cx);
        self.changed(cx);
        cx.stop_propagation();
    }

    /// Slack's formatting shortcuts: Cmd+B, Cmd+I, Cmd+U (underline), Cmd+Shift+X
    /// (strikethrough), Cmd+Shift+C (code), Cmd+Shift+U (link), Cmd+Shift+7/8/9 (ordered list,
    /// bullets, quote), Cmd+Alt+Shift+C (code block) and Cmd+\ (clear formatting).
    pub(super) fn on_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.keystroke.modifiers;
        if self.link_open {
            if !self.is_composing(cx) && event.keystroke.key == "tab" {
                self.toggle_link_focus(window, cx);
                cx.stop_propagation();
            }
            return;
        }
        if !modifiers.secondary(cx) {
            return;
        }
        if !self.edit_mode
            && matches!(
                (event.keystroke.key.as_str(), modifiers.shift, modifiers.alt),
                ("o", false, false)
            )
        {
            cx.stop_propagation();
            self.pick_files(cx);
            return;
        }
        // With Shift (and Alt) held the platform may report the shifted character.
        let tool = match (event.keystroke.key.as_str(), modifiers.shift, modifiers.alt) {
            ("b", false, false) => Tool::Style(Style::BOLD),
            ("i", false, false) => Tool::Style(Style::ITALIC),
            ("u", false, false) => Tool::Style(Style::UNDERLINE),
            ("\\", false, false) => Tool::Clear,
            ("x", true, false) => Tool::Style(Style::STRIKE),
            ("c", true, false) => Tool::Style(Style::CODE),
            ("u", true, false) => Tool::Link,
            ("7" | "&", true, false) => Tool::Block(LineKind::Ordered),
            ("8" | "*", true, false) => Tool::Block(LineKind::Bullet),
            ("9" | "(", true, false) => Tool::Block(LineKind::Quote),
            ("c" | "\u{e7}" | "\u{c7}", true, true) => Tool::Block(LineKind::Code),
            _ => return,
        };
        cx.stop_propagation();
        self.run(tool, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    use gpui_kit::gpui::ClipboardItem;

    use super::super::Composer;

    #[::gpui::test]
    fn url_paste_does_not_swallow_whitespace_or_block_prefix_selection(
        cx: &mut ::gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let slot: Rc<RefCell<Option<::gpui::Entity<Composer>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let composer = Composer::new("Message #general".into(), fx, window, &mut *cx);
            *slot_in.borrow_mut() = Some(composer.clone());
            gpui_kit::base::Root::new(composer, window, cx)
        });
        let composer = slot.borrow_mut().take().expect("mounted Composer");
        let url_clip = ClipboardItem::new_string("https://example.com".to_owned());

        vcx.update(|window, cx| {
            // 1. Whitespace-only selection: do not swallow paste.
            let taken = composer.update(cx, |c, cx| {
                c.editor.replace_all("   ");
                c.editor.select(0..3);
                c.on_paste(&url_clip, window, cx)
            });
            assert!(!taken);
            assert_eq!(composer.read(cx).editor.doc().text(), "   ");

            // 2. Selection wholly inside a block prefix (`- `): do not swallow paste.
            let taken_prefix = composer.update(cx, |c, cx| {
                c.editor.replace_all("- hello");
                c.editor.select(0..2);
                c.on_paste(&url_clip, window, cx)
            });
            assert!(!taken_prefix);
            assert_eq!(composer.read(cx).editor.doc().text(), "- hello");

            // 3. Normal word selection (`docs`): still links the selected text.
            let taken_word = composer.update(cx, |c, cx| {
                c.editor.replace_all("read docs now");
                c.editor.select(5..9);
                c.on_paste(&url_clip, window, cx)
            });
            assert!(taken_word);
            assert_eq!(
                composer.read(cx).editor.doc().text(),
                "read [docs](https://example.com) now"
            );
        });
    }

    #[gpui::test]
    fn ime_composition_prevents_enter_escape_navigation_and_link_submit(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{EntityInputHandler as _, Focusable as _, KeyDownEvent, Keystroke};
        use gpui_kit::component::input::{Enter, Escape, IndentInline, MoveDown, MoveUp};

        use super::super::ComposerEvent;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let submitted: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let cancel_count: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));
        let edit_last_count: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));
        let submitted_sub = submitted.clone();
        let cancel_sub = cancel_count.clone();
        let edit_last_sub = edit_last_count.clone();

        let slot: Rc<RefCell<Option<gpui::Entity<Composer>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let composer = Composer::new("Message #general".into(), fx, window, &mut *cx);
            cx.subscribe(&composer, move |_, _, ev: &ComposerEvent, _| match ev {
                ComposerEvent::Submit(content) => {
                    submitted_sub.borrow_mut().push(content.text.clone());
                }
                ComposerEvent::Cancel => *cancel_sub.borrow_mut() += 1,
                ComposerEvent::EditLast => *edit_last_sub.borrow_mut() += 1,
                _ => {}
            })
            .detach();
            *slot_in.borrow_mut() = Some(composer.clone());
            gpui_kit::base::Root::new(composer, window, cx)
        });
        let composer = slot.borrow_mut().take().expect("mounted Composer");
        let plain_enter = Enter {
            secondary: false,
            shift: false,
        };

        // 1. Main textarea IME composition: Enter does not submit, Up/Down/Tab do not steer or
        // pick the completion menu, Up on empty draft does not emit EditLast, and Escape does not
        // dismiss the menu or cancel edit mode.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.input.update(cx, |state, cx| {
                    state.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
                });
                assert!(c.is_composing(cx));

                c.editor.replace_all("hello");
                c.on_enter(&plain_enter, window, cx);
                assert_eq!(c.editor.doc().text(), "hello");

                // Open @mention completion menu while composing.
                c.editor.replace_all("@");
                c.editor.select(1..1);
                c.changed(cx);
                let menu_len = c.menu.as_ref().expect("@ menu should open").entries.len();
                assert!(menu_len >= 2);
                assert_eq!(c.menu.as_ref().expect("@ menu").selected, 0);

                c.on_down(&MoveDown, window, cx);
                assert_eq!(c.menu.as_ref().expect("@ menu").selected, 0);
                c.on_up(&MoveUp, window, cx);
                assert_eq!(c.menu.as_ref().expect("@ menu").selected, 0);
                c.on_tab(&IndentInline, window, cx);
                assert!(c.menu.is_some(), "Tab during IME must not pick menu entry");
                c.on_escape(&Escape, window, cx);
                assert!(
                    c.menu.is_some(),
                    "Escape during IME must not dismiss completion menu"
                );
                assert!(
                    !c.is_composing(cx),
                    "Escape during IME must unmark marked text in the composer input"
                );

                // Re-mark IME composition: edit mode Escape must unmark without emitting Cancel.
                c.menu = None;
                c.edit_mode = true;
                c.input.update(cx, |state, cx| {
                    state.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
                });
                assert!(c.is_composing(cx));
                c.on_escape(&Escape, window, cx);
                assert!(
                    !c.is_composing(cx),
                    "Escape during edit-mode IME must unmark marked text"
                );

                // Re-mark IME composition: empty draft Up must not emit EditLast while composing.
                c.edit_mode = false;
                c.editor.replace_all("");
                c.input.update(cx, |state, cx| {
                    state.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
                });
                assert!(c.is_composing(cx));
                c.on_up(&MoveUp, window, cx);
            });
        });
        assert!(
            submitted.borrow().is_empty(),
            "Enter during IME must not submit"
        );
        assert_eq!(
            *cancel_count.borrow(),
            0,
            "Escape during IME must not cancel edit mode"
        );
        assert_eq!(
            *edit_last_count.borrow(),
            0,
            "Up during IME must not trigger EditLast"
        );

        // 2. Link prompt IME composition: composing in either link_text_input or link_input blocks
        // Enter (apply), Escape (close), and Tab (focus toggle).
        let tab_key = KeyDownEvent {
            keystroke: Keystroke::parse("tab").expect("tab"),
            is_held: false,
            prefer_character_input: false,
        };
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.input
                    .update(cx, |state, cx| state.unmark_text(window, cx));
                assert!(!c.is_composing(cx));

                c.open_link(window, cx);
                assert!(c.link_open);
                assert!(c.link_text_input.focus_handle(cx).is_focused(window));
                c.link_input
                    .update(cx, |state, cx| state.set_value("example.com", window, cx));
                c.link_text_input.update(cx, |state, cx| {
                    state.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
                });
                assert!(c.is_composing(cx));

                c.on_enter(&plain_enter, window, cx);
                assert!(
                    c.link_open,
                    "Enter during link-text IME must not apply link"
                );
                c.on_tab(&IndentInline, window, cx);
                assert!(
                    c.link_text_input.focus_handle(cx).is_focused(window),
                    "Tab action during link-text IME must not toggle link focus"
                );
                c.on_key(&tab_key, window, cx);
                assert!(
                    c.link_text_input.focus_handle(cx).is_focused(window),
                    "Tab key-down during link-text IME must not toggle link focus"
                );
                c.on_escape(&Escape, window, cx);
                assert!(
                    c.link_open,
                    "Escape during link-text IME must not close link prompt"
                );
                assert!(
                    !c.is_composing(cx),
                    "Escape during link-text IME must unmark marked text"
                );

                // Switch composition to link_input.
                c.link_input.update(cx, |state, cx| {
                    state.replace_and_mark_text_in_range(None, "ex", Some(2..2), window, cx);
                });
                assert!(c.is_composing(cx));
                c.on_enter(&plain_enter, window, cx);
                assert!(c.link_open, "Enter during link-url IME must not apply link");
                c.on_escape(&Escape, window, cx);
                assert!(
                    c.link_open,
                    "Escape during link-url IME must not close link prompt"
                );
                assert!(
                    !c.is_composing(cx),
                    "Escape during link-url IME must unmark marked text"
                );

                // With composition already unmarked by Escape, a second Escape closes the prompt.
                c.on_escape(&Escape, window, cx);
                assert!(!c.link_open, "Escape after IME ends must close link prompt");

                c.edit_mode = true;
                c.on_escape(&Escape, window, cx);
                c.edit_mode = false;
                c.editor.replace_all("ni");
                c.on_enter(&plain_enter, window, cx);
            });
        });
        assert_eq!(
            *cancel_count.borrow(),
            1,
            "Escape after IME ends must cancel edit mode"
        );
        assert_eq!(
            *submitted.borrow(),
            ["ni"],
            "Enter after IME ends must submit"
        );
    }

    #[gpui::test]
    fn ime_escape_unmarks_text_and_stops_propagation_to_ancestor(cx: &mut gpui::TestAppContext) {
        use std::cell::Cell;

        use gpui::{
            AppContext as _, Context, Entity, EntityInputHandler as _, InteractiveElement as _,
            IntoElement, ParentElement as _, Render, Window, div,
        };
        use gpui_kit::component::input::Escape;

        struct EscapeTrap {
            composer: Entity<Composer>,
            escapes: Rc<Cell<usize>>,
        }

        impl Render for EscapeTrap {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let escapes = self.escapes.clone();
                div()
                    .on_action(move |_: &Escape, _, _| {
                        escapes.set(escapes.get() + 1);
                    })
                    .child(self.composer.clone())
            }
        }

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let parent_escapes = Rc::new(Cell::new(0usize));
        let escapes_in = parent_escapes.clone();
        let slot: Rc<RefCell<Option<Entity<Composer>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let composer = Composer::new("Message #general".into(), fx, window, &mut *cx);
            *slot_in.borrow_mut() = Some(composer.clone());
            let trap = cx.new(|_| EscapeTrap {
                composer,
                escapes: escapes_in,
            });
            gpui_kit::base::Root::new(trap, window, cx)
        });
        let composer = slot.borrow_mut().take().expect("mounted Composer");

        // 1. Main composer input IME composition: Escape unmarks text and stops propagation.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.focus_input(window, cx);
                c.input.update(cx, |state, cx| {
                    state.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
                });
                assert!(c.is_composing(cx));
            });
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.read(|cx| {
            assert!(
                !composer.read(cx).is_composing(cx),
                "Escape during IME must unmark composer input"
            );
            assert_eq!(
                parent_escapes.get(),
                0,
                "Escape during IME must stop propagation instead of bubbling to ancestor"
            );
        });

        // 2. Link prompt IME composition: Escape unmarks link input, keeps prompt open, and stops propagation.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.open_link(window, cx);
                c.link_text_input.update(cx, |state, cx| {
                    state.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
                });
                assert!(c.is_composing(cx));
            });
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.read(|cx| {
            let c = composer.read(cx);
            assert!(
                c.link_open,
                "Escape during link-text IME must keep link prompt open"
            );
            assert!(
                !c.is_composing(cx),
                "Escape during link-text IME must unmark link text input"
            );
            assert_eq!(
                parent_escapes.get(),
                0,
                "Escape during link-text IME must stop propagation"
            );
        });

        // 3. Non-composing Escape on plain composer (no link/menu/edit) propagates normally.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| c.close_link(window, cx));
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert_eq!(
            parent_escapes.get(),
            1,
            "non-composing Escape on idle composer should still propagate to ancestor"
        );
    }
}
