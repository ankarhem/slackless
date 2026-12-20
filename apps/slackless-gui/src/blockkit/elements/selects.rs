//! Block Kit single/multi select menus, conversation filters, checkboxes, and radio buttons.

use gpui_kit::component::Disableable as _;

use super::super::*;
use super::{action_base, dispatch_action, maybe_confirm};

/// Option source for Block Kit select and picker dropdowns.
///
/// Static/external options carry their small `(label, value)` list directly, while workspace
/// directories (`Users`, `Conversations`) and `TimeSlots` resolve only the currently selected
/// label(s) in O(1) while closed and build the full menu list lazily inside `.dropdown_menu`.
pub(in crate::blockkit) enum SelectOptions {
    Static(Vec<(String, String)>),
    Users(Arc<Fixtures>),
    Conversations {
        filter: Option<Json>,
        public_only: bool,
        fixtures: Arc<Fixtures>,
    },
    TimeSlots,
}

impl SelectOptions {
    pub(in crate::blockkit) fn resolve_single_label(&self, id: &str) -> Option<String> {
        match self {
            Self::Static(opts) => opts
                .iter()
                .find(|(_, option)| option == id)
                .map(|(label, _)| label.clone()),
            Self::Users(fixtures) => fixtures
                .user(&UserId::from(id))
                .map(|user| user.display_name().to_owned()),
            Self::Conversations { fixtures, .. } => fixtures
                .conversation(&ChannelId::from(id))
                .map(|ch| fixtures.conversation_label(ch)),
            Self::TimeSlots => Some(id.to_owned()),
        }
    }

    pub(in crate::blockkit) fn resolve_multi_labels(
        &self,
        selected: &HashSet<String>,
    ) -> Vec<String> {
        if selected.is_empty() {
            return Vec::new();
        }
        match self {
            Self::Static(opts) => opts
                .iter()
                .filter(|(_, value)| selected.contains(value))
                .map(|(label, _)| label.clone())
                .collect(),
            Self::Users(fixtures) => {
                let mut labels: Vec<String> = selected
                    .iter()
                    .filter_map(|id| {
                        fixtures
                            .user(&UserId::from(id.as_str()))
                            .map(|user| user.display_name().to_owned())
                    })
                    .collect();
                labels.sort();
                labels
            }
            Self::Conversations { fixtures, .. } => {
                let mut labels: Vec<String> = selected
                    .iter()
                    .filter_map(|id| {
                        fixtures
                            .conversation(&ChannelId::from(id.as_str()))
                            .map(|ch| fixtures.conversation_label(ch))
                    })
                    .collect();
                labels.sort();
                labels
            }
            Self::TimeSlots => {
                let mut labels: Vec<String> = selected.iter().cloned().collect();
                labels.sort();
                labels
            }
        }
    }

    pub(in crate::blockkit) fn menu_options(&self) -> Vec<(String, String)> {
        match self {
            Self::Static(opts) => opts.clone(),
            Self::Users(fixtures) => super::selectable_users(fixtures),
            Self::Conversations {
                filter,
                public_only,
                fixtures,
            } => filtered_conversations_with_filter(filter.as_ref(), *public_only, fixtures),
            Self::TimeSlots => super::timepicker_slots(),
        }
    }
}

/// Parameters for [`dropdown`].
pub(in crate::blockkit) struct DropdownSpec {
    pub(in crate::blockkit) key: String,
    pub(in crate::blockkit) block_id: String,
    pub(in crate::blockkit) label: String,
    pub(in crate::blockkit) icon: Option<IconName>,
    pub(in crate::blockkit) options: SelectOptions,
    pub(in crate::blockkit) selected: Option<String>,
    pub(in crate::blockkit) confirm: Option<Json>,
    pub(in crate::blockkit) kit: Option<Entity<BlockKitState>>,
    pub(in crate::blockkit) on_action: Option<actions::ActionHandler>,
    pub(in crate::blockkit) attachment: Option<i64>,
}

