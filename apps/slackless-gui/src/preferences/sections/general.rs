//! Preferences > Navigation, Home, Messages & media, Language & region, Accessibility, and Mark as read section views.

use super::*;

pub(in crate::preferences) fn quick_reaction_preview_art(
    raw: &str,
    default_shortcode: &str,
    fixtures: Option<&crate::fixtures::Fixtures>,
) -> crate::emoji::EmojiArt {
    let code = raw.trim().trim_matches(':').trim();
    match fixtures {
        Some(fixtures) => match crate::emoji::resolve(code, fixtures) {
            crate::emoji::ResolvedEmoji::Glyph(glyph) => crate::emoji::EmojiArt::Glyph(glyph),
            crate::emoji::ResolvedEmoji::Image(image) => {
                crate::emoji::EmojiArt::Image(image.source())
            }
            crate::emoji::ResolvedEmoji::Unknown => crate::emoji::EmojiArt::Glyph(
                crate::emoji::glyph(default_shortcode).unwrap_or("🙂"),
            ),
        },
        None => crate::emoji::EmojiArt::Glyph(
            crate::emoji::glyph(code)
                .or_else(|| crate::emoji::glyph(default_shortcode))
                .unwrap_or("🙂"),
        ),
    }
}

fn visible_nav_tab_count(settings: &Settings) -> usize {
    usize::from(settings.show_home)
        + usize::from(settings.show_dms)
        + usize::from(settings.show_activity)
        + usize::from(settings.show_files)
        + usize::from(settings.show_later)
}

