//! Preferences > Appearance & Themes section view.

use super::*;

#[derive(Default)]
struct CustomHexErrorState {
    errors: std::collections::HashMap<gpui_kit::gpui::EntityId, &'static str>,
}

impl gpui_kit::gpui::Global for CustomHexErrorState {}

fn custom_hex_error(id: gpui_kit::gpui::EntityId, cx: &App) -> Option<&'static str> {
    cx.try_global::<CustomHexErrorState>()
        .and_then(|state| state.errors.get(&id).copied())
}

fn set_custom_hex_error(id: gpui_kit::gpui::EntityId, error: Option<&'static str>, cx: &mut App) {
    let errors = &mut cx.default_global::<CustomHexErrorState>().errors;
    if let Some(msg) = error {
        errors.insert(id, msg);
    } else {
        errors.remove(&id);
    }
}

impl Preferences {
    pub(super) fn appearance(&mut self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let (border, ring, is_dark) = (theme.border, theme.ring, theme.mode.is_dark());
        // Slack's Color Mode: three equal buttons in a row, icon beside the label, the chosen
        // one ringed in the accent.
        let mode = self.settings.mode;
        let modes = h_flex().gap_2().children(
            [
                (AppearanceMode::Light, "Light", IconName::Sun),
                (AppearanceMode::Dark, "Dark", IconName::Moon),
                (AppearanceMode::System, "System", IconName::Monitor),
            ]
            .into_iter()
            .enumerate()
            .map(|(ix, (choice, label, icon))| {
                let on = choice == mode;
                h_flex()
                    .id(("appearance-mode", ix))
                    .flex_1()
                    .h(px(38.))
                    .justify_center()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .border_1()
                    .border_color(if on { ring } else { border })
                    .when(on, |button| button.shadow_xs())
                    .child(Icon::new(icon).size(px(16.)))
                    .child(div().text_sm().child(label))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings.mode = choice;
                        this.changed(cx);
                    }))
            }),
        );

        let palette = self.settings.palette;
        let named =
            div()
                .flex()
                .flex_wrap()
                .gap_3()
                .children(Palette::NAMED.iter().enumerate().map(|(ix, &choice)| {
                    let (side, accent) = choice.swatch(is_dark);
                    self.swatch_card(
                        ("palette", ix),
                        choice.name(),
                        side,
                        accent,
                        choice == palette,
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings.palette = choice;
                        this.changed(cx);
                    }))
                }));

        let (custom_sidebar, custom_accent) = match palette {
            Palette::Custom { sidebar, accent } => (Some(sidebar), Some(accent)),
            _ => (None, None),
        };
        let swatch_row = |kind: &'static str,
                          colors: &'static [u32],
                          current: Option<usize>,
                          cx: &mut Context<Self>| {
            h_flex()
                .gap_2()
                .children(colors.iter().enumerate().map(move |(ix, &hex)| {
                    let on = current == Some(ix);
                    div()
                        .id(ElementId::NamedInteger(kind.into(), ix as u64))
                        .size(px(28.))
                        .rounded_md()
                        .cursor_pointer()
                        .bg(theme::swatch_color(hex))
                        .border_2()
                        .border_color(if on { ring } else { border })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let (sidebar, accent) = match this.settings.palette {
                                Palette::Custom { sidebar, accent } => (sidebar, accent),
                                _ => (0, 0),
                            };
                            this.settings.palette = if kind == "custom-sidebar" {
                                Palette::Custom {
                                    sidebar: ix,
                                    accent,
                                }
                            } else {
                                Palette::Custom {
                                    sidebar,
                                    accent: ix,
                                }
                            };
                            this.changed(cx);
                        }))
                }))
        };
        let m = self.metrics();
        let custom_hex_row = {
            let entity_id = cx.entity_id();
            let input_border = cx.theme().input;
            let danger = cx.theme().danger;
            let mono = cx.theme().mono_font_family.clone();
            let sb_preview = theme::parse_hex_rgb(&self.custom_sidebar_hex.read(cx).value())
                .map(theme::swatch_color);
            let ac_preview = theme::parse_hex_rgb(&self.custom_accent_hex.read(cx).value())
                .map(theme::swatch_color);
            if sb_preview.is_some()
                && ac_preview.is_some()
                && custom_hex_error(entity_id, cx).is_some()
            {
                set_custom_hex_error(entity_id, None, cx);
            }
            let hex_error = custom_hex_error(entity_id, cx);
            let hex_box = |state: &Entity<InputState>,
                           preview: Option<gpui_kit::gpui::Hsla>,
                           swatch_selector: &'static str| {
                let box_border = if hex_error.is_some() && preview.is_none() {
                    danger
                } else {
                    input_border
                };
                h_flex()
                    .items_center()
                    .gap_1()
                    .pl_2p5()
                    .pr_1()
                    .w(px(148.))
                    .h(m.height)
                    .rounded_md()
                    .border_1()
                    .border_color(box_border)
                    .when_some(preview, |row, col| {
                        row.child(
                            div()
                                .debug_selector(move || swatch_selector.to_owned())
                                .flex_none()
                                .size(px(14.))
                                .rounded_xs()
                                .bg(col)
                                .border_1()
                                .border_color(border),
                        )
                    })
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(state)
                                .with_size(m.input_size)
                                .font_family(mono.clone())
                                .text_xs()
                                .appearance(false)
                                .bordered(false),
                        ),
                    )
            };
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(hex_box(
                            &self.custom_sidebar_hex,
                            sb_preview,
                            "custom-sidebar-hex-swatch",
                        ))
                        .child(hex_box(
                            &self.custom_accent_hex,
                            ac_preview,
                            "custom-accent-hex-swatch",
                        ))
                        .child(
                            self.btn(Button::new("custom-hex-apply").outline().label("Apply hex"))
                                .debug_selector(|| "custom-hex-apply".to_owned())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let sb = theme::parse_hex_rgb(
                                        &this.custom_sidebar_hex.read(cx).value(),
                                    );
                                    let ac = theme::parse_hex_rgb(
                                        &this.custom_accent_hex.read(cx).value(),
                                    );
                                    let id = cx.entity_id();
                                    match (sb, ac) {
                                        (Some(sidebar), Some(accent)) => {
                                            set_custom_hex_error(id, None, cx);
                                            this.settings.palette =
                                                Palette::CustomHex { sidebar, accent };
                                            this.changed(cx);
                                        }
                                        (None, None) => {
                                            set_custom_hex_error(
                                                id,
                                                Some("Enter valid 6-digit hex colors (e.g. #3F0E40 and #1164A3)."),
                                                cx,
                                            );
                                            cx.notify();
                                        }
                                        (None, Some(_)) => {
                                            set_custom_hex_error(
                                                id,
                                                Some("Sidebar color must be a valid 6-digit hex value (e.g. #3F0E40)."),
                                                cx,
                                            );
                                            cx.notify();
                                        }
                                        (Some(_), None) => {
                                            set_custom_hex_error(
                                                id,
                                                Some("Accent color must be a valid 6-digit hex value (e.g. #1164A3)."),
                                                cx,
                                            );
                                            cx.notify();
                                        }
                                    }
                                })),
                        ),
                )
                .when_some(hex_error, |col, msg| {
                    col.child(
                        div()
                            .debug_selector(|| "custom-hex-error".to_owned())
                            .text_xs()
                            .text_color(danger)
                            .child(msg),
                    )
                })
        };
        let slack_theme_row = {
            v_flex().gap_2().child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        text_input_box_for(&self.slack_theme_import, true, true, m, cx)
                            .flex_1()
                            .min_w_0()
                            .max_w(px(420.)),
                    )
                    .child(
                        self.btn(Button::new("slack-theme-import").outline().label("Import"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                let raw = this.slack_theme_import.read(cx).value().to_string();
                                if let Some((sidebar, accent)) =
                                    theme::parse_slack_theme_string(&raw)
                                {
                                    set_custom_hex_error(cx.entity_id(), None, cx);
                                    this.settings.palette = Palette::CustomHex { sidebar, accent };
                                    this.custom_sidebar_hex.update(cx, |s, cx| {
                                        s.set_value(theme::format_hex_rgb(sidebar), window, cx)
                                    });
                                    this.custom_accent_hex.update(cx, |s, cx| {
                                        s.set_value(theme::format_hex_rgb(accent), window, cx)
                                    });
                                    this.changed(cx);
                                    crate::actions::notify(
                                        "Theme imported",
                                        "Applied Slack theme colors.",
                                        window,
                                        cx,
                                    );
                                } else {
                                    crate::actions::notify(
                                        "Invalid theme string",
                                        "Paste comma-separated #RRGGBB hex values from Slack.",
                                        window,
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        self.btn(
                            Button::new("slack-theme-copy")
                                .outline()
                                .icon(IconName::Copy)
                                .label("Copy theme")
                                .tooltip("Copy Slack-compatible comma-separated hex theme string"),
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                let exported = theme::format_slack_theme_string(
                                    this.settings.palette,
                                    is_dark,
                                );
                                cx.write_to_clipboard(gpui_kit::gpui::ClipboardItem::new_string(
                                    exported.clone(),
                                ));
                                crate::actions::notify("Slack theme copied", exported, window, cx);
                            },
                        )),
                    ),
            )
        };
        let simplified = self.checkbox(
            "appearance-simplified",
            "Simplified layout (hide workspace rail and extra chrome)",
            |s| &mut s.simplified_layout,
            cx,
        );
        let custom = v_flex()
            .gap_3()
            .child(self.labeled(
                "Sidebar",
                swatch_row("custom-sidebar", &CUSTOM_SIDEBARS, custom_sidebar, cx),
            ))
            .child(self.labeled(
                "Accent",
                swatch_row("custom-accent", &CUSTOM_ACCENTS, custom_accent, cx),
            ))
            .child(self.labeled("Custom hex colors (Sidebar / Accent)", custom_hex_row))
            .child(self.labeled(
                "Share or import Slack theme (comma-separated hex)",
                slack_theme_row,
            ))
            .child(simplified);

        let gradient = self.checkbox(
            "appearance-gradient",
            "Window gradient",
            |s| &mut s.window_gradient,
            cx,
        );
        let darker = self.checkbox(
            "appearance-darker-sidebars",
            "Darker sidebars",
            |s| &mut s.darker_sidebars,
            cx,
        );
        let font = self.select("appearance-font", &theme::FONT_LABELS, |s| &mut s.font, cx);
        let density = self.radios("appearance-density", &DENSITY, |s| &mut s.density, cx);
        let skin = self.radios("appearance-skin", &SKIN_TONES, |s| &mut s.skin_tone, cx);
        let jumbo = self.checkbox(
            "appearance-jumbo",
            "Display jumbomoji",
            |s| &mut s.jumbomoji,
            cx,
        );
        let emoticons = self.checkbox(
            "appearance-emoticons",
            "Convert my typed emoticons to emoji, so :D becomes \u{1F603}",
            |s| &mut s.convert_emoticons,
            cx,
        );

        v_flex()
            .child(self.group("Font", None, font, cx))
            .child(self.group("Color Mode", Some("Choose if Slack's appearance should be light or dark, or follow your computer's settings."), modes, cx))
            .child(self.group("Density", Some("Adjust control and message spacing across the app."), density, cx))
            .child(self.group(
                "Slack themes",
                Some("Single-color themes that tint your sidebar, chrome, and highlights."),
                v_flex().gap_3().child(named).child(h_flex().gap_5().child(gradient).child(darker)),
                cx,
            ))
            .child(self.group("Custom theme", Some("Build your own: pick a sidebar and an accent color."), custom, cx))
            .child(self.group(
                "Emoji",
                None,
                v_flex().gap_2().child(self.labeled("Default skin tone", h_flex().child(skin))).child(jumbo).child(emoticons),
                cx,
            ))
    }

    /// A color-theme card: a mini sidebar + accent preview over the theme's name.
    fn swatch_card(
        &self,
        id: (&'static str, usize),
        name: &'static str,
        sidebar: gpui_kit::gpui::Hsla,
        accent: gpui_kit::gpui::Hsla,
        selected: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let theme = cx.theme();
        let (border, ring, background, muted) =
            (theme.border, theme.ring, theme.background, theme.muted);
        v_flex()
            .id(id)
            .w(px(110.))
            .gap_1()
            .p_1p5()
            .rounded_md()
            .cursor_pointer()
            .border_2()
            .border_color(if selected { ring } else { border })
            .child(
                h_flex()
                    .h(px(44.))
                    .rounded_sm()
                    .overflow_hidden()
                    .child(
                        v_flex()
                            .w(px(36.))
                            .h_full()
                            .bg(sidebar)
                            .p_1()
                            .gap_1()
                            .child(div().h(px(5.)).w_full().rounded_sm().bg(accent)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .h_full()
                            .bg(background)
                            .p_1()
                            .gap_1()
                            .child(div().h(px(4.)).w(px(40.)).rounded_sm().bg(muted))
                            .child(div().h(px(4.)).w(px(28.)).rounded_sm().bg(muted)),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .font_weight(if selected {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .child(name),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::gpui;

    #[gpui::test]
    fn appearance_apply_hex_shows_inline_error_on_invalid_hex_and_clears_on_valid(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut prefs_slot = None;
        let win = cx.open_window(
            gpui::size(gpui::px(1100.), gpui::px(2400.)),
            |window, cx| {
                let prefs = Preferences::new(window, cx);
                prefs_slot = Some(prefs.clone());
                gpui_kit::base::Root::new(prefs, window, cx)
            },
        );
        let prefs = prefs_slot.expect("Preferences");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        vcx.update(|window, cx| {
            prefs.update(cx, |p, cx| {
                p.show(Section::Appearance, cx);
                p.custom_sidebar_hex
                    .update(cx, |s, cx| s.set_value("not-hex".to_owned(), window, cx));
            });
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("custom-hex-error").is_none());

        let apply_pt = vcx
            .debug_bounds("custom-hex-apply")
            .expect("custom-hex-apply button")
            .center();
        vcx.simulate_click(apply_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(
                prefs.read(cx).settings().palette,
                Palette::Default,
                "invalid hex must not overwrite palette"
            );
        });
        assert!(
            vcx.debug_bounds("custom-hex-error").is_some(),
            "clicking Apply hex with invalid input must render inline custom-hex-error"
        );

        // Fixing the sidebar hex clears the inline error and applies CustomHex cleanly.
        vcx.update(|window, cx| {
            prefs.update(cx, |p, cx| {
                p.custom_sidebar_hex
                    .update(cx, |s, cx| s.set_value("#123456".to_owned(), window, cx));
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("custom-hex-error").is_none(),
            "fixing hex input to valid 6-digit hex must clear custom-hex-error"
        );
        let apply_pt = vcx
            .debug_bounds("custom-hex-apply")
            .expect("custom-hex-apply button")
            .center();
        vcx.simulate_click(apply_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.read(|cx| {
            assert_eq!(
                prefs.read(cx).settings().palette,
                Palette::CustomHex {
                    sidebar: 0x123456,
                    accent: 0x1164A3,
                }
            );
        });
    }
}