/// Async `external_select` / `multi_external_select` control (`F-COLLAB-604`, `F-COLLAB-786`):
/// renders an inline query box (when prepared) + Load/Search trigger invoking `blocks.suggestions`
/// while honoring `min_query_length`, merging initial options with loaded suggestions.
pub(in crate::blockkit) fn external_select(
    element: &Json,
    block: &Json,
    key: String,
    kcx: &KitCx,
    cx: &App,
) -> AnyElement {
    let mut opts = options(element);
    let push_initial = |opts: &mut Vec<(String, String)>, opt: &Json| {
        if let (Some(text), Some(val)) = (text_of(&opt["text"]), opt["value"].as_str())
            && !opts.iter().any(|(_, v)| v == val)
        {
            opts.push((text.to_owned(), val.to_owned()));
        }
    };
    if element["initial_option"].is_object() {
        push_initial(&mut opts, &element["initial_option"]);
    }
    if let Some(arr) = element["initial_options"].as_array() {
        for opt in arr {
            push_initial(&mut opts, opt);
        }
    }

    let (loaded, is_loading, last_query, query_input) = match kcx.kit {
        Some(kit) => {
            let state = kit.read(cx);
            (
                state.suggestions.get(&key).cloned(),
                state.suggestions_loading.contains(&key),
                state.suggestion_last_query.get(&key).cloned(),
                state.suggestion_queries.get(&key).cloned(),
            )
        }
        None => (None, false, None, None),
    };
    if let Some(live) = loaded {
        for (text, val) in live {
            if !opts.iter().any(|(_, v)| v == &val) {
                opts.push((text, val));
            }
        }
    }

    let action_id = element["action_id"].as_str().unwrap_or_default().to_owned();
    let block_id = block["block_id"].as_str().unwrap_or_default().to_owned();
    let min_query_length = element["min_query_length"].as_u64().unwrap_or(0) as usize;
    let on_suggest = kcx.on_suggest.clone();
    let kit_for_fetch = kcx.kit.cloned();
    let attachment = kcx.attachment;

    let select_el = select(
        element,
        block,
        key.clone(),
        SelectOptions::Static(opts),
        kcx,
        cx,
    );
    let Some(on_suggest) = on_suggest else {
        return select_el;
    };

    let has_query = query_input.is_some();
    let current_query = query_input
        .as_ref()
        .map(|q| q.read(cx).value().trim().to_owned())
        .unwrap_or_default();
    // Only disable the button while the exact same query is still in flight; editing the query
    // lets the user supersede a slow request, and stale out-of-order responses are dropped.
    let same_query_in_flight = is_loading
        && last_query
            .as_deref()
            .is_none_or(|prev| prev == current_query);
    let fetch_label = if same_query_in_flight {
        "Loading\u{2026}"
    } else if has_query {
        "Search"
    } else {
        "Load options"
    };
    let query_for_btn = query_input.clone();
    let key_for_btn = key.clone();
    let action_for_btn = action_id.clone();
    let block_for_btn = block_id.clone();
    let fetch_btn = Button::new(SharedString::from(format!("bk-ext-load-{key}")))
        .debug_selector(|| format!("bk-ext-load-{key}"))
        .outline()
        .with_size(Size::Small)
        .icon(IconName::Search)
        .label(fetch_label)
        .disabled(same_query_in_flight)
        .when(same_query_in_flight, |b| {
            b.on_mouse_down(gpui_kit::gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
        })
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let value = query_for_btn
                .as_ref()
                .map(|q| q.read(cx).value().trim().to_owned())
                .unwrap_or_default();
            if min_query_length > 0 && value.chars().count() < min_query_length {
                actions::notify(
                    "Query too short",
                    format!("Type at least {min_query_length} characters to search options."),
                    window,
                    cx,
                );
                return;
            }
            let request_key = if let Some(kit) = &kit_for_fetch {
                let Some(seq_key) = kit.update(cx, |state, cx| {
                    let req = state.begin_suggestion_request(&key_for_btn, &value);
                    if req.is_some() {
                        cx.notify();
                    }
                    req
                }) else {
                    return;
                };
                seq_key
            } else {
                key_for_btn.clone()
            };
            on_suggest(
                SuggestRequest {
                    key: request_key,
                    action_id: action_for_btn.clone(),
                    block_id: block_for_btn.clone(),
                    value,
                    attachment,
                    legacy_attachment: None,
                },
                cx,
            );
        });

    if let Some(query) = query_input {
        v_flex()
            .w_full()
            .gap_1p5()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_1p5()
                    .child(
                        crate::ui::forms::single_line_input_box(&query, cx)
                            .id(SharedString::from(format!("bk-ext-query-{key}")))
                            .debug_selector(|| format!("bk-ext-query-{key}"))
                            .flex_1()
                            .min_w_0()
                            .on_mouse_down(gpui_kit::gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(|_, _, cx| cx.stop_propagation()),
                    )
                    .child(fetch_btn),
            )
            .child(select_el)
            .into_any_element()
    } else {
        h_flex()
            .items_center()
            .gap_1p5()
            .child(select_el)
            .child(fetch_btn)
            .into_any_element()
    }
}

