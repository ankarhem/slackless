//! Legacy Slack interactive dialogs (`dialog_opened`, `dialog.get`, `dialog.submit`,
//! `dialog.selectSuggestion`, `dialog.notifyCancel`; `docs/research/api-apps-blocks.md`).

use std::collections::HashMap;

use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::gpui::{Global, WeakEntity};
use slackless_core::api::DialogSubmitResponse;
use slackless_core::types::{LegacyDialog, LegacyDialogElement};

use super::super::*;

/// Map of open legacy dialogs keyed by `dialog_id` so a second `dialog_opened` never orphans an
/// in-flight submit result or external-suggestion response.
#[derive(Default)]
struct ActiveLegacyDialogs(HashMap<String, WeakEntity<LegacyDialogView>>);

impl Global for ActiveLegacyDialogs {}

/// Labelled dropdown option group (`(optional heading, [(label, value)])`).
type DialogOptionGroup = (Option<String>, Vec<(String, String)>);

/// Suggestion key prefix routed to the active [`LegacyDialogView`].
pub(in crate::app) const LEGACY_DIALOG_SUGGEST_PREFIX: &str = "legacy-dialog-";

/// Text field backing state for legacy Slack dialog elements: single-line `text` inputs use
/// `InputState` (never inserting `\n` on Enter) while `textarea` elements use `TextareaState`.
#[derive(Clone)]
enum LegacyFieldState {
    Single(Entity<InputState>),
    Multi(Entity<TextareaState>),
}

impl LegacyFieldState {
    fn value(&self, cx: &gpui::App) -> SharedString {
        match self {
            Self::Single(st) => st.read(cx).value(),
            Self::Multi(st) => st.read(cx).value(),
        }
    }

    fn focus_handle(&self, cx: &gpui::App) -> gpui::FocusHandle {
        match self {
            Self::Single(st) => st.read(cx).focus_handle(cx),
            Self::Multi(st) => st.read(cx).focus_handle(cx),
        }
    }

    fn render_box(&self, cx: &gpui::App) -> Div {
        match self {
            Self::Single(st) => crate::ui::forms::single_line_input_box(st, cx),
            Self::Multi(st) => preferences::text_input_box(st, true, cx),
        }
    }

    #[cfg(test)]
    fn set_value(&self, value: &str, window: &mut Window, cx: &mut gpui::App) {
        match self {
            Self::Single(st) => st.update(cx, |s, cx| s.set_value(value, window, cx)),
            Self::Multi(st) => st.update(cx, |s, cx| s.set_value(value, window, cx)),
        }
    }
}

struct LegacyDialogView {
    app: WeakEntity<App>,
    /// The workspace whose app opened this dialog (`None`: the shown one); its connection carries
    /// every request, whichever workspace is shown when the person acts.
    team: Option<slackless_core::types::TeamId>,
    fixtures: Arc<Fixtures>,
    dialog_id: String,
    window_dialog_id: Option<DialogId>,
    dialog: LegacyDialog,
    /// Single-line / multi-line text inputs keyed by element `name`.
    text_inputs: HashMap<String, LegacyFieldState>,
    /// Selected option value per `"select"` element `name`.
    select_values: HashMap<String, String>,
    /// Selected option display label per `"select"` element `name` (used when an external
    /// suggestion is chosen and later cleared or refreshed).
    select_labels: HashMap<String, String>,
    /// Inline search inputs for `data_source == "external"` select elements.
    external_queries: HashMap<String, Entity<InputState>>,
    /// Cached suggestions returned by `dialog.selectSuggestion` per element `name`.
    external_options: HashMap<String, Vec<(String, String)>>,
    /// External select element names currently awaiting suggestions.
    external_loading: HashSet<String>,
    /// Per-element validation error messages keyed by element `name`.
    field_errors: HashMap<String, String>,
    /// Top-level submit error message.
    submit_error: Option<String>,
    submitting: bool,
    completed: bool,
    _subscriptions: Vec<Subscription>,
}

