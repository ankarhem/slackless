//! Auto-updater controls/banner, connection status banner, and failed offline mutations banner.

use super::super::*;

/// Monotonic generation counter guarding asynchronous update checks against racing with newer
/// manual checks or in-flight downloads.
#[derive(Default)]
struct UpdateCheckGen(u64);

impl gpui::Global for UpdateCheckGen {}

fn update_error_banner_text(is_install_error: bool, msg: &str) -> String {
    if is_install_error {
        format!("Update failed: {msg}")
    } else {
        format!("Update check failed: {msg}")
    }
}

/// Whether a terminal RTM [`slackless_core::rtm::ConnectionState::Disconnected`] reason indicates
/// an expired or rejected Slack session (HTTP 401/403 handshake rejection or in-band 401 auth error).
fn is_auth_disconnected_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("401")
        || lower.contains("403")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("invalid auth")
        || lower.contains("invalid_auth")
        || lower.contains("token_revoked")
        || lower.contains("token_expired")
}

impl App {
    fn set_update_install_error(&self, install_failed: bool, cx: &mut Context<Self>) {
        crate::preferences::set_update_install_error(install_failed, cx);
    }

    fn is_update_install_error(&self, cx: &Context<Self>) -> bool {
        matches!(self.update_state, crate::updater::UpdateState::Error(_))
            && self.available_update.is_some()
            && crate::preferences::update_install_error(cx)
    }

    pub(in crate::app) fn sync_update_ui(&mut self, cx: &mut Context<Self>) {
        let state = self.update_state.clone();
        let available = self.available_update.clone();
        self.preferences
            .update(cx, |p, cx| p.set_update_state(state, available, cx));
        self.update_menus(cx);
        cx.notify();
    }

    pub(in crate::app) fn next_update_check_gen(&mut self, cx: &mut Context<Self>) -> u64 {
        let state = cx.default_global::<UpdateCheckGen>();
        state.0 = state.0.wrapping_add(1);
        state.0
    }

