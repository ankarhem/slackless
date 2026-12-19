//! Preferences > Advanced: software updates and CLI installation groups.

use super::*;

fn update_error_card_title(is_install_error: bool) -> &'static str {
    if is_install_error {
        "Update failed"
    } else {
        "Update check failed"
    }
}

impl Preferences {
    // Each action row is built in its own function: a `Button` is large, and building all of
    // them in `software_updates_group` gives it an oversized stack frame.

    /// The update card's one disabled button while a check or download runs.
    fn update_busy_action(&self, id: &'static str, label: &'static str, primary: bool) -> Div {
        let button = Button::new(id).debug_selector(|| id.to_owned());
        let button = if primary {
            button.primary()
        } else {
            button.outline()
        };
        h_flex()
            .gap_1p5()
            .child(self.btn(button.disabled(true).label(label)))
    }

    /// The update card's one button that checks for updates again.
    fn update_check_action(
        &self,
        id: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> Div {
        h_flex().gap_1p5().child(
            self.btn(
                Button::new(id)
                    .debug_selector(|| id.to_owned())
                    .outline()
                    .label(label),
            )
            .on_click(cx.listener(|_, _, _, cx| {
                cx.emit(PreferencesEvent::CheckForUpdates);
            })),
        )
    }

    /// The update card's retry button when an update installation fails.
    fn update_install_retry_action(
        &self,
        id: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> Div {
        h_flex().gap_1p5().child(
            self.btn(
                Button::new(id)
                    .debug_selector(|| id.to_owned())
                    .outline()
                    .label(label),
            )
            .on_click(cx.listener(|_, _, _, cx| {
                cx.emit(PreferencesEvent::InstallUpdate);
            })),
        )
    }

    /// The update card's actions while an update is ready: release notes, check again, and
    /// download. `ids` name those three buttons.
    fn update_available_actions(
        &self,
        ids: [&'static str; 3],
        notes_url: String,
        cx: &mut Context<Self>,
    ) -> Div {
        let [notes, recheck, download] = ids;
        h_flex()
            .items_center()
            .gap_1p5()
            .child(
                self.btn(Button::new(notes).ghost().label("Release notes"))
                    .on_click(move |_, _, cx| cx.open_url(&notes_url)),
            )
            .child(
                self.btn(Button::new(recheck).outline().label("Check again"))
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(PreferencesEvent::CheckForUpdates);
                    })),
            )
            .child(
                self.btn(
                    Button::new(download)
                        .debug_selector(|| download.to_owned())
                        .primary()
                        .label("Download & restart"),
                )
                .on_click(cx.listener(|_, _, _, cx| {
                    cx.emit(PreferencesEvent::InstallUpdate);
                })),
            )
    }