impl LegacyDialogView {
    fn new(
        app: WeakEntity<App>,
        fixtures: Arc<Fixtures>,
        dialog_id: String,
        dialog: LegacyDialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut text_inputs = HashMap::new();
        let mut select_values = HashMap::new();
        let mut select_labels = HashMap::new();
        let mut external_queries = HashMap::new();
        let mut subscriptions = Vec::new();
        let mut first_focus: Option<gpui::FocusHandle> = None;

        for el in &dialog.elements {
            match el.kind.as_str() {
                "select" => {
                    if let Some(sel) = el.selected_options.first() {
                        select_values.insert(el.name.clone(), sel.value.clone());
                        if !sel.label.is_empty() {
                            select_labels.insert(el.name.clone(), sel.label.clone());
                        }
                    } else if let Some(val) = el.value.as_deref().filter(|s| !s.is_empty()) {
                        select_values.insert(el.name.clone(), val.to_owned());
                    }
                    if el.data_source.as_deref() == Some("external") {
                        let min_len = el.min_query_length.unwrap_or(0);
                        let placeholder = if min_len > 0 {
                            format!("Type {min_len}+ chars to search\u{2026}")
                        } else {
                            el.placeholder
                                .clone()
                                .unwrap_or_else(|| "Search options\u{2026}".to_owned())
                        };
                        let q = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
                        subscriptions.push(cx.subscribe(
                            &q,
                            |_, _, _: &gpui_kit::component::input::InputEvent, cx| cx.notify(),
                        ));
                        external_queries.insert(el.name.clone(), q);
                    }
                }
                _ => {
                    let is_textarea = el.kind == "textarea";
                    let placeholder = el.placeholder.clone().unwrap_or_default();
                    let initial = el.value.clone().unwrap_or_default();
                    let field_name = el.name.clone();
                    let state = if is_textarea {
                        let st = cx.new(|cx| {
                            let mut st = TextareaState::new(window, cx)
                                .placeholder(placeholder)
                                .auto_grow(3, 6);
                            if !initial.is_empty() {
                                st.set_value(initial, window, cx);
                            }
                            st
                        });
                        subscriptions.push(cx.subscribe(
                            &st,
                            move |this, _, _: &gpui_kit::component::input::InputEvent, cx| {
                                if this.field_errors.remove(&field_name).is_some() {
                                    cx.notify();
                                }
                            },
                        ));
                        LegacyFieldState::Multi(st)
                    } else {
                        let st = cx.new(|cx| {
                            let mut st = InputState::new(window, cx).placeholder(placeholder);
                            if !initial.is_empty() {
                                st.set_value(initial, window, cx);
                            }
                            st
                        });
                        subscriptions.push(cx.subscribe(
                            &st,
                            move |this, _, _: &gpui_kit::component::input::InputEvent, cx| {
                                if this.field_errors.remove(&field_name).is_some() {
                                    cx.notify();
                                }
                            },
                        ));
                        LegacyFieldState::Single(st)
                    };
                    if first_focus.is_none() {
                        first_focus = Some(state.focus_handle(cx));
                    }
                    text_inputs.insert(el.name.clone(), state);
                }
            }
        }

        if let Some(focus) = first_focus {
            // Focused once the dialog is up, so the dialog hands focus back on close.
            window.defer(cx, move |window, cx| focus.focus(window, cx));
        }

        Self {
            app,
            team: None,
            fixtures,
            dialog_id,
            window_dialog_id: None,
            dialog,
            text_inputs,
            select_values,
            select_labels,
            external_queries,
            external_options: HashMap::new(),
            external_loading: HashSet::new(),
            field_errors: HashMap::new(),
            submit_error: None,
            submitting: false,
            completed: false,
            _subscriptions: subscriptions,
        }
    }

    fn suggest_key(&self, element_name: &str) -> String {
        format!(
            "{LEGACY_DIALOG_SUGGEST_PREFIX}{}/{element_name}",
            self.dialog_id
        )
    }

    fn apply_suggestions(
        &mut self,
        key: &str,
        options: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        let prefix = format!("{LEGACY_DIALOG_SUGGEST_PREFIX}{}/", self.dialog_id);
        let Some(name) = key.strip_prefix(&prefix) else {
            return;
        };
        self.external_loading.remove(name);
        self.external_options.insert(name.to_owned(), options);
        cx.notify();
    }