fn multi_initial_values(element: &Json) -> HashSet<String> {
    element["initial_options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o["value"].as_str().map(str::to_owned))
        .chain(
            element["initial_users"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned)),
        )
        .chain(
            element["initial_conversations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned)),
        )
        .chain(
            element["initial_channels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned)),
        )
        .collect()
}

fn single_initial_value(element: &Json) -> Option<String> {
    element["initial_option"]["value"]
        .as_str()
        .or_else(|| element["initial_user"].as_str())
        .or_else(|| element["initial_conversation"].as_str())
        .or_else(|| element["initial_channel"].as_str())
        .map(str::to_owned)
}

fn format_multi_label(selected_labels: &[String], placeholder: String) -> String {
    match selected_labels.len() {
        0 => placeholder,
        1 => selected_labels[0].clone(),
        2 => format!("{}, {}", selected_labels[0], selected_labels[1]),
        n => format!("{}, +{} more", selected_labels[0], n - 1),
    }
}

#[cfg(test)]
pub(in crate::blockkit) fn select_button_label(
    element: &Json,
    key: &str,
    options: &SelectOptions,
    kcx: &KitCx,
    cx: &App,
) -> String {
    let placeholder = plain_label(
        text_of(&element["placeholder"]).unwrap_or("Select an item"),
        cx,
    );
    if element["type"]
        .as_str()
        .unwrap_or_default()
        .starts_with("multi_")
    {
        let selected_set = kcx
            .kit
            .and_then(|kit| kit.read(cx).checked.get(key).cloned())
            .unwrap_or_else(|| multi_initial_values(element));
        let selected_labels = options.resolve_multi_labels(&selected_set);
        format_multi_label(&selected_labels, placeholder)
    } else {
        let selected = choice(kcx, key, cx).or_else(|| single_initial_value(element));
        selected
            .as_deref()
            .and_then(|value| options.resolve_single_label(value))
            .unwrap_or(placeholder)
    }
}

/// A select menu: supports both single-select and real multi-select (`multi_*_select`,
/// `F-COLLAB-775`), opening a checked option list and dispatching live `blocks.actions` with
/// Slack's wire selection fields.
pub(in crate::blockkit) fn select(
    element: &Json,
    block: &Json,
    key: String,
    options: SelectOptions,
    kcx: &KitCx,
    cx: &App,
) -> AnyElement {
    let kind = element["type"].as_str().unwrap_or_default().to_owned();
    let is_multi = kind.starts_with("multi_");
    let placeholder = plain_label(
        text_of(&element["placeholder"]).unwrap_or("Select an item"),
        cx,
    );
    let base = action_base(element, block);
    let block_id = resolve_block_id(Some(block), element, &key, kcx.ts);
    let confirm = element.get("confirm").filter(|v| v.is_object()).cloned();

    if is_multi {
        let initial = multi_initial_values(element);
        let selected_set = kcx
            .kit
            .and_then(|kit| kit.read(cx).checked.get(&key).cloned())
            .unwrap_or_else(|| initial.clone());
        let selected_labels = options.resolve_multi_labels(&selected_set);
        let label = format_multi_label(&selected_labels, placeholder);
        let (kit, on_action, attachment) =
            (kcx.kit.cloned(), kcx.on_action.clone(), kcx.attachment);
        return Button::new(SharedString::from(format!("bk-{key}")))
            .debug_selector(|| format!("bk-{key}"))
            .outline()
            .with_size(Size::Small)
            .label(label)
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, _| {
                let resolved = Rc::new(options.menu_options());
                for (text, value) in resolved.iter() {
                    let is_on = selected_set.contains(value);
                    let (kit, key, block_id, value, text_s) = (
                        kit.clone(),
                        key.clone(),
                        block_id.clone(),
                        value.clone(),
                        text.clone(),
                    );
                    let (initial, base, kind, all_opts, on_action, confirm) = (
                        initial.clone(),
                        base.clone(),
                        kind.clone(),
                        Rc::clone(&resolved),
                        on_action.clone(),
                        confirm.clone(),
                    );
                    menu = menu.item(PopupMenuItem::new(text.clone()).checked(is_on).on_click(
                        move |_, window, cx| {
                            cx.stop_propagation();
                            let (kit, key, block_id, value, text_s) = (
                                kit.clone(),
                                key.clone(),
                                block_id.clone(),
                                value.clone(),
                                text_s.clone(),
                            );
                            let (initial, base, kind, all_opts, on_action) = (
                                initial.clone(),
                                base.clone(),
                                kind.clone(),
                                Rc::clone(&all_opts),
                                on_action.clone(),
                            );
                            maybe_confirm(confirm.as_ref(), window, cx, move |window, cx| {
                                let next_set = if let Some(kit) = &kit {
                                    kit.update(cx, |state, cx| {
                                        let set = state
                                            .checked
                                            .entry(key.clone())
                                            .or_insert_with(|| initial.clone());
                                        if !set.insert(value.clone()) {
                                            set.remove(&value);
                                        }
                                        let next = set.clone();
                                        state.clear_block_error(&block_id);
                                        cx.notify();
                                        next
                                    })
                                } else {
                                    let mut set = initial.clone();
                                    if !set.insert(value.clone()) {
                                        set.remove(&value);
                                    }
                                    set
                                };
                                let mut payload = base.clone();
                                let ordered: Vec<(&str, &str)> = all_opts
                                    .iter()
                                    .filter(|(_, v)| next_set.contains(v))
                                    .map(|(t, v)| (t.as_str(), v.as_str()))
                                    .collect();
                                match kind.as_str() {
                                    "multi_users_select" => {
                                        payload["selected_users"] = Json::Array(
                                            ordered.iter().map(|(_, v)| (*v).into()).collect(),
                                        );
                                    }
                                    "multi_conversations_select" => {
                                        payload["selected_conversations"] = Json::Array(
                                            ordered.iter().map(|(_, v)| (*v).into()).collect(),
                                        );
                                    }
                                    "multi_channels_select" => {
                                        payload["selected_channels"] = Json::Array(
                                            ordered.iter().map(|(_, v)| (*v).into()).collect(),
                                        );
                                    }
                                    _ => {
                                        payload["selected_options"] = Json::Array(
                                            ordered
                                                .iter()
                                                .map(|(t, v)| {
                                                    serde_json::json!({
                                                        "text": { "type": "plain_text", "text": t },
                                                        "value": v,
                                                    })
                                                })
                                                .collect(),
                                        );
                                    }
                                }
                                let verb = if next_set.contains(&value) {
                                    "selected"
                                } else {
                                    "removed"
                                };
                                dispatch_action(
                                    payload,
                                    on_action.as_ref(),
                                    attachment,
                                    &key,
                                    &format!("{verb} \u{201C}{text_s}\u{201D}"),
                                    window,
                                    cx,
                                );
                            });
                        },
                    ));
                }
                menu
            })
            .into_any_element();
    }

    let selected = choice(kcx, &key, cx).or_else(|| single_initial_value(element));
    let label = selected
        .as_deref()
        .and_then(|value| options.resolve_single_label(value))
        .unwrap_or(placeholder);
    dropdown(
        DropdownSpec {
            key,
            block_id,
            label,
            icon: None,
            options,
            selected,
            confirm,
            kit: kcx.kit.cloned(),
            on_action: kcx.on_action.clone(),
            attachment: kcx.attachment,
        },
        move |text, value| {
            let mut action = base.clone();
            match kind.as_str() {
                "users_select" => action["selected_user"] = value.into(),
                "conversations_select" => action["selected_conversation"] = value.into(),
                "channels_select" => action["selected_channel"] = value.into(),
                _ => {
                    action["selected_option"] = serde_json::json!({
                        "text": { "type": "plain_text", "text": text },
                        "value": value,
                    });
                }
            }
            action
        },
    )
    .into_any_element()
}

pub(in crate::blockkit) fn dropdown(
    spec: DropdownSpec,
    build_action: impl Fn(&str, &str) -> Json + 'static,
) -> impl IntoElement {
    let DropdownSpec {
        key,
        block_id,
        label,
        icon,
        options,
        selected,
        confirm,
        kit,
        on_action,
        attachment,
    } = spec;
    let build_action = std::rc::Rc::new(build_action);
    Button::new(SharedString::from(format!("bk-{key}")))
        .debug_selector(|| format!("bk-{key}"))
        .outline()
        .with_size(Size::Small)
        .when_some(icon, |button, icon| button.icon(icon))
        .label(label)
        .dropdown_caret(true)
        .dropdown_menu(move |mut menu, _, _| {
            let resolved = options.menu_options();
            for (text, value) in resolved {
                let (kit, key, block_id, value, text_s) = (
                    kit.clone(),
                    key.clone(),
                    block_id.clone(),
                    value,
                    text.clone(),
                );
                let (on_action, build, confirm) =
                    (on_action.clone(), build_action.clone(), confirm.clone());
                let detail = format!("selected \u{201C}{text}\u{201D}");
                menu = menu.item(
                    PopupMenuItem::new(text)
                        .checked(selected.as_ref() == Some(&value))
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            let (kit, key, block_id, value, text_s) = (
                                kit.clone(),
                                key.clone(),
                                block_id.clone(),
                                value.clone(),
                                text_s.clone(),
                            );
                            let (on_action, build, detail) =
                                (on_action.clone(), build.clone(), detail.clone());
                            maybe_confirm(confirm.as_ref(), window, cx, move |window, cx| {
                                set_choice_for_block(kit.as_ref(), &key, &block_id, &value, cx);
                                let payload = build(&text_s, &value);
                                dispatch_action(
                                    payload,
                                    on_action.as_ref(),
                                    attachment,
                                    &key,
                                    &detail,
                                    window,
                                    cx,
                                );
                            });
                        }),
                );
            }
            menu
        })
}