    pub(super) fn software_updates_group(&mut self, cx: &mut Context<Self>) -> Div {
        use crate::updater::{UpdateState, installed_version, is_dev_build};
        let theme = cx.theme();
        let success = theme.success;
        let primary = theme.primary;
        let muted = theme.muted_foreground;
        let danger = theme.danger;
        let current = installed_version();
        let dev = is_dev_build();

        let (dot_color, title, chip, detail, is_err, actions) = match &self.update_state {
            UpdateState::Checking => (
                muted,
                "Checking for updates\u{2026}".to_owned(),
                Some(SharedString::from(current)),
                "Contacting GitHub Releases.".to_owned(),
                false,
                self.update_busy_action("adv-upd-checking", "Checking\u{2026}", false),
            ),
            UpdateState::Downloading(ver) => (
                primary,
                "Downloading update\u{2026}".to_owned(),
                Some(SharedString::from(ver.clone())),
                "Verifying package and preparing restart.".to_owned(),
                false,
                self.update_busy_action("adv-upd-downloading", "Downloading\u{2026}", true),
            ),
            UpdateState::Available(rel) => {
                let ver = if rel.is_prerelease {
                    format!("{} · Beta", rel.version)
                } else {
                    rel.version.clone()
                };
                let notes_url = rel.html_url.clone();
                (
                    primary,
                    if rel.is_prerelease {
                        "Beta update available".to_owned()
                    } else {
                        "Update available".to_owned()
                    },
                    Some(SharedString::from(ver)),
                    format!("Currently running {current}."),
                    false,
                    self.update_available_actions(
                        ["adv-upd-notes", "adv-upd-recheck", "adv-upd-download"],
                        notes_url,
                        cx,
                    ),
                )
            }
            UpdateState::UpToDate => (
                success,
                "Up to date".to_owned(),
                Some(SharedString::from(current)),
                if self.settings.beta_updates {
                    "You have the latest beta / stable release of Slackless.".to_owned()
                } else {
                    "You have the latest release of Slackless.".to_owned()
                },
                false,
                self.update_check_action("adv-upd-check-again", "Check for updates", cx),
            ),
            UpdateState::Error(err) => {
                let is_install_error = self.available_update.is_some() && update_install_error(cx);
                let actions = if is_install_error {
                    self.update_install_retry_action("adv-upd-retry-install", "Try again", cx)
                } else {
                    self.update_check_action("adv-upd-retry", "Try again", cx)
                };
                (
                    danger,
                    update_error_card_title(is_install_error).to_owned(),
                    Some(SharedString::from(current)),
                    err.clone(),
                    true,
                    actions,
                )
            }
            UpdateState::Idle => match &self.available_update {
                Some(rel) => {
                    let ver = rel.version.clone();
                    let notes_url = rel.html_url.clone();
                    (
                        primary,
                        "Update available".to_owned(),
                        Some(SharedString::from(ver)),
                        format!("Currently running {current}."),
                        false,
                        self.update_available_actions(
                            [
                                "adv-upd-notes-cached",
                                "adv-upd-recheck-cached",
                                "adv-upd-download-cached",
                            ],
                            notes_url,
                            cx,
                        ),
                    )
                }
                None => (
                    if dev { muted } else { success },
                    if dev {
                        "Development build"
                    } else {
                        "Current version"
                    }
                    .to_owned(),
                    Some(SharedString::from(current)),
                    if dev {
                        "Automatic update checks are paused on dev builds."
                    } else {
                        "Checks automatically on startup and once daily."
                    }
                    .to_owned(),
                    false,
                    self.update_check_action("adv-upd-check", "Check for updates", cx),
                ),
            },
        };

        let card = self.status_card(
            super::StatusCard {
                dot_color,
                title: title.into(),
                chip,
                detail: detail.into(),
                detail_is_err: is_err,
                actions,
            },
            cx,
        );
        let release_notes = match &self.update_state {
            UpdateState::Available(rel) => Some(rel),
            UpdateState::Idle => self.available_update.as_ref(),
            _ => None,
        }
        .filter(|rel| !rel.notes.is_empty())
        .map(|rel| (rel.version.clone(), rel.notes.clone()));

        let beta_toggle = self.checkbox(
            "adv-upd-beta",
            "Receive beta / pre-release updates",
            |s| &mut s.beta_updates,
            cx,
        );
        let mut body = v_flex().gap_2().child(card).child(beta_toggle);
        if let Some((ver, notes)) = release_notes {
            let theme = cx.theme();
            let (border, card_bg, fg, muted) = (
                theme.border,
                theme.secondary.opacity(0.25),
                theme.foreground,
                theme.muted_foreground,
            );
            body = body.child(
                v_flex()
                    .gap_1()
                    .px_3p5()
                    .py_2p5()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(card_bg)
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(format!("What's new in {ver}")),
                    )
                    .children(notes.into_iter().map(move |item| {
                        h_flex()
                            .items_start()
                            .gap_1p5()
                            .text_xs()
                            .text_color(muted)
                            .child(div().flex_none().child("\u{2022}"))
                            .child(div().flex_1().min_w_0().child(item))
                    })),
            );
        }
        self.group(
            "Software updates",
            Some(if cfg!(target_os = "macos") {
                "Checks for new releases on startup, once daily, or when requested; updates both Slackless.app and the CLI together."
            } else {
                "Checks for new releases on startup, once daily, or when requested."
            }),
            body,
            cx,
        )
    }

    pub(super) fn cli_install_group(&mut self, cx: &mut Context<Self>) -> Div {
        use crate::updater::{
            CliInstallStatus, cli_install_status, cli_link_path, dir_in_path, installed_version,
        };
        let status = cli_install_status();
        let target_link = cli_link_path();
        let ver = installed_version();
        let theme = cx.theme();
        let success = theme.success;
        let warning = theme.warning;
        let muted = theme.muted_foreground;
        let danger = theme.danger;
        let border = theme.border;
        let card_bg = theme.secondary.opacity(0.35);

        let effective_dir = match &status {
            CliInstallStatus::Installed(p) | CliInstallStatus::OutOfSync(p) => {
                p.parent().map(std::path::Path::to_path_buf)
            }
            _ => target_link.parent().map(std::path::Path::to_path_buf),
        };
        let in_path = effective_dir.as_deref().is_none_or(dir_in_path);

        let (dot_color, title, chip, detail, actions) = match status {
            CliInstallStatus::Installed(path) => (
                success,
                "Installed".to_owned(),
                Some(SharedString::from(path.display().to_string())),
                format!("Version {ver} · stays in sync with app updates"),
                h_flex().gap_1p5().child(
                    self.btn(
                        Button::new("adv-cli-uninstall")
                            .outline()
                            .label("Uninstall"),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        match crate::updater::uninstall_cli_symlink() {
                            Ok(()) => {
                                this.cli_status_note =
                                    Some("Removed slackless CLI link.".to_owned());
                            }
                            Err(err) => {
                                this.cli_status_note = Some(format!("Error: {err}"));
                            }
                        }
                        cx.notify();
                    })),
                ),
            ),
            CliInstallStatus::OutOfSync(path) => (
                warning,
                "Out of sync".to_owned(),
                Some(SharedString::from(path.display().to_string())),
                format!("Points to a different build. Re-link to match Slackless {ver}."),
                h_flex().gap_1p5().child(
                    self.btn(Button::new("adv-cli-relink").primary().label("Update link"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            match crate::updater::install_cli_symlink() {
                                Ok(p) => {
                                    this.cli_status_note =
                                        Some(format!("Linked {} to this app.", p.display()));
                                }
                                Err(err) => {
                                    this.cli_status_note = Some(format!("Error: {err}"));
                                }
                            }
                            cx.notify();
                        })),
                ),
            ),
            CliInstallStatus::NotInstalled => (
                muted,
                "Not installed".to_owned(),
                Some(SharedString::from(target_link.display().to_string())),
                format!(
                    "Links the bundled CLI (version {ver}) so it stays in sync with app updates."
                ),
                h_flex().gap_1p5().child(
                    self.btn(
                        Button::new("adv-cli-install")
                            .primary()
                            .label("Install CLI"),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        match crate::updater::install_cli_symlink() {
                            Ok(p) => {
                                this.cli_status_note =
                                    Some(format!("Installed CLI at {}.", p.display()));
                            }
                            Err(err) => {
                                this.cli_status_note = Some(format!("Error: {err}"));
                            }
                        }
                        cx.notify();
                    })),
                ),
            ),
            CliInstallStatus::Unavailable => (
                muted,
                "Unavailable".to_owned(),
                None,
                if cfg!(target_os = "macos") {
                    "Launch from an installed Slackless.app bundle to install the matching CLI."
                } else {
                    "CLI symlink installation is only available in macOS app bundles."
                }
                .to_owned(),
                h_flex(),
            ),
        };

        let card = self.status_card(
            super::StatusCard {
                dot_color,
                title: title.into(),
                chip,
                detail: detail.into(),
                detail_is_err: false,
                actions,
            },
            cx,
        );
        let mut body = v_flex().gap_2().child(card);

        if !in_path && let Some(dir) = effective_dir {
            let export_cmd = format!("export PATH=\"{}:$PATH\"", dir.display());
            let copy_cmd = export_cmd.clone();
            body = body.child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(card_bg)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child("Add to your shell profile:"),
                            )
                            .child(self.mono_chip(export_cmd, cx)),
                    )
                    .child(
                        self.btn(
                            Button::new("adv-cli-copy-path")
                                .ghost()
                                .icon(IconName::Copy)
                                .label("Copy"),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(gpui_kit::gpui::ClipboardItem::new_string(
                                copy_cmd.clone(),
                            ));
                            this.cli_status_note = Some("Copied PATH export command.".to_owned());
                            cx.notify();
                        })),
                    ),
            );
        }
        if let Some(note) = &self.cli_status_note {
            let note_color = if note.starts_with("Error:") {
                danger
            } else {
                muted
            };
            body = body.child(div().text_xs().text_color(note_color).child(note.clone()));
        }

        self.group(
            "Command-line interface",
            Some("Use the slackless CLI from your terminal with your local archive and session."),
            body,
            cx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::update_error_card_title;

    #[test]
    fn update_error_card_title_distinguishes_install_and_check_errors() {
        assert_eq!(update_error_card_title(true), "Update failed");
        assert_eq!(update_error_card_title(false), "Update check failed");
    }
}