impl Preferences {
    pub(super) fn navigation(&mut self, cx: &mut Context<Self>) -> Div {
        // Normalize corrupted/duplicate nav_order so every slot appears exactly once with unique IDs.
        let mut seen = [false; 5];
        let mut normalized = [0usize; 5];
        let mut n = 0usize;
        for &slot in &self.settings.nav_order {
            if let Some(flag) = seen.get_mut(slot)
                && !*flag
            {
                *flag = true;
                normalized[n] = slot;
                n += 1;
            }
        }
        for (slot, used) in seen.iter().enumerate() {
            if !used && n < 5 {
                normalized[n] = slot;
                n += 1;
            }
        }
        self.settings.nav_order = normalized;
        if visible_nav_tab_count(&self.settings) == 0 {
            self.settings.show_home = true;
        }
        let visible_count = visible_nav_tab_count(&self.settings);
        let theme = cx.theme();
        let (fill, fill_fg, input_border) = (
            theme.sidebar_accent,
            theme.sidebar_accent_foreground,
            theme.input,
        );
        let order = self.settings.nav_order;
        let rows: Vec<Div> = order
            .iter()
            .enumerate()
            .map(|(pos, &slot)| {
                let (id, label, flag): (&'static str, &'static str, Flag) = match slot {
                    0 => ("nav-home", "Home", |s| &mut s.show_home),
                    1 => ("nav-dms", "DMs", |s| &mut s.show_dms),
                    2 => ("nav-activity", "Activity", |s| &mut s.show_activity),
                    3 => ("nav-files", "Files", |s| &mut s.show_files),
                    _ => ("nav-later", "Later / To-dos", |s| &mut s.show_later),
                };
                let on = *flag(&mut self.settings);
                let locked = on && visible_count <= 1;
                let cb = h_flex()
                    .id(id)
                    .debug_selector(move || id.to_owned())
                    .items_center()
                    .gap_2()
                    .py_0p5()
                    .text_sm()
                    .when(locked, |el| el.opacity(0.6).cursor_default())
                    .when(!locked, |el| el.cursor_pointer())
                    .child(
                        div()
                            .size(px(16.))
                            .flex_none()
                            .rounded(px(3.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .border_1()
                            .when(on, |b| b.bg(fill).border_color(fill))
                            .when(!on, |b| b.border_color(input_border))
                            .when(on, |b| {
                                b.child(
                                    Icon::new(IconName::Check).text_color(fill_fg).size(px(12.)),
                                )
                            }),
                    )
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let currently_on = *flag(&mut this.settings);
                        if currently_on && visible_nav_tab_count(&this.settings) <= 1 {
                            return;
                        }
                        *flag(&mut this.settings) = !currently_on;
                        this.changed(cx);
                    }));
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(cb)
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new(("nav-up", pos))
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::ChevronUp)
                                    .disabled(pos == 0)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if pos > 0 {
                                            this.settings.nav_order.swap(pos - 1, pos);
                                            this.changed(cx);
                                        }
                                    })),
                            )
                            .child(
                                Button::new(("nav-down", pos))
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::ChevronDown)
                                    .disabled(pos + 1 >= order.len())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if pos + 1 < this.settings.nav_order.len() {
                                            this.settings.nav_order.swap(pos, pos + 1);
                                            this.changed(cx);
                                        }
                                    })),
                            ),
                    )
            })
            .collect();
        let style = self.radios("nav-style", &TAB_STYLES, |s| &mut s.tab_style, cx);
        v_flex()
            .child(self.group(
                "Show & order navigation tabs",
                Some("Choose which tabs appear in the left rail and reorder them. At least one tab must remain visible."),
                v_flex().gap_1().children(rows),
                cx,
            ))
            .child(self.group("Tab appearance", None, style, cx))
    }

    pub(super) fn home(&mut self, cx: &mut Context<Self>) -> Div {
        let show = self.select("home-show", &SHOW, |s| &mut s.show, cx);
        let sort = self.select("home-sort", &SORTS, |s| &mut s.sort, cx);
        let unreads = self.checkbox(
            "home-unreads",
            "Show all unreads in one section",
            |s| &mut s.unreads_section,
            cx,
        );
        let private = self.checkbox(
            "home-private",
            "Separate private channels from public ones",
            |s| &mut s.separate_private,
            cx,
        );
        let photos = self.checkbox(
            "home-photos",
            "Show profile photos next to DMs",
            |s| &mut s.profile_photos,
            cx,
        );
        let compact_rows = self.checkbox(
            "home-compact",
            "Use compact sidebar rows",
            |s| &mut s.sidebar_compact,
            cx,
        );
        let show_muted = self.checkbox(
            "home-show-muted",
            "Show muted conversations in sidebar",
            |s| &mut s.show_muted_channels,
            cx,
        );
        v_flex()
            .child(
                self.group(
                    "Show and sort",
                    Some("Change the default for how conversations show and sort in your sidebar."),
                    v_flex()
                        .gap_3()
                        .child(self.labeled("Show", show))
                        .child(self.labeled("Sort", sort)),
                    cx,
                ),
            )
            .child(
                self.group(
                    "Organization",
                    None,
                    v_flex()
                        .gap_1()
                        .child(unreads)
                        .child(private)
                        .child(photos)
                        .child(compact_rows)
                        .child(show_muted),
                    cx,
                ),
            )
    }

    pub(super) fn messages(&mut self, cx: &mut Context<Self>) -> Div {
        let names = self.radios("msg-names", &NAMES, |s| &mut s.names, cx);
        let clock24 = self.checkbox(
            "msg-clock-24h",
            "Display times with a 24-hour clock",
            |s| &mut s.clock_24h,
            cx,
        );
        let emoji_text = self.checkbox(
            "msg-emoji-text",
            "Display emoji as plain text (:smile:)",
            |s| &mut s.emoji_text_mode,
            cx,
        );
        let enter = self.radio_rows(
            "msg-enter",
            &ENTER_OPTIONS,
            usize::from(!self.settings.enter_sends),
            |settings, ix| settings.enter_sends = ix == 0,
            cx,
        );
        let markup = self.checkbox(
            "msg-markup",
            "Format messages with markup",
            |s| &mut s.format_markup,
            cx,
        );
        let inline = self.checkbox(
            "msg-inline",
            "Show images and files uploaded to Slack",
            |s| &mut s.inline_media,
            cx,
        );
        let previews = self.checkbox(
            "msg-previews",
            "Show images and files from linked websites",
            |s| &mut s.link_previews,
            cx,
        );
        let large = self.checkbox(
            "msg-large",
            "Even if they're larger than 2 MB",
            |s| &mut s.large_files,
            cx,
        );
        let quick_toggle = self.checkbox(
            "msg-quick-reactions",
            "Show one-click reactions on messages",
            |s| &mut s.show_quick_reactions,
            cx,
        );
        let m = self.metrics();
        let border = cx.theme().input;
        let muted = cx.theme().muted_foreground;
        let bg_card = cx.theme().secondary;
        let quick_editors = self.settings.show_quick_reactions.then(|| {
            let mut row = h_flex().flex_wrap().items_center().gap_2().pl_6().pt_1();
            for ix in 0..3 {
                let preview = quick_reaction_preview_art(
                    &self.settings.quick_reaction_emojis[ix],
                    crate::actions::DEFAULT_QUICK_REACTIONS[ix],
                    self.fixtures.as_deref(),
                );
                let is_image = matches!(preview, crate::emoji::EmojiArt::Image(_));
                let preview_size = if is_image { px(16.) } else { px(14.) };
                row = row.child(
                    h_flex()
                        .items_center()
                        .gap_0p5()
                        .pl_2p5()
                        .pr_1()
                        .h(m.height)
                        .rounded_md()
                        .bg(bg_card)
                        .border_1()
                        .border_color(border)
                        .child(
                            div()
                                .flex_none()
                                .debug_selector(move || {
                                    if is_image {
                                        format!("quick-reaction-preview-{ix}-image")
                                    } else {
                                        format!("quick-reaction-preview-{ix}-glyph")
                                    }
                                })
                                .child(preview.element(preview_size)),
                        )
                        .child(
                            div().w(px(130.)).child(
                                Input::new(&self.quick_reaction_inputs[ix])
                                    .with_size(m.input_size)
                                    .appearance(false)
                                    .bordered(false),
                            ),
                        ),
                );
            }
            let reset = Button::new("msg-quick-reactions-reset")
                .ghost()
                .with_size(Size::XSmall)
                .label("Reset defaults")
                .on_click(cx.listener(|this, _, window, cx| {
                    let defaults = crate::actions::DEFAULT_QUICK_REACTIONS.map(String::from);
                    this.settings.quick_reaction_emojis = defaults.clone();
                    for (ix, val) in defaults.into_iter().enumerate() {
                        this.quick_reaction_inputs[ix]
                            .update(cx, |state, cx| state.set_value(val, window, cx));
                    }
                    this.changed(cx);
                }));
            v_flex().gap_1p5().child(row).child(
                h_flex()
                    .pl_6()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("Enter emoji shortcodes (e.g. white_check_mark, eyes, rocket)."),
                    )
                    .child(reset),
            )
        });
        v_flex()
            .child(
                self.group(
                    "One-click reactions",
                    Some("Quickly react to messages from the hover toolbar."),
                    v_flex()
                        .gap_1p5()
                        .child(quick_toggle)
                        .children(quick_editors),
                    cx,
                ),
            )
            .child(
                self.group(
                    "Names & timestamps",
                    None,
                    v_flex()
                        .gap_2()
                        .child(names)
                        .child(clock24)
                        .child(emoji_text),
                    cx,
                ),
            )
            .child(self.group(
                "When writing a message, press Enter to\u{2026}",
                None,
                v_flex().gap_2().child(enter).child(markup),
                cx,
            ))
            .child(
                self.group(
                    "Inline media & links",
                    None,
                    v_flex()
                        .gap_1()
                        .child(inline)
                        .child(previews)
                        .child(div().pl_6().child(large)),
                    cx,
                ),
            )
    }

    pub(super) fn language(&mut self, cx: &mut Context<Self>) -> Div {
        let language = self.select("lang", &LANGUAGES, |s| &mut s.language, cx);
        let auto = self.checkbox(
            "tz-auto",
            "Set time zone automatically",
            |s| &mut s.timezone_auto,
            cx,
        );
        let zone_ix = ZONES
            .iter()
            .position(|zone| *zone == self.settings.timezone)
            .unwrap_or(0);
        let zone = self
            .select_indexed(
                "tz",
                300.,
                &ZONE_LABELS,
                zone_ix,
                |this, ix| {
                    this.settings.timezone = ZONES[ix].to_owned();
                    this.settings.timezone_auto = false;
                },
                cx,
            )
            .debug_selector(|| "tz-select".to_owned());
        let spell = self.checkbox(
            "spellcheck",
            "Enable spellcheck on your messages",
            |s| &mut s.spellcheck,
            cx,
        );
        v_flex()
            .child(self.group("Language", Some("Choose the language you want to use in Slack."), language, cx))
            .child(self.group("Time zone", Some("Slack uses your time zone to send summary and notification emails, and for times in your activity feeds and reminders."), v_flex().gap_2().child(auto).child(zone), cx))
            .child(self.group("Spellcheck", None, spell, cx))
    }

    pub(super) fn accessibility(&mut self, cx: &mut Context<Self>) -> Div {
        let m = self.metrics();
        let zoom = self.select_w("zoom", 148., &ZOOM, |s| &mut s.zoom, cx);
        let animate = self.checkbox(
            "a11y-animate",
            "Allow animated images and emoji",
            |s| &mut s.animate_emoji,
            cx,
        );
        let underline = self.checkbox(
            "a11y-underline",
            "Underline links to websites",
            |s| &mut s.underline_links,
            cx,
        );
        let motion = self.checkbox("a11y-motion", "Reduce motion", |s| &mut s.reduce_motion, cx);
        let transparency = self.checkbox(
            "a11y-transparency",
            "Translucent window background (macOS vibrancy)",
            |s| &mut s.window_transparency,
            cx,
        );
        let supports_announcements = {
            use slackless_platform::SpeechAnnouncer as _;
            slackless_platform::current().supports_announcements()
        };
        let announce = self.checkbox(
            "a11y-announce",
            "Read incoming messages aloud with a screen reader",
            |s| &mut s.announce_incoming,
            cx,
        );
        let verbosity_current = self.settings.message_verbosity;
        let theme = cx.theme();
        let (border, ring) = (theme.input, theme.ring);
        let verbosity = h_flex()
            .gap_2()
            .children(MESSAGE_VERBOSITY.iter().enumerate().map(|(ix, &label)| {
                let level = ix as u8;
                let on = verbosity_current == level;
                h_flex()
                    .id(("a11y-verbosity", ix))
                    .items_center()
                    .h(m.height)
                    .px_3()
                    .rounded_md()
                    .cursor_pointer()
                    .border_1()
                    .border_color(if on { ring } else { border })
                    .when(on, |el| el.font_weight(FontWeight::SEMIBOLD))
                    .text_sm()
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings.message_verbosity = level;
                        this.changed(cx);
                    }))
            }));
        v_flex()
            .child(self.group(
                "Zoom",
                Some(if cfg!(target_os = "macos") {
                    "Use \u{2318}+ / \u{2318}- to zoom anywhere in Slack."
                } else {
                    "Use Ctrl++ / Ctrl+- to zoom anywhere in Slack."
                }),
                zoom,
                cx,
            ))
            .child(
                self.group(
                    "Animation & links",
                    None,
                    v_flex()
                        .gap_1()
                        .child(animate)
                        .child(underline)
                        .child(motion)
                        .when(cx.platform_info().is_mac(), |col| col.child(transparency)),
                    cx,
                ),
            )
            .child(
                self.group(
                    "Screen reader",
                    Some(
                        "Choose how much metadata is announced when reading or replaying messages.",
                    ),
                    v_flex()
                        .gap_2()
                        .when(supports_announcements, |col| col.child(announce))
                        .child(self.labeled("Message verbosity", verbosity)),
                    cx,
                ),
            )
    }

    pub(super) fn mark_as_read(&mut self, cx: &mut Context<Self>) -> Div {
        let mode = self.radios("mark-read", &MARK_READ, |s| &mut s.mark_read, cx);
        let confirm = self.checkbox(
            "mark-confirm",
            "Prompt to confirm when marking all messages as read (Shift+Esc)",
            |s| &mut s.confirm_mark_all,
            cx,
        );
        let no_bg = self.checkbox(
            "mark-no-bg",
            "Keep messages unread while window is in the background",
            |s| &mut s.no_bg_mark_read,
            cx,
        );
        v_flex()
            .child(self.group("When I view a channel", None, mode, cx))
            .child(self.group(
                "Mark everything read",
                None,
                v_flex().gap_1().child(confirm).child(no_bg),
                cx,
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::gpui;

    #[gpui::test]
    fn navigation_prevents_hiding_the_last_visible_tab(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut prefs_slot = None;
        let win = cx.open_window(gpui::size(gpui::px(900.), gpui::px(800.)), |window, cx| {
            let prefs = Preferences::new(window, cx);
            prefs_slot = Some(prefs.clone());
            gpui_kit::base::Root::new(prefs, window, cx)
        });
        let prefs = prefs_slot.expect("Preferences");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        vcx.update(|window, cx| {
            prefs.update(cx, |p, cx| p.show(Section::Navigation, cx));
            let _ = window.draw(cx);
        });

        // Uncheck DMs, Activity, Files, Later -> only Home remains visible.
        for id in ["nav-dms", "nav-activity", "nav-files", "nav-later"] {
            let pt = vcx
                .debug_bounds(id)
                .unwrap_or_else(|| panic!("expected {id} checkbox"))
                .center();
            vcx.simulate_click(pt, gpui::Modifiers::default());
            vcx.run_until_parked();
        }
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let s = prefs.read(cx).settings();
            assert!(s.show_home);
            assert_eq!(visible_nav_tab_count(s), 1);
        });

        // Clicking Home when it is the last visible tab must NOT hide it.
        let home_pt = vcx
            .debug_bounds("nav-home")
            .expect("nav-home checkbox")
            .center();
        vcx.simulate_click(home_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.read(|cx| {
            let s = prefs.read(cx).settings();
            assert!(
                s.show_home,
                "last visible nav tab (Home) must stay checked when clicked"
            );
            assert_eq!(visible_nav_tab_count(s), 1);
        });
    }
}