/// Option item metadata preserving `text` (honoring `plain_text` vs `mrkdwn`, `F-COLLAB-760`)
/// and optional `description` subtext (`F-COLLAB-759`).
pub(in crate::blockkit) struct RichOption {
    pub(in crate::blockkit) label: String,
    pub(in crate::blockkit) value: String,
    pub(in crate::blockkit) text_obj: Json,
    pub(in crate::blockkit) description: Option<Json>,
}

pub(in crate::blockkit) fn rich_options(element: &Json) -> Vec<RichOption> {
    element["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|option| {
            let label = text_of(&option["text"])?.to_owned();
            let value = option["value"].as_str()?.to_owned();
            let description = option
                .get("description")
                .filter(|d| d.is_object() && text_of(d).is_some())
                .cloned();
            Some(RichOption {
                label,
                value,
                text_obj: option["text"].clone(),
                description,
            })
        })
        .collect()
}

pub(in crate::blockkit) fn checkboxes(
    element: &Json,
    block: &Json,
    key: String,
    kcx: &KitCx,
    cx: &App,
) -> Div {
    let initial: HashSet<String> = element["initial_options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|option| option["value"].as_str().map(str::to_owned))
        .collect();
    let checked = kcx
        .kit
        .and_then(|kit| kit.read(cx).checked.get(&key).cloned())
        .unwrap_or_else(|| initial.clone());
    let base = action_base(element, block);
    let block_id = resolve_block_id(Some(block), element, &key, kcx.ts);
    let confirm = element.get("confirm").filter(|v| v.is_object()).cloned();
    let all_options = Rc::new(options(element));
    let rich = rich_options(element);
    v_flex().gap_1p5().children(rich.into_iter().map(|opt| {
        let RichOption {
            label: text,
            value,
            text_obj,
            description,
        } = opt;
        let is_checked = checked.contains(&value);
        let (kit, key, block_id, initial, confirm) = (
            kcx.kit.cloned(),
            key.clone(),
            block_id.clone(),
            initial.clone(),
            confirm.clone(),
        );
        let (on_action, attachment, base, opts) = (
            kcx.on_action.clone(),
            kcx.attachment,
            base.clone(),
            Rc::clone(&all_options),
        );
        let desc_el = description
            .as_ref()
            .and_then(|d| text_object(d, kcx, true, cx));
        let rich_label = (text_obj["type"].as_str() == Some("mrkdwn"))
            .then(|| text_object(&text_obj, kcx, false, cx))
            .flatten();
        let cb = Checkbox::new(SharedString::from(format!("bk-{key}-{value}")))
            .debug_selector(|| format!("bk-{key}-{value}"))
            .when(rich_label.is_none(), |c| c.label(plain_label(&text, cx)))
            .checked(is_checked)
            .on_click(move |now: &bool, window, cx| {
                cx.stop_propagation();
                let now = *now;
                let (kit, key, block_id, initial, value, text) = (
                    kit.clone(),
                    key.clone(),
                    block_id.clone(),
                    initial.clone(),
                    value.clone(),
                    text.clone(),
                );
                let (on_action, base, opts) = (on_action.clone(), base.clone(), Rc::clone(&opts));
                maybe_confirm(confirm.as_ref(), window, cx, move |window, cx| {
                    let selected_set = if let Some(kit) = &kit {
                        kit.update(cx, |state, cx| {
                            let set = state
                                .checked
                                .entry(key.clone())
                                .or_insert_with(|| initial.clone());
                            if now {
                                set.insert(value.clone());
                            } else {
                                set.remove(&value);
                            }
                            let next = set.clone();
                            state.clear_block_error(&block_id);
                            cx.notify();
                            next
                        })
                    } else {
                        let mut set = initial.clone();
                        if now {
                            set.insert(value.clone());
                        } else {
                            set.remove(&value);
                        }
                        set
                    };
                    let mut payload = base.clone();
                    payload["selected_options"] = Json::Array(
                        opts.iter()
                            .filter(|(_, v)| selected_set.contains(v))
                            .map(|(t, v)| {
                                serde_json::json!({
                                    "text": { "type": "plain_text", "text": t },
                                    "value": v,
                                })
                            })
                            .collect(),
                    );
                    let verb = if now { "checked" } else { "unchecked" };
                    dispatch_action(
                        payload,
                        on_action.as_ref(),
                        attachment,
                        &key,
                        &format!("{verb} \u{201C}{text}\u{201D}"),
                        window,
                        cx,
                    );
                });
            });
        v_flex()
            .gap_0p5()
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(cb)
                    .children(rich_label),
            )
            .when_some(desc_el, |col, desc| {
                col.child(
                    div()
                        .pl(px(22.))
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(desc),
                )
            })
    }))
}