    fn close_own_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.window_dialog_id.take() {
            window.close_dialog_by_id(id, cx);
        }
    }

    fn apply_submit_result(
        &mut self,
        dialog_id: &str,
        outcome: Result<DialogSubmitResponse, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if dialog_id != self.dialog_id {
            return;
        }
        self.submitting = false;
        match outcome {
            Ok(DialogSubmitResponse::Accepted) => {
                self.completed = true;
                self.close_own_dialog(window, cx);
            }
            Ok(DialogSubmitResponse::ValidationErrors {
                error_message,
                errors,
            }) => {
                self.field_errors.clear();
                for err in errors {
                    self.field_errors.insert(err.name, err.error);
                }
                self.submit_error = error_message.or_else(|| {
                    (!self.field_errors.is_empty())
                        .then_some("Please fix the highlighted fields.".to_owned())
                });
                cx.notify();
            }
            Err(err) => {
                self.submit_error = Some(err);
                cx.notify();
            }
        }
    }

    /// Send `command` through the connection of the workspace this dialog came from; once that
    /// workspace signed out, say so instead of waiting for an answer that cannot come.
    fn send(&mut self, command: CollabCommand, cx: &mut Context<Self>) {
        let team = self.team.clone();
        let sent = self.app.update(cx, |app, _| {
            app.legacy_dialog_bridge(team.as_ref())
                .map(|bridge| bridge.send(command))
                .is_some()
        });
        if !matches!(sent, Ok(true)) {
            self.submitting = false;
            self.external_loading.clear();
            self.submit_error = Some("This workspace is no longer signed in.".to_owned());
            cx.notify();
        }
    }

    fn notify_cancel_if_needed(&mut self, cx: &mut Context<Self>) {
        if self.completed || self.submitting {
            return;
        }
        self.completed = true;
        if self.dialog.notify_on_cancel && !self.fixtures.sample {
            let dialog_id = self.dialog_id.clone();
            self.send(CollabCommand::CancelLegacyDialog { dialog_id }, cx);
        }
    }

    fn collect_and_validate(
        &self,
        cx: &gpui::App,
    ) -> Result<serde_json::Value, HashMap<String, String>> {
        let mut values = serde_json::Map::new();
        let mut errors = HashMap::new();
        for el in &self.dialog.elements {
            let val = match el.kind.as_str() {
                "select" => self
                    .select_values
                    .get(&el.name)
                    .cloned()
                    .unwrap_or_default(),
                _ => self
                    .text_inputs
                    .get(&el.name)
                    .map(|st| st.value(cx).to_string())
                    .unwrap_or_default(),
            };
            let trimmed = val.trim();
            if trimmed.is_empty() {
                if !el.optional {
                    errors.insert(el.name.clone(), "This field is required.".to_owned());
                } else {
                    values.insert(el.name.clone(), serde_json::Value::Null);
                }
                continue;
            }
            let char_len = u32::try_from(trimmed.chars().count()).unwrap_or(u32::MAX);
            if let Some(min_len) = el.min_length
                && char_len < min_len
            {
                errors.insert(
                    el.name.clone(),
                    format!("Must be at least {min_len} characters."),
                );
                continue;
            }
            if let Some(max_len) = el.max_length
                && max_len > 0
                && char_len > max_len
            {
                errors.insert(
                    el.name.clone(),
                    format!("Must be at most {max_len} characters."),
                );
                continue;
            }
            values.insert(el.name.clone(), serde_json::Value::String(val));
        }
        if errors.is_empty() {
            Ok(serde_json::Value::Object(values))
        } else {
            Err(errors)
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.submitting {
            return;
        }
        match self.collect_and_validate(cx) {
            Ok(submission) => {
                self.field_errors.clear();
                self.submit_error = None;
                self.submitting = true;
                let dialog_id = self.dialog_id.clone();
                let is_sample = self.fixtures.sample;
                if is_sample {
                    self.completed = true;
                    self.submitting = false;
                    self.close_own_dialog(window, cx);
                    notify("Dialog submitted", self.dialog.title.clone(), window, cx);
                } else {
                    self.send(
                        CollabCommand::SubmitLegacyDialog {
                            dialog_id,
                            submission,
                        },
                        cx,
                    );
                    cx.notify();
                }
            }
            Err(errors) => {
                self.field_errors = errors;
                self.submit_error = Some("Please fix the highlighted fields.".to_owned());
                cx.notify();
            }
        }
    }

    fn select_option_groups(&self, el: &LegacyDialogElement) -> Vec<DialogOptionGroup> {
        match el.data_source.as_deref() {
            Some("users") => {
                let mut opts: Vec<(String, String)> = self
                    .fixtures
                    .people()
                    .filter(|u| !u.deleted)
                    .map(|u| (self.fixtures.name_of(u).to_owned(), u.id.to_string()))
                    .collect();
                opts.sort_by_key(|a| a.0.to_lowercase());
                vec![(None, opts)]
            }
            Some("channels") => {
                let mut opts: Vec<(String, String)> = self
                    .fixtures
                    .channels
                    .iter()
                    .filter(|c| !c.is_archived && !c.is_im && !c.is_mpim)
                    .map(|c| (self.fixtures.conversation_label(c), c.id.to_string()))
                    .collect();
                opts.sort_by_key(|a| a.0.to_lowercase());
                vec![(None, opts)]
            }
            Some("conversations") => {
                let mut opts: Vec<(String, String)> = self
                    .fixtures
                    .channels
                    .iter()
                    .chain(&self.fixtures.dms)
                    .filter(|c| !c.is_archived)
                    .map(|c| (self.fixtures.conversation_label(c), c.id.to_string()))
                    .collect();
                opts.sort_by_key(|a| a.0.to_lowercase());
                vec![(None, opts)]
            }
            Some("external") => {
                let opts = self
                    .external_options
                    .get(&el.name)
                    .cloned()
                    .unwrap_or_else(|| {
                        el.options
                            .iter()
                            .map(|o| (o.label.clone(), o.value.clone()))
                            .collect()
                    });
                vec![(None, opts)]
            }
            _ => {
                if !el.option_groups.is_empty() {
                    el.option_groups
                        .iter()
                        .map(|g| {
                            (
                                (!g.label.is_empty()).then(|| g.label.clone()),
                                g.options
                                    .iter()
                                    .map(|o| (o.label.clone(), o.value.clone()))
                                    .collect(),
                            )
                        })
                        .collect()
                } else {
                    vec![(
                        None,
                        el.options
                            .iter()
                            .map(|o| (o.label.clone(), o.value.clone()))
                            .collect(),
                    )]
                }
            }
        }
    }

    fn selected_label_for(&self, el: &LegacyDialogElement) -> String {
        if let Some(val) = self.select_values.get(&el.name) {
            if let Some(lbl) = self.select_labels.get(&el.name)
                && !lbl.is_empty()
            {
                return lbl.clone();
            }
            for (_, opts) in self.select_option_groups(el) {
                if let Some((lbl, _)) = opts.into_iter().find(|(_, v)| v == val) {
                    return lbl;
                }
            }
            return val.clone();
        }
        el.placeholder
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Select {}\u{2026}", el.label))
    }

    fn render_element(
        &self,
        ix: usize,
        el: &LegacyDialogElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (muted, fg, bg, danger) = (
            theme.muted_foreground,
            theme.foreground,
            theme.background,
            theme.danger,
        );
        let label_text = if el.optional {
            format!("{} (optional)", el.label)
        } else {
            el.label.clone()
        };
        let err = self.field_errors.get(&el.name).cloned();

        let control: AnyElement = match el.kind.as_str() {
            "select" => {
                let is_external = el.data_source.as_deref() == Some("external");
                let groups = self.select_option_groups(el);
                let has_options = groups.iter().any(|(_, opts)| !opts.is_empty());
                let current_val = self.select_values.get(&el.name).cloned();
                let btn_label = self.selected_label_for(el);
                let view_weak = cx.weak_entity();
                let name_for_menu = el.name.clone();
                let dropdown = Button::new(SharedString::from(format!("ld-sel-{ix}")))
                    .debug_selector(move || format!("ld-sel-{ix}"))
                    .outline()
                    .with_size(Size::Small)
                    .label(btn_label)
                    .dropdown_caret(true)
                    .disabled(!has_options)
                    .dropdown_menu(move |mut menu, _, _| {
                        for (heading, opts) in &groups {
                            if let Some(h) = heading {
                                menu = menu.label(h.clone());
                            }
                            for (opt_label, opt_val) in opts {
                                let checked = current_val.as_deref() == Some(opt_val.as_str());
                                let view_weak = view_weak.clone();
                                let field_name = name_for_menu.clone();
                                let val = opt_val.clone();
                                let lbl = opt_label.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(opt_label.clone())
                                        .checked(checked)
                                        .on_click(move |_, _, cx| {
                                            let _ = view_weak.update(cx, |view, cx| {
                                                view.select_values
                                                    .insert(field_name.clone(), val.clone());
                                                view.select_labels
                                                    .insert(field_name.clone(), lbl.clone());
                                                view.field_errors.remove(&field_name);
                                                cx.notify();
                                            });
                                        }),
                                );
                            }
                        }
                        menu
                    });

                if is_external && let Some(query_state) = self.external_queries.get(&el.name) {
                    let loading = self.external_loading.contains(&el.name);
                    let field_name = el.name.clone();
                    let min_len = usize::try_from(el.min_query_length.unwrap_or(0)).unwrap_or(0);
                    let q_clone = query_state.clone();
                    v_flex()
                        .gap_1p5()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    crate::ui::forms::single_line_input_box(query_state, cx)
                                        .bg(bg)
                                        .flex_1()
                                        .min_w_0(),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("ld-ext-go-{ix}")))
                                        .debug_selector(move || format!("ld-ext-go-{ix}"))
                                        .outline()
                                        .with_size(Size::Small)
                                        .icon(IconName::Search)
                                        .label(if loading { "Loading\u{2026}" } else { "Search" })
                                        .disabled(loading)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            let query = q_clone.read(cx).value().trim().to_owned();
                                            if min_len > 0 && query.chars().count() < min_len {
                                                notify(
                                                    "Query too short",
                                                    format!("Type at least {min_len} characters to search."),
                                                    window,
                                                    cx,
                                                );
                                                return;
                                            }
                                            let key = this.suggest_key(&field_name);
                                            if this.fixtures.sample {
                                                let opts = super::sample_external_suggestions(&query);
                                                this.external_options.insert(field_name.clone(), opts);
                                                cx.notify();
                                            } else {
                                                this.external_loading.insert(field_name.clone());
                                                let dialog_id = this.dialog_id.clone();
                                                let name = field_name.clone();
                                                this.send(
                                                    CollabCommand::LegacyDialogSuggestions {
                                                        key,
                                                        dialog_id,
                                                        name,
                                                        value: query,
                                                    },
                                                    cx,
                                                );
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                        .child(dropdown)
                        .into_any_element()
                } else {
                    dropdown.into_any_element()
                }
            }
            _ => {
                if let Some(st) = self.text_inputs.get(&el.name) {
                    st.render_box(cx).bg(bg).into_any_element()
                } else {
                    div().into_any_element()
                }
            }
        };

        v_flex()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child(label_text),
            )
            .child(control)
            .when_some(el.hint.as_deref().filter(|s| !s.is_empty()), |col, hint| {
                col.child(div().text_xs().text_color(muted).child(hint.to_owned()))
            })
            .when_some(err, |col, msg| {
                col.child(div().text_xs().text_color(danger).child(msg))
            })
            .into_any_element()
    }
}