    /// Apply the outcome of an asynchronous update check only if `generation` is still current
    /// and no update download is already in progress. Returns `true` when applied.
    pub(in crate::app) fn apply_update_check_outcome(
        &mut self,
        generation: u64,
        manual: bool,
        result: Result<Option<crate::updater::ReleaseInfo>, String>,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::updater::UpdateState;
        if cx.default_global::<UpdateCheckGen>().0 != generation
            || matches!(self.update_state, UpdateState::Downloading(_))
        {
            return false;
        }
        match result {
            Ok(Some(release)) => {
                self.available_update = Some(release.clone());
                if !manual && self.update_dismissed.as_deref() == Some(release.version.as_str()) {
                    self.sync_update_ui(cx);
                    return true;
                }
                self.set_update_install_error(false, cx);
                self.update_state = UpdateState::Available(release);
            }
            Ok(None) => {
                self.set_update_install_error(false, cx);
                self.available_update = None;
                self.update_state = if manual {
                    UpdateState::UpToDate
                } else {
                    UpdateState::Idle
                };
                if manual {
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(Duration::from_secs(5)).await;
                        let _ = this.update(cx, |app, cx| {
                            if cx.default_global::<UpdateCheckGen>().0 == generation
                                && matches!(app.update_state, UpdateState::UpToDate)
                            {
                                app.update_state = UpdateState::Idle;
                                app.sync_update_ui(cx);
                            }
                        });
                    })
                    .detach();
                }
            }
            Err(err) => {
                tracing::debug!(error = %err, "auto-update check failed");
                if manual {
                    self.set_update_install_error(false, cx);
                    self.update_state = UpdateState::Error(err);
                } else if !matches!(self.update_state, UpdateState::Available(_)) {
                    self.set_update_install_error(false, cx);
                    self.update_state = UpdateState::Idle;
                }
            }
        }
        self.sync_update_ui(cx);
        true
    }

    /// Check GitHub Releases (`ankarhem/slackless`) for a newer `YYYY.MM.DD-xx` macOS build.
    /// Silent when `manual == false`; surfaces "up to date" and errors when triggered via
    /// `Slackless -> Check for Updates…` or Preferences -> Advanced.
    pub(in crate::app) fn check_for_updates(&mut self, manual: bool, cx: &mut Context<Self>) {
        use crate::updater::UpdateState;
        if matches!(
            self.update_state,
            UpdateState::Checking | UpdateState::Downloading(_)
        ) {
            return;
        }
        let generation = self.next_update_check_gen(cx);
        if manual {
            self.set_update_install_error(false, cx);
            self.update_dismissed = None;
            self.update_state = UpdateState::Checking;
            self.sync_update_ui(cx);
        }
        #[cfg(test)]
        if cx.try_global::<tests::SkipUpdaterIoHook>().is_some() {
            return;
        }
        let channel = self.preferences.read(cx).settings().update_channel();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::updater::check_for_update_on(channel) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.apply_update_check_outcome(generation, manual, result, cx);
            });
        })
        .detach();
    }

    /// Apply the outcome of an asynchronous update installation (`install_available_update`).
    /// On success, quits so the relaunch helper can open the newly swapped bundle; on failure,
    /// surfaces an install error whose Retry button retries installation rather than re-checking.
    pub(in crate::app) fn apply_update_install_outcome(
        &mut self,
        result: Result<(), String>,
        cx: &mut Context<Self>,
    ) {
        use crate::updater::UpdateState;
        match result {
            Ok(()) => {
                self.set_update_install_error(false, cx);
                cx.quit();
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to install update");
                self.set_update_install_error(true, cx);
                self.update_state = UpdateState::Error(err);
                self.sync_update_ui(cx);
            }
        }
    }

    /// Download, verify SHA-256 and the code signature, swap the `.app` in-process (rolling back on
    /// failure), then relaunch once this app has quit (`F-SHELL-163`).
    pub(in crate::app) fn install_available_update(&mut self, cx: &mut Context<Self>) {
        use crate::updater::UpdateState;
        if matches!(self.update_state, UpdateState::Downloading(_)) {
            return;
        }
        let Some(release) = (match &self.update_state {
            UpdateState::Available(r) => Some(r.clone()),
            _ => self.available_update.clone(),
        }) else {
            return;
        };
        let _ = self.next_update_check_gen(cx);
        let version = release.version.clone();
        self.available_update = Some(release.clone());
        self.set_update_install_error(false, cx);
        self.update_state = UpdateState::Downloading(version);
        self.sync_update_ui(cx);
        #[cfg(test)]
        if cx.try_global::<tests::SkipUpdaterIoHook>().is_some() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { crate::updater::install_update(&release) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.apply_update_install_outcome(res, cx);
            });
        })
        .detach();
    }

    /// Slim banner shown at the top of the window when a newer GitHub Release is available
    /// (or while checking / downloading via `Slackless -> Check for Updates…`).
    pub(in crate::app) fn update_banner(&self, cx: &Context<Self>) -> Option<Div> {
        use crate::updater::{UpdateState, installed_version};
        let theme = cx.theme();
        let (primary, fg, muted, danger, success) = (
            theme.primary,
            theme.foreground,
            theme.muted_foreground,
            theme.danger,
            theme.success,
        );
        match &self.update_state {
            UpdateState::Idle => None,
            UpdateState::Checking => Some(
                h_flex()
                    .debug_selector(|| "update-banner-checking".to_owned())
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .px_4()
                    .py_1p5()
                    .bg(primary.opacity(0.12))
                    .border_b_1()
                    .border_color(primary.opacity(0.28))
                    .child(
                        Icon::new(IconName::RefreshCw)
                            .size(px(13.))
                            .text_color(primary),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(fg)
                            .child("Checking for Slackless updates…"),
                    ),
            ),
            UpdateState::UpToDate => Some(
                h_flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .px_4()
                    .py_1p5()
                    .bg(success.opacity(0.14))
                    .border_b_1()
                    .border_color(success.opacity(0.30))
                    .child(Icon::new(IconName::Check).size(px(13.)).text_color(success))
                    .child(
                        div()
                            .text_xs()
                            .text_color(fg)
                            .child(format!("Slackless {} is up to date.", installed_version())),
                    )
                    .child(
                        Button::new("update-banner-dismiss")
                            .debug_selector(|| "update-banner-dismiss".to_owned())
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::Close)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_state = UpdateState::Idle;
                                this.sync_update_ui(cx);
                            })),
                    ),
            ),
            UpdateState::Downloading(ver) => Some(
                h_flex()
                    .debug_selector(|| "update-banner-downloading".to_owned())
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .px_4()
                    .py_1p5()
                    .bg(primary.opacity(0.16))
                    .border_b_1()
                    .border_color(primary.opacity(0.32))
                    .child(
                        Icon::new(IconName::Download)
                            .size(px(13.))
                            .text_color(primary),
                    )
                    .child(div().text_xs().text_color(fg).child(format!(
                        "Downloading and verifying Slackless {ver}… will restart automatically."
                    ))),
            ),
            UpdateState::Available(rel) => {
                let ver = rel.version.clone();
                let banner_text = if rel.is_prerelease {
                    format!("Slackless {ver} (Beta) is available")
                } else {
                    format!("Slackless {ver} is available")
                };
                let notes_url = rel.html_url.clone();
                let dismiss_ver = ver.clone();
                Some(
                    h_flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .gap_2p5()
                        .px_4()
                        .py_1p5()
                        .bg(primary.opacity(0.16))
                        .border_b_1()
                        .border_color(primary.opacity(0.32))
                        .child(
                            Icon::new(IconName::Download)
                                .size(px(14.))
                                .text_color(primary),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(fg)
                                .child(banner_text),
                        )
                        .child(
                            Button::new("update-banner-install")
                                .debug_selector(|| "update-banner-install".to_owned())
                                .primary()
                                .with_size(Size::XSmall)
                                .label("Update & Restart")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.install_available_update(cx);
                                })),
                        )
                        .child(
                            Button::new("update-banner-notes")
                                .ghost()
                                .with_size(Size::XSmall)
                                .label("Release notes")
                                .on_click(move |_, _, cx| {
                                    cx.open_url(&notes_url);
                                }),
                        )
                        .child(
                            Button::new("update-banner-recheck")
                                .ghost()
                                .with_size(Size::XSmall)
                                .icon(IconName::RefreshCw)
                                .tooltip("Check for newer updates")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.check_for_updates(true, cx);
                                })),
                        )
                        .child(
                            Button::new("update-banner-dismiss")
                                .debug_selector(|| "update-banner-dismiss".to_owned())
                                .ghost()
                                .with_size(Size::XSmall)
                                .icon(IconName::Close)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.update_dismissed = Some(dismiss_ver.clone());
                                    this.update_state = UpdateState::Idle;
                                    this.sync_update_ui(cx);
                                })),
                        ),
                )
            }
            UpdateState::Error(msg) => {
                let is_install_error = self.is_update_install_error(cx);
                let label = update_error_banner_text(is_install_error, msg);
                Some(
                    h_flex()
                        .debug_selector(move || {
                            if is_install_error {
                                "update-banner-install-error"
                            } else {
                                "update-banner-check-error"
                            }
                            .to_owned()
                        })
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .px_4()
                        .py_1p5()
                        .bg(danger.opacity(0.14))
                        .border_b_1()
                        .border_color(danger.opacity(0.32))
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .size(px(13.))
                                .text_color(danger),
                        )
                        .child(div().text_xs().text_color(fg).child(label))
                        .child(
                            Button::new("update-banner-retry")
                                .debug_selector(|| "update-banner-retry".to_owned())
                                .outline()
                                .with_size(Size::XSmall)
                                .label("Retry")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if is_install_error {
                                        this.install_available_update(cx);
                                    } else {
                                        this.check_for_updates(true, cx);
                                    }
                                })),
                        )
                        .child(
                            Button::new("update-banner-close-err")
                                .debug_selector(|| "update-banner-close-err".to_owned())
                                .ghost()
                                .with_size(Size::XSmall)
                                .icon(IconName::Close)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_update_install_error(false, cx);
                                    this.update_state = UpdateState::Idle;
                                    this.sync_update_ui(cx);
                                })),
                        )
                        .child(div().text_xs().text_color(muted)),
                )
            }
        }
    }

    /// Spawn the out-of-process `--sign-in` WebKit helper so the user can re-authenticate an
    /// expired Slack session without blocking GPUI's event loop.
    pub(in crate::app) fn launch_reauth(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(test)]
        if let Some(hook) = cx.try_global::<tests::SignInLaunchHook>() {
            hook.0.set(hook.0.get() + 1);
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    std::env::current_exe().and_then(|exe| {
                        std::process::Command::new(exe)
                            .arg(crate::sign_in::FLAG)
                            .status()
                    })
                })
                .await;
            let _ = this.update_in(cx, |_, window, cx| match result {
                Ok(status) if status.success() => {
                    notify(
                        "Signed in",
                        "Your Slack session was refreshed. Restart Slackless to reconnect.",
                        window,
                        cx,
                    );
                }
                Ok(status) if status.code() == Some(2) => {
                    tracing::debug!("sign-in helper cancelled by user");
                }
                Ok(_) => {
                    notify(
                        "Sign-in failed",
                        "Couldn't complete sign-in. Run `slackless-gui --sign-in` to reconnect.",
                        window,
                        cx,
                    );
                }
                Err(err) => {
                    notify(
                        "Couldn't open sign-in window",
                        format!("Run `slackless-gui --sign-in` to reconnect ({err})."),
                        window,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// High-priority session-expired banner shown when `Event::AuthExpired` fired or the RTM
    /// handshake was terminally rejected with HTTP 401/403.
    pub(in crate::app) fn auth_expired_banner(&self, cx: &Context<Self>) -> Option<Div> {
        use slackless_core::rtm::ConnectionState;
        let reason =
            self.ws
                .auth_expired
                .as_deref()
                .or_else(|| match self.ws.connection.as_ref() {
                    Some(ConnectionState::Disconnected { reason })
                        if is_auth_disconnected_reason(reason) =>
                    {
                        Some(reason.as_str())
                    }
                    _ => None,
                })?;
        let trimmed = reason.trim();
        let detail = if trimmed.is_empty() {
            None
        } else {
            let short: String = trimmed.chars().take(80).collect();
            let ellipsis = if trimmed.chars().count() > 80 {
                "…"
            } else {
                ""
            };
            Some(format!("({short}{ellipsis})"))
        };
        let theme = cx.theme();
        let (danger, fg, muted) = (theme.danger, theme.foreground, theme.muted_foreground);
        Some(
            h_flex()
                .debug_selector(|| "auth-expired-banner".to_owned())
                .flex_none()
                .items_center()
                .justify_center()
                .gap_2()
                .px_4()
                .py_1p5()
                .bg(danger.opacity(0.14))
                .border_b_1()
                .border_color(danger.opacity(0.35))
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .size(px(14.))
                        .text_color(danger),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .child("Your Slack session expired. Sign in again to reconnect."),
                )
                .when_some(detail, |row, detail| {
                    row.child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(muted)
                            .child(detail),
                    )
                })
                .child(
                    Button::new("auth-expired-sign-in")
                        .debug_selector(|| "auth-expired-sign-in".to_owned())
                        .primary()
                        .with_size(Size::XSmall)
                        .label("Sign in again")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.launch_reauth(window, cx);
                        })),
                ),
        )
    }

    /// Offline / reconnecting notice at the top of the conversation column while Slack's RTM
    /// socket is dropped (`F-SHELL-169`). Also displays the number of queued outgoing mutations
    /// that will automatically flush on reconnect. Hidden once connected and drained.
    pub(in crate::app) fn connection_banner(&self, cx: &Context<Self>) -> Option<Div> {
        use slackless_core::rtm::ConnectionState;
        if let Some(banner) = self.auth_expired_banner(cx) {
            return Some(banner);
        }
        let queued = self.ws.offline_queued;
        let queue_suffix = if queued == 1 {
            " (1 queued change will send when reconnected)".to_owned()
        } else if queued > 1 {
            format!(" ({queued} queued changes will send when reconnected)")
        } else {
            String::new()
        };
        let (text, show_retry) = match self.ws.connection.as_ref() {
            Some(ConnectionState::Reconnecting {
                attempt,
                delay,
                reason,
            }) => {
                let secs = delay.as_secs();
                let reason = reason.trim();
                let reason_suffix = if reason.is_empty() {
                    String::new()
                } else {
                    let short: String = reason.chars().take(80).collect();
                    let ellipsis = if reason.chars().count() > 80 {
                        "…"
                    } else {
                        ""
                    };
                    format!(" — {short}{ellipsis}")
                };
                let label = if secs > 0 {
                    format!(
                        "Offline — reconnecting to Slack in {secs}s (attempt {attempt}){reason_suffix}{queue_suffix}"
                    )
                } else {
                    format!(
                        "Offline — reconnecting to Slack (attempt {attempt}){reason_suffix}{queue_suffix}"
                    )
                };
                (label, true)
            }
            Some(ConnectionState::Disconnected { reason }) => (
                format!("Disconnected from Slack ({reason}){queue_suffix}"),
                false,
            ),
            Some(ConnectionState::Connected { .. } | ConnectionState::Connecting) | None => {
                if queued == 0 {
                    return None;
                }
                let word = if queued == 1 { "change" } else { "changes" };
                (
                    format!("Reconnected — sending {queued} queued {word}…"),
                    false,
                )
            }
        };
        let theme = cx.theme();
        Some(
            h_flex()
                .debug_selector(|| "connection-banner".to_owned())
                .flex_none()
                .items_center()
                .justify_center()
                .gap_2()
                .px_4()
                .py_1p5()
                .bg(theme.warning.opacity(0.18))
                .border_b_1()
                .border_color(theme.warning.opacity(0.35))
                .child(
                    Icon::new(IconName::WifiOff)
                        .size(px(14.))
                        .text_color(theme.warning),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(text),
                )
                .when(show_retry, |row| {
                    row.child(
                        Button::new("connection-banner-retry")
                            .debug_selector(|| "connection-banner-retry".to_owned())
                            .outline()
                            .with_size(Size::XSmall)
                            .label("Reconnect now")
                            .on_click(cx.listener(|this, _, _, _| {
                                this.bridge.send(WorkspaceCommand::Reconnect);
                            })),
                    )
                }),
        )
    }

    /// Clickable Retry / Discard bar shown when one or more persisted offline mutations failed
    /// while flushing after reconnect.
    pub(in crate::app) fn failed_mutations_banner(&self, cx: &Context<Self>) -> Option<Div> {
        if self.ws.failed_mutations.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let (danger, fg, muted) = (theme.danger, theme.foreground, theme.muted_foreground);
        let rows: Vec<_> =
            self.ws
                .failed_mutations
                .iter()
                .map(|item| {
                    let retry_id = item.id;
                    let discard_id = item.id;
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            h_flex()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .child(
                                    Icon::new(IconName::TriangleAlert)
                                        .size(px(14.))
                                        .text_color(danger),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(fg)
                                        .child(format!("Failed to send: {}", item.summary)),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .text_color(muted)
                                        .child(format!("({})", item.error)),
                                ),
                        )
                        .child(
                            h_flex()
                                .flex_none()
                                .items_center()
                                .gap_1()
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "offline-retry-{retry_id}"
                                    )))
                                    .debug_selector(move || format!("offline-retry-{retry_id}"))
                                    .outline()
                                    .with_size(Size::XSmall)
                                    .label("Retry")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.ws.failed_mutations.retain(|m| m.id != retry_id);
                                        this.bridge
                                            .send(MessagingCommand::RetryOfflineMutation(retry_id));
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "offline-discard-{discard_id}"
                                    )))
                                    .debug_selector(move || format!("offline-discard-{discard_id}"))
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .label("Discard")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.ws.failed_mutations.retain(|m| m.id != discard_id);
                                        this.bridge.send(MessagingCommand::DiscardOfflineMutation(
                                            discard_id,
                                        ));
                                        cx.notify();
                                    })),
                                ),
                        )
                })
                .collect();
        Some(
            v_flex()
                .debug_selector(|| "failed-mutations-banner".to_owned())
                .flex_none()
                .gap_1()
                .px_4()
                .py_1p5()
                .bg(danger.opacity(0.14))
                .border_b_1()
                .border_color(danger.opacity(0.35))
                .children(rows),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui_kit::base::Root;
    use gpui_kit::gpui::Modifiers;

    use crate::updater::{ReleaseInfo, UpdateState};

    use super::*;

    /// Prevents real network / bundle installer background tasks during banner Retry tests.
    pub(super) struct SkipUpdaterIoHook;
    impl gpui::Global for SkipUpdaterIoHook {}

    /// Counts `"Sign in again"` launches without spawning a child `--sign-in` helper process.
    pub(super) struct SignInLaunchHook(pub(super) Rc<Cell<usize>>);
    impl gpui::Global for SignInLaunchHook {}

    #[test]
    fn update_error_banner_text_distinguishes_install_and_check_errors() {
        assert_eq!(
            update_error_banner_text(true, "checksum mismatch"),
            "Update failed: checksum mismatch"
        );
        assert_eq!(
            update_error_banner_text(false, "network unreachable"),
            "Update check failed: network unreachable"
        );
    }

    #[::gpui::test]
    fn update_install_error_banner_labels_install_failure_and_retries_install(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            cx.set_global(SkipUpdaterIoHook);
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(
                Arc::new(crate::fixtures::load()),
                CoreBridge::offline(),
                window,
                cx,
            );
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        vcx.run_until_parked();

        let rel = ReleaseInfo {
            version: "2026.12.20-01".into(),
            html_url: "https://example.invalid/releases/2026.12.20-01".into(),
            asset_name: "Slackless.app.tar.gz".into(),
            download_url: "https://example.invalid/Slackless.app.tar.gz".into(),
            sha256_url: None,
            notes: vec!["Fix bugs".into()],
            is_prerelease: false,
        };

        // 1. Install failure marks the error as an install error and Retry invokes install_available_update.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.available_update = Some(rel.clone());
                a.apply_update_install_outcome(Err("checksum mismatch".to_owned()), cx);
                assert!(a.is_update_install_error(cx));
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("update-banner-install-error").is_some(),
            "install failure must render the install-error banner variant"
        );
        assert!(
            vcx.debug_bounds("update-banner-check-error").is_none(),
            "install failure must NOT render the check-error banner variant"
        );
        let retry_pt = vcx
            .debug_bounds("update-banner-retry")
            .expect("install error retry button")
            .center();
        vcx.simulate_click(retry_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert_eq!(
                app.read(cx).update_state,
                UpdateState::Downloading("2026.12.20-01".to_owned()),
                "clicking Retry on an install error must retry installing the update, not re-check"
            );
        });

        // 2. Manual check failure (even when an older available_update is cached) renders the
        //    check-error banner and Retry invokes check_for_updates(true, cx).
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                let check_gen = a.next_update_check_gen(cx);
                a.update_state = UpdateState::Checking;
                a.available_update = Some(rel.clone());
                assert!(a.apply_update_check_outcome(
                    check_gen,
                    true,
                    Err("network unreachable".to_owned()),
                    cx,
                ));
                assert!(!a.is_update_install_error(cx));
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("update-banner-check-error").is_some(),
            "check failure must render the check-error banner variant"
        );
        assert!(
            vcx.debug_bounds("update-banner-install-error").is_none(),
            "check failure must NOT render the install-error banner variant"
        );
        let retry_pt = vcx
            .debug_bounds("update-banner-retry")
            .expect("check error retry button")
            .center();
        vcx.simulate_click(retry_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert_eq!(
                app.read(cx).update_state,
                UpdateState::Checking,
                "clicking Retry on a check error must retry checking for updates"
            );
        });

        // 3. A silent background check for a dismissed release must NOT corrupt an active
        //    install-error banner back into "Update check failed".
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.update_dismissed = Some(rel.version.clone());
                a.available_update = Some(rel.clone());
                a.apply_update_install_outcome(Err("disk full".to_owned()), cx);
                assert!(a.is_update_install_error(cx));
                let bg_gen = a.next_update_check_gen(cx);
                assert!(a.apply_update_check_outcome(
                    bg_gen,
                    false,
                    Ok(Some(rel.clone())),
                    cx,
                ));
                assert!(
                    a.is_update_install_error(cx),
                    "background check for a dismissed release must preserve the active install-error flag"
                );
                assert_eq!(a.update_state, UpdateState::Error("disk full".to_owned()));
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("update-banner-install-error").is_some(),
            "dismissed-release background check must keep the install-error banner variant"
        );
        assert!(
            vcx.debug_bounds("update-banner-check-error").is_none(),
            "dismissed-release background check must NOT flip the banner to check-error"
        );

        // 4. Closing an install error clears both update_state and the install-error flag.
        let close_pt = vcx
            .debug_bounds("update-banner-close-err")
            .expect("install error close button")
            .center();
        vcx.simulate_click(close_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let a = app.read(cx);
            assert_eq!(a.update_state, UpdateState::Idle);
            assert!(!crate::preferences::update_install_error(cx));
        });
    }

    #[test]
    fn is_auth_disconnected_reason_detects_401_403_and_ignores_normal_close() {
        assert!(is_auth_disconnected_reason(
            "handshake rejected: 401 Unauthorized"
        ));
        assert!(is_auth_disconnected_reason(
            "handshake rejected: 403 Forbidden"
        ));
        assert!(is_auth_disconnected_reason("invalid auth: bad token"));
        assert!(!is_auth_disconnected_reason("closed by client"));
        assert!(!is_auth_disconnected_reason("network timeout"));
    }

    #[::gpui::test]
    fn auth_expired_event_renders_reauth_banner_launches_sign_in_and_clears_on_connected(
        cx: &mut gpui::TestAppContext,
    ) {
        use slackless_core::rtm::ConnectionState;

        let launches = Rc::new(Cell::new(0usize));
        let launches_in = Rc::clone(&launches);
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            cx.set_global(SignInLaunchHook(launches_in));
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(
                Arc::new(crate::fixtures::load()),
                CoreBridge::offline(),
                window,
                cx,
            );
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        vcx.run_until_parked();

        // 1. Event::AuthExpired sets ws.auth_expired, toasts on first transition only, and renders
        //    the actionable re-auth banner.
        vcx.update(|window, cx| {
            let before_notifs = window.notifications(cx).len();
            app.update(cx, |a, cx| {
                a.on_core_event(&Event::AuthExpired("invalid_auth".into()), window, cx);
                assert_eq!(a.ws.auth_expired.as_deref(), Some("invalid_auth"));
            });
            assert_eq!(
                window.notifications(cx).len(),
                before_notifs + 1,
                "first AuthExpired transition must show an immediate notification"
            );
            app.update(cx, |a, cx| {
                a.on_core_event(&Event::AuthExpired("token_revoked".into()), window, cx);
                assert_eq!(a.ws.auth_expired.as_deref(), Some("token_revoked"));
            });
            assert_eq!(
                window.notifications(cx).len(),
                before_notifs + 1,
                "repeated AuthExpired events must not spam duplicate notifications"
            );
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("auth-expired-banner").is_some(),
            "Event::AuthExpired must render the auth-expired banner"
        );
        let sign_in_pt = vcx
            .debug_bounds("auth-expired-sign-in")
            .expect("Sign in again button must render")
            .center();
        vcx.simulate_click(sign_in_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            launches.get(),
            1,
            "clicking 'Sign in again' must invoke the re-auth flow"
        );

        // 2. ConnectionState::Connected clears auth_expired and hides the banner.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.on_core_event(
                    &Event::Connection(ConnectionState::Connected {
                        fast_reconnect: false,
                    }),
                    window,
                    cx,
                );
                assert_eq!(a.ws.auth_expired, None);
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("auth-expired-banner").is_none(),
            "ConnectionState::Connected must clear auth_expired and hide the banner"
        );

        // 3. Terminal Disconnected with HTTP 401/403 handshake rejection also renders the re-auth
        //    banner, while a non-auth Disconnected renders the normal connection banner.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.on_core_event(
                    &Event::Connection(ConnectionState::Disconnected {
                        reason: "handshake rejected: 403 Forbidden".into(),
                    }),
                    window,
                    cx,
                );
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("auth-expired-banner").is_some(),
            "Disconnected with HTTP 403 handshake rejection must render the auth-expired banner"
        );
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.on_core_event(
                    &Event::Connection(ConnectionState::Disconnected {
                        reason: "closed by client".into(),
                    }),
                    window,
                    cx,
                );
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("auth-expired-banner").is_none(),
            "non-auth Disconnected must not render the auth-expired banner"
        );
        assert!(
            vcx.debug_bounds("connection-banner").is_some(),
            "non-auth Disconnected must render the standard connection banner"
        );
    }
}