pub(in crate::blockkit) fn radios(
    element: &Json,
    block: &Json,
    key: String,
    kcx: &KitCx,
    cx: &App,
) -> Div {
    let selected = choice(kcx, &key, cx).or_else(|| {
        element["initial_option"]["value"]
            .as_str()
            .map(str::to_owned)
    });
    let base = action_base(element, block);
    let block_id = resolve_block_id(Some(block), element, &key, kcx.ts);
    let confirm = element.get("confirm").filter(|v| v.is_object()).cloned();
    v_flex()
        .gap_1p5()
        .children(rich_options(element).into_iter().map(|opt| {
            let RichOption {
                label: text,
                value,
                text_obj,
                description,
            } = opt;
            let checked = selected.as_ref() == Some(&value);
            let (kit, key, block_id, base, on_action, attachment, confirm) = (
                kcx.kit.cloned(),
                key.clone(),
                block_id.clone(),
                base.clone(),
                kcx.on_action.clone(),
                kcx.attachment,
                confirm.clone(),
            );
            let desc_el = description
                .as_ref()
                .and_then(|d| text_object(d, kcx, true, cx));
            let rich_label = (text_obj["type"].as_str() == Some("mrkdwn"))
                .then(|| text_object(&text_obj, kcx, false, cx))
                .flatten();
            let radio_row_id = SharedString::from(format!("bk-radio-row-{key}-{value}"));
            let r = Radio::new(SharedString::from(format!("bk-{key}-{value}")))
                .debug_selector(|| format!("bk-{key}-{value}"))
                .when(rich_label.is_none(), |rad| {
                    rad.label(plain_label(&text, cx))
                })
                .checked(checked)
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    let (kit, key, block_id, value, text, base, on_action) = (
                        kit.clone(),
                        key.clone(),
                        block_id.clone(),
                        value.clone(),
                        text.clone(),
                        base.clone(),
                        on_action.clone(),
                    );
                    maybe_confirm(confirm.as_ref(), window, cx, move |window, cx| {
                        set_choice_for_block(kit.as_ref(), &key, &block_id, &value, cx);
                        let mut payload = base.clone();
                        payload["selected_option"] = serde_json::json!({
                            "text": { "type": "plain_text", "text": text },
                            "value": value,
                        });
                        dispatch_action(
                            payload,
                            on_action.as_ref(),
                            attachment,
                            &key,
                            &format!("chose \u{201C}{text}\u{201D}"),
                            window,
                            cx,
                        );
                    });
                });
            v_flex()
                .gap_0p5()
                .child(
                    h_flex()
                        .id(radio_row_id)
                        .items_center()
                        .gap_1p5()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(r)
                        .children(rich_label),
                )
                .when_some(desc_el, |col, desc| {
                    col.child(
                        div()
                            .pl(px(22.))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(desc),
                    )
                })
        }))
}