impl Render for LegacyDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (danger, border) = (theme.danger, theme.border);
        let submit_label = self
            .dialog
            .submit_label
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Submit".to_owned());
        let elements: Vec<AnyElement> = self
            .dialog
            .elements
            .clone()
            .iter()
            .enumerate()
            .map(|(ix, el)| self.render_element(ix, el, cx))
            .collect();

        v_flex()
            .gap_3()
            .p_4()
            .max_h(px(540.))
            .child(
                v_flex()
                    .id("legacy-dialog-fields")
                    .gap_3()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .when_some(self.submit_error.clone(), |col, msg| {
                        col.child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .border_1()
                                .border_color(danger.opacity(0.45))
                                .bg(danger.opacity(0.1))
                                .text_xs()
                                .text_color(danger)
                                .child(msg),
                        )
                    })
                    .children(elements),
            )
            .child(
                h_flex()
                    .pt_2()
                    .border_t_1()
                    .border_color(border)
                    .justify_end()
                    .gap_2()
                    .child(
                        preferences::form_button(
                            Button::new("legacy-dialog-cancel")
                                .debug_selector(|| "legacy-dialog-cancel".to_owned())
                                .outline()
                                .label("Cancel"),
                            cx,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.notify_cancel_if_needed(cx);
                            this.close_own_dialog(window, cx);
                        })),
                    )
                    .child(
                        preferences::form_button(
                            Button::new("legacy-dialog-submit")
                                .debug_selector(|| "legacy-dialog-submit".to_owned())
                                .primary()
                                .label(if self.submitting {
                                    "Submitting\u{2026}".to_owned()
                                } else {
                                    submit_label
                                })
                                .disabled(self.submitting),
                            cx,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.submit(window, cx);
                        })),
                    ),
            )
    }
}