/// Filter workspace conversations according to Slack's `conversations_select` / `channels_select`
/// `filter` object (`include`, `exclude_external_shared_channels`, `exclude_bot_users`, `F-COLLAB-763`).
pub(in crate::blockkit) fn filtered_conversations(
    element: &Json,
    kind: &str,
    fixtures: &Fixtures,
) -> Vec<(String, String)> {
    filtered_conversations_with_filter(
        element.get("filter").filter(|v| v.is_object()),
        matches!(kind, "channels_select" | "multi_channels_select"),
        fixtures,
    )
}

fn filtered_conversations_with_filter(
    filter: Option<&Json>,
    public_only: bool,
    fixtures: &Fixtures,
) -> Vec<(String, String)> {
    let include: Option<Vec<&str>> = filter
        .and_then(|f| f["include"].as_array())
        .map(|arr| arr.iter().filter_map(Json::as_str).collect());
    let exclude_ext = filter
        .and_then(|f| f["exclude_external_shared_channels"].as_bool())
        .unwrap_or(false);
    let exclude_bots = filter
        .and_then(|f| f["exclude_bot_users"].as_bool())
        .unwrap_or(false);

    let mut seen: HashSet<&ChannelId> = HashSet::new();
    fixtures
        .channels
        .iter()
        .chain(fixtures.dms.iter())
        .filter(|ch| seen.insert(&ch.id))
        .filter(|ch| {
            if public_only && (!ch.is_channel || ch.is_private || ch.is_im || ch.is_mpim) {
                return false;
            }
            if exclude_ext && (ch.is_ext_shared || ch.is_shared) {
                return false;
            }
            if exclude_bots
                && ch.is_im
                && let Some(uid) = ch.user.as_ref()
                && fixtures
                    .user(uid)
                    .is_some_and(|u| u.is_bot || u.is_app_user)
            {
                return false;
            }
            if let Some(inc) = &include
                && !inc.is_empty()
            {
                let tag = if ch.is_im {
                    "im"
                } else if ch.is_mpim {
                    "mpim"
                } else if ch.is_private || ch.is_group {
                    "private"
                } else {
                    "public"
                };
                if !inc.contains(&tag) {
                    return false;
                }
            }
            true
        })
        .map(|channel| (fixtures.conversation_label(channel), channel.id.to_string()))
        .collect()
}