impl App {
    /// Open a legacy Slack interactive dialog delivered via `dialog_opened` -> `dialog.get` in
    /// the shown workspace.
    pub(in crate::app) fn open_legacy_dialog(
        &mut self,
        dialog_id: String,
        dialog: LegacyDialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let team = self.bridge.team_id().cloned();
        let fixtures = self.fixtures.clone();
        self.open_workspace_legacy_dialog(team, fixtures, dialog_id, dialog, window, cx);
    }

    /// The connection of workspace `team` (the shown one for `None`), while it is signed in.
    fn legacy_dialog_bridge(
        &self,
        team: Option<&slackless_core::types::TeamId>,
    ) -> Option<&CoreBridge> {
        let Some(team) = team else {
            return Some(&self.bridge);
        };
        (0..self.slots.len().max(self.workspace + 1))
            .filter_map(|ix| self.workspace_bridge(ix))
            .find(|bridge| bridge.team_id() == Some(team))
    }

    /// Open a legacy dialog that `team`'s app opened (the shown workspace for `None`); its
    /// pickers list `fixtures`, that workspace's people and channels.
    pub(in crate::app) fn open_workspace_legacy_dialog(
        &mut self,
        team: Option<slackless_core::types::TeamId>,
        fixtures: Arc<Fixtures>,
        dialog_id: String,
        dialog: LegacyDialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = if dialog.title.trim().is_empty() {
            "App dialog".to_owned()
        } else {
            dialog.title.clone()
        };
        let app_weak = cx.weak_entity();
        let id_key = dialog_id.clone();
        let id_close = dialog_id.clone();
        let view = cx.new(|cx| LegacyDialogView {
            team,
            ..LegacyDialogView::new(app_weak, fixtures, dialog_id, dialog, window, cx)
        });
        let weak_close = view.downgrade();
        let mut active = cx
            .try_global::<ActiveLegacyDialogs>()
            .map(|g| g.0.clone())
            .unwrap_or_default();
        active.retain(|_, w| w.upgrade().is_some());
        active.insert(id_key, view.downgrade());
        cx.set_global(ActiveLegacyDialogs(active));
        let dialog_view = view.clone();
        let gpui_dialog_id = window.open_dialog(cx, move |dlg, _, _| {
            let weak_close = weak_close.clone();
            let id_close = id_close.clone();
            dlg.title(title.clone())
                .w(px(480.))
                .on_close(move |_, _, cx| {
                    let _ = weak_close.update(cx, |view, cx| {
                        view.window_dialog_id = None;
                        view.notify_cancel_if_needed(cx);
                    });
                    if cx.has_global::<ActiveLegacyDialogs>() {
                        cx.global_mut::<ActiveLegacyDialogs>().0.remove(&id_close);
                    }
                })
                .child(dialog_view.clone())
        });
        view.update(cx, |view, _| view.window_dialog_id = Some(gpui_dialog_id));
    }

    /// Route a `dialog.submit` result to the matching open legacy dialog.
    pub(in crate::app) fn handle_legacy_dialog_submit_result(
        &mut self,
        dialog_id: &str,
        outcome: Result<DialogSubmitResponse, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = cx
            .try_global::<ActiveLegacyDialogs>()
            .and_then(|g| g.0.get(dialog_id).cloned());
        if let Some(weak) = target {
            let _ = weak.update(cx, |view, cx| {
                view.apply_submit_result(dialog_id, outcome, window, cx);
            });
        }
    }

    /// Route `dialog.selectSuggestion` options to the matching open legacy dialog.
    pub(in crate::app) fn handle_legacy_dialog_suggestions(
        &mut self,
        key: &str,
        options: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        let Some(rest) = key.strip_prefix(LEGACY_DIALOG_SUGGEST_PREFIX) else {
            return;
        };
        let Some((dialog_id, _)) = rest.split_once('/') else {
            return;
        };
        let target = cx
            .try_global::<ActiveLegacyDialogs>()
            .and_then(|g| g.0.get(dialog_id).cloned());
        if let Some(weak) = target {
            let _ = weak.update(cx, |view, cx| view.apply_suggestions(key, options, cx));
        }
    }
}

#[cfg(test)]
mod tests {
    use slackless_core::types::{LegacyDialog, LegacyDialogElement, LegacyDialogFieldError};

    use super::*;

    #[gpui_kit::gpui::test]
    fn legacy_dialog_validates_fields_and_applies_server_errors_and_suggestions(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::VisualContext as _;
        cx.update(gpui_kit::init);
        let fixtures = Arc::new(crate::fixtures::load());
        let dialog = LegacyDialog {
            title: "Snooze Alert".into(),
            submit_label: Some("Snooze".into()),
            notify_on_cancel: true,
            elements: vec![
                LegacyDialogElement {
                    kind: "text".into(),
                    label: "Reason".into(),
                    name: "reason".into(),
                    min_length: Some(3),
                    ..Default::default()
                },
                LegacyDialogElement {
                    kind: "select".into(),
                    label: "Owner".into(),
                    name: "owner".into(),
                    data_source: Some("external".into()),
                    optional: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let fx = fixtures.clone();
        let (view, vcx) = cx.add_window_view(move |window, cx| {
            LegacyDialogView::new(
                WeakEntity::new_invalid(),
                fx,
                "D_42".into(),
                dialog,
                window,
                cx,
            )
        });
        vcx.run_until_parked();

        // Empty required field fails local validation.
        let errs = vcx
            .read(|cx| view.read(cx).collect_and_validate(cx))
            .expect_err("empty reason must fail");
        assert!(errs.contains_key("reason"));

        // Value shorter than min_length fails local validation.
        vcx.update_window_entity(&view, |this, window, cx| {
            this.text_inputs["reason"].set_value("ab", window, cx);
        });
        let errs = vcx
            .read(|cx| view.read(cx).collect_and_validate(cx))
            .expect_err("short reason must fail");
        assert!(errs["reason"].contains("3"));

        // Valid value + external suggestion selection produces expected submission JSON.
        vcx.update_window_entity(&view, |this, window, cx| {
            this.text_inputs["reason"].set_value("maintenance", window, cx);
            let key = this.suggest_key("owner");
            this.apply_suggestions(&key, vec![("Alice".into(), "U_ALICE".into())], cx);
            assert_eq!(this.external_options.get("owner").map(Vec::len), Some(1));
            this.select_values.insert("owner".into(), "U_ALICE".into());
        });
        let sub = vcx
            .read(|cx| view.read(cx).collect_and_validate(cx))
            .expect("valid submission");
        assert_eq!(sub["reason"], "maintenance");
        assert_eq!(sub["owner"], "U_ALICE");

        // Server validation errors surface per-field and clear `submitting`.
        vcx.update_window_entity(&view, |this, window, cx| {
            this.submitting = true;
            this.apply_submit_result(
                "D_42",
                Ok(DialogSubmitResponse::ValidationErrors {
                    error_message: Some("Check inputs".into()),
                    errors: vec![LegacyDialogFieldError {
                        name: "reason".into(),
                        error: "Already snoozed".into(),
                    }],
                }),
                window,
                cx,
            );
            assert!(!this.submitting);
            assert_eq!(
                this.field_errors.get("reason").map(String::as_str),
                Some("Already snoozed")
            );
            assert_eq!(this.submit_error.as_deref(), Some("Check inputs"));
        });
    }

    #[gpui_kit::gpui::test]
    fn legacy_dialog_option_sources_max_length_external_search_and_submit_lifecycle_work(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use gpui_kit::component::WindowExt as _;
        use gpui_kit::{AppContext as _, Modifiers};
        use slackless_core::types::{LegacyDialogOption, LegacyDialogOptionGroup};
        use std::cell::RefCell;
        use std::rc::Rc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let dialog = LegacyDialog {
            title: "Incident".into(),
            submit_label: Some("Create".into()),
            notify_on_cancel: true,
            elements: vec![
                LegacyDialogElement {
                    kind: "text".into(),
                    label: "Note".into(),
                    name: "note".into(),
                    hint: Some("Max 5 chars".into()),
                    value: Some("hi".into()),
                    max_length: Some(5),
                    ..Default::default()
                },
                LegacyDialogElement {
                    kind: "textarea".into(),
                    label: "Details".into(),
                    name: "details".into(),
                    placeholder: Some("More context".into()),
                    optional: true,
                    ..Default::default()
                },
                LegacyDialogElement {
                    kind: "select".into(),
                    label: "Service".into(),
                    name: "ext".into(),
                    data_source: Some("external".into()),
                    min_query_length: Some(3),
                    optional: true,
                    ..Default::default()
                },
                LegacyDialogElement {
                    kind: "select".into(),
                    label: "Owner".into(),
                    name: "usr".into(),
                    data_source: Some("users".into()),
                    optional: true,
                    ..Default::default()
                },
                LegacyDialogElement {
                    kind: "select".into(),
                    label: "Channel".into(),
                    name: "ch".into(),
                    data_source: Some("channels".into()),
                    optional: true,
                    ..Default::default()
                },
                LegacyDialogElement {
                    kind: "select".into(),
                    label: "Conversation".into(),
                    name: "conv".into(),
                    data_source: Some("conversations".into()),
                    optional: true,
                    ..Default::default()
                },
                LegacyDialogElement {
                    kind: "select".into(),
                    label: "Severity".into(),
                    name: "grp".into(),
                    data_source: Some("static".into()),
                    option_groups: vec![LegacyDialogOptionGroup {
                        label: "Tier 1".into(),
                        options: vec![LegacyDialogOption {
                            label: "SEV1".into(),
                            value: "sev1".into(),
                        }],
                    }],
                    optional: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let slot: Rc<RefCell<Option<Entity<LegacyDialogView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let fx = fixtures.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| {
                LegacyDialogView::new(
                    WeakEntity::new_invalid(),
                    fx,
                    "D_INC".into(),
                    dialog,
                    window,
                    cx,
                )
            });
            *slot_in.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("LegacyDialogView");

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let v = view.read(cx);
            for ix in 3..=6 {
                let groups = v.select_option_groups(&v.dialog.elements[ix]);
                assert!(
                    groups.iter().any(|(_, opts)| !opts.is_empty()),
                    "data_source {:?} must produce options",
                    v.dialog.elements[ix].data_source
                );
            }
            assert_eq!(
                v.select_option_groups(&v.dialog.elements[6])[0]
                    .0
                    .as_deref(),
                Some("Tier 1")
            );

            // Exceeding max_length triggers validation error on submit; editing input clears field error.
            view.update(cx, |this, cx| {
                this.text_inputs["note"].set_value("toolong", window, cx);
                this.submit(window, cx);
                assert!(
                    this.field_errors
                        .get("note")
                        .is_some_and(|e| e.contains('5')),
                    "max_length violation must report limit: {:?}",
                    this.field_errors
                );
                assert!(this.submit_error.is_some());
            });
            let _ = window.draw(cx);
            let note_input = view.read(cx).text_inputs["note"].clone();
            note_input.set_value("ok", window, cx);
            note_input.focus_handle(cx).focus(window, cx);
            let _ = window.draw(cx);
        });
        vcx.simulate_input("!");
        vcx.run_until_parked();
        assert!(
            !view.read_with(vcx, |v, _| v.field_errors.contains_key("note")),
            "editing an errored input must clear its field error"
        );

        // External select search button enforces min_query_length, then loads sample suggestions.
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.external_queries["ext"].update(cx, |st, cx| st.set_value("ab", window, cx));
            });
            let _ = window.draw(cx);
        });
        let before_notif = vcx.update(|window, cx| window.notifications(cx).len());
        let search_pt = vcx
            .debug_bounds("ld-ext-go-2")
            .expect("ld-ext-go-2 search button")
            .center();
        vcx.simulate_click(search_pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(
            vcx.update(|window, cx| window.notifications(cx).len()) > before_notif,
            "too-short external query must notify user"
        );
        assert!(
            view.read_with(vcx, |v, _| !v.external_options.contains_key("ext")),
            "too-short query must not populate external_options"
        );

        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.external_queries["ext"]
                    .update(cx, |st, cx| st.set_value("deploy", window, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.simulate_click(search_pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(
            view.read_with(vcx, |v, _| v
                .external_options
                .get("ext")
                .is_some_and(|opts| !opts.is_empty())),
            "valid sample-mode external search must populate external_options"
        );

        // apply_submit_result (wrong id, Err, Accepted), sample submit, and notify_cancel_if_needed.
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.submitting = true;
                this.apply_submit_result("OTHER", Err("ignored".into()), window, cx);
                assert!(this.submitting);

                this.apply_submit_result("D_INC", Err("timeout".into()), window, cx);
                assert!(!this.submitting);
                assert_eq!(this.submit_error.as_deref(), Some("timeout"));

                this.apply_submit_result("D_INC", Ok(DialogSubmitResponse::Accepted), window, cx);
                assert!(this.completed);

                this.completed = false;
                this.submit(window, cx);
                assert!(this.completed);

                this.completed = false;
                this.notify_cancel_if_needed(cx);
                assert!(this.completed);
            });
        });
    }

    #[gpui_kit::gpui::test]
    fn legacy_dialog_conversations_data_source_includes_dms_and_mpims_while_channels_excludes_them(
        cx: &mut gpui::TestAppContext,
    ) {
        use slackless_core::types::User;

        cx.update(gpui_kit::init);
        let mut fx = crate::fixtures::load();
        let u_alice = UserId::from("U_ALICE_LD");
        let u_bob = UserId::from("U_BOB_LD");
        fx.users_mut().extend([
            User {
                id: u_alice.clone(),
                name: "alice".into(),
                real_name: Some("Alice".into()),
                ..Default::default()
            },
            User {
                id: u_bob.clone(),
                name: "bob".into(),
                real_name: Some("Bob".into()),
                ..Default::default()
            },
        ]);
        fx.channels = vec![
            Conversation {
                id: ChannelId::from("C_ACTIVE"),
                name: Some("engineering".into()),
                is_channel: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C_ARCHIVED"),
                name: Some("old-stuff".into()),
                is_channel: true,
                is_archived: true,
                ..Default::default()
            },
        ];
        fx.dms = vec![
            Conversation {
                id: ChannelId::from("D_ALICE"),
                is_im: true,
                user: Some(u_alice.clone()),
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("G_MPIM"),
                is_mpim: true,
                members: vec![u_alice, u_bob],
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("D_ARCHIVED"),
                is_im: true,
                is_archived: true,
                ..Default::default()
            },
        ];
        let conv_el = LegacyDialogElement {
            kind: "select".into(),
            label: "Conversation".into(),
            name: "conv".into(),
            data_source: Some("conversations".into()),
            ..Default::default()
        };
        let chan_el = LegacyDialogElement {
            kind: "select".into(),
            label: "Channel".into(),
            name: "ch".into(),
            data_source: Some("channels".into()),
            ..Default::default()
        };
        let dialog = LegacyDialog {
            title: "Pick target".into(),
            elements: vec![conv_el.clone(), chan_el.clone()],
            ..Default::default()
        };
        let fx = Arc::new(fx);
        let (view, vcx) = cx.add_window_view(move |window, cx| {
            LegacyDialogView::new(
                WeakEntity::new_invalid(),
                fx,
                "D_CONV".into(),
                dialog,
                window,
                cx,
            )
        });
        vcx.run_until_parked();

        vcx.read(|cx| {
            let v = view.read(cx);
            let conv_ids: Vec<String> = v
                .select_option_groups(&conv_el)
                .into_iter()
                .flat_map(|(_, opts)| opts.into_iter().map(|(_, id)| id))
                .collect();
            assert!(conv_ids.contains(&"C_ACTIVE".to_owned()));
            assert!(
                conv_ids.contains(&"D_ALICE".to_owned()),
                "conversations data_source must include 1:1 DMs: {conv_ids:?}"
            );
            assert!(
                conv_ids.contains(&"G_MPIM".to_owned()),
                "conversations data_source must include Group DMs (MPIMs): {conv_ids:?}"
            );
            assert!(!conv_ids.contains(&"C_ARCHIVED".to_owned()));
            assert!(!conv_ids.contains(&"D_ARCHIVED".to_owned()));

            let chan_ids: Vec<String> = v
                .select_option_groups(&chan_el)
                .into_iter()
                .flat_map(|(_, opts)| opts.into_iter().map(|(_, id)| id))
                .collect();
            assert_eq!(
                chan_ids,
                vec!["C_ACTIVE".to_owned()],
                "channels data_source must exclude DMs, MPIMs, and archived channels"
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn legacy_dialog_external_search_clears_loading_state_when_send_fails(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use gpui_kit::{AppContext as _, Modifiers};
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let dialog = LegacyDialog {
            title: "Lookup".into(),
            elements: vec![LegacyDialogElement {
                kind: "select".into(),
                label: "Service".into(),
                name: "ext".into(),
                data_source: Some("external".into()),
                optional: true,
                ..Default::default()
            }],
            ..Default::default()
        };

        let slot: Rc<RefCell<Option<Entity<LegacyDialogView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let fx = Arc::new(fx);
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| {
                LegacyDialogView::new(
                    WeakEntity::new_invalid(),
                    fx,
                    "D_EXT_FAIL".into(),
                    dialog,
                    window,
                    cx,
                )
            });
            *slot_in.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("LegacyDialogView");

        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.external_queries["ext"].update(cx, |st, cx| st.set_value("auth", window, cx));
            });
            let _ = window.draw(cx);
        });
        let search_pt = vcx
            .debug_bounds("ld-ext-go-0")
            .expect("ld-ext-go-0 search button")
            .center();
        vcx.simulate_click(search_pt, Modifiers::default());
        vcx.run_until_parked();

        vcx.read(|cx| {
            let v = view.read(cx);
            assert!(
                v.external_loading.is_empty(),
                "failed send() must clear external_loading so Search button does not stay stuck in Loading…"
            );
            assert!(
                v.submit_error.is_some(),
                "failed send() must report an error in submit_error"
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn legacy_dialog_closes_only_its_own_dialog_id_leaving_stacked_dialog_open(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;

        use gpui_kit::base::Root;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fx = Arc::new(crate::fixtures::load());
        let dialog = LegacyDialog {
            title: "Dialog A".into(),
            elements: Vec::new(),
            ..Default::default()
        };
        let slot: Rc<RefCell<Option<Entity<LegacyDialogView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| {
                LegacyDialogView::new(
                    WeakEntity::new_invalid(),
                    fx,
                    "D_STACK_A".into(),
                    dialog,
                    window,
                    cx,
                )
            });
            *slot_in.borrow_mut() = Some(view);
            let host = cx.new(|_| gpui::Empty);
            Root::new(host, window, cx)
        });
        let view = slot.borrow_mut().take().expect("LegacyDialogView");

        vcx.update(|window, cx| {
            // Open dialog A and store its returned DialogId on LegacyDialogView.
            let view_in_dialog = view.clone();
            let dialog_a = window.open_dialog(cx, move |dlg, _, _| {
                dlg.title("Dialog A")
                    .w(px(480.))
                    .child(view_in_dialog.clone())
            });
            view.update(cx, |v, _| v.window_dialog_id = Some(dialog_a));
            let _ = window.draw(cx);

            // Stack unrelated dialog B on top of dialog A.
            let dialog_b = window.open_dialog(cx, |dlg, _, _| dlg.title("Dialog B"));
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));

            // Closing dialog A via Accepted submit result closes only dialog A, leaving B open.
            view.update(cx, |v, cx| {
                v.apply_submit_result("D_STACK_A", Ok(DialogSubmitResponse::Accepted), window, cx);
                assert!(v.completed);
                assert!(v.window_dialog_id.is_none());
            });
            assert!(
                window.has_active_dialog(cx),
                "closing LegacyDialogView by DialogId must leave stacked dialog B open"
            );

            // Closing dialog B now leaves no active dialogs.
            window.close_dialog_by_id(dialog_b, cx);
            assert!(!window.has_active_dialog(cx));
        });
    }
}
