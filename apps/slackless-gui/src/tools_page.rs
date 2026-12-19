//! Native `Agents & tools` view (`F-COLLAB-314`, `F-COLLAB-466`, `F-COLLAB-795`):
//! replaces the Home fallback on the left rail's `Agents & tools` tile with three tabbed
//! workspace panels:
//! - **Apps**: installed workspace bots & apps with instant search and "Open DM" / "App Home".
//! - **Commands**: workspace slash commands (`client.appCommands`) & built-ins with click-to-use.
//! - **Slack Connect**: connected external organizations and shared external channels.

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, TextareaState};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div, px,
};
use slackless_core::types::{ChannelId, Conversation, Team, UserId};

use crate::avatars::user_chip;
use crate::fixtures::Fixtures;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ToolsTab {
    Apps,
    Commands,
    Connect,
}

pub enum ToolsPageEvent {
    OpenAppDm(UserId),
    OpenChannel(ChannelId),
    InsertCommand(String),
    RefreshConnectInvites,
    AcceptConnectInvite {
        invite_id: String,
        suggested_name: String,
        is_private: bool,
    },
    RevokeConnectInvite(String),
    Close,
}

pub struct ToolsPage {
    fixtures: Arc<Fixtures>,
    team_id: slackless_core::types::TeamId,
    tab: ToolsTab,
    filter: Entity<TextareaState>,
    connect_invites: Option<Result<Vec<slackless_core::api::ConnectInvite>, String>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ToolsPageEvent> for ToolsPage {}

impl ToolsPage {
    pub fn new(fixtures: Arc<Fixtures>, window: &mut Window, cx: &mut App) -> Entity<ToolsPage> {
        cx.new(|cx| {
            let filter = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder("Filter apps, commands, or connected organizations\u{2026}")
                    .auto_grow(1, 1)
            });
            let subscriptions = vec![
                cx.subscribe(&filter, |_: &mut ToolsPage, _, _: &InputEvent, cx| {
                    cx.notify()
                }),
            ];
            let team_id = fixtures
                .own_team()
                .map(|t| t.id.clone())
                .unwrap_or_default();
            ToolsPage {
                fixtures,
                team_id,
                tab: ToolsTab::Apps,
                filter,
                connect_invites: None,
                _subscriptions: subscriptions,
            }
        })
    }

    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        let next_team = fixtures
            .own_team()
            .map(|t| t.id.clone())
            .unwrap_or_default();
        let workspace_changed = next_team != self.team_id;
        self.fixtures = fixtures;
        if workspace_changed {
            self.team_id = next_team;
            self.connect_invites = None;
            if self.tab == ToolsTab::Connect {
                cx.emit(ToolsPageEvent::RefreshConnectInvites);
            }
        }
        cx.notify();
    }

    pub fn set_connect_invites(
        &mut self,
        invites: Result<Vec<slackless_core::api::ConnectInvite>, String>,
        cx: &mut Context<Self>,
    ) {
        self.connect_invites = Some(invites);
        cx.notify();
    }

    fn needle(&self, cx: &Context<Self>) -> String {
        self.filter.read(cx).value().trim().to_lowercase()
    }

    fn apps(&self, needle: &str) -> Vec<(Option<UserId>, String, String)> {
        let mut list: Vec<(Option<UserId>, String, String)> = self
            .fixtures
            .people()
            .filter(|u| (u.is_bot || u.is_app_user) && !u.deleted && u.id.as_str() != "USLACKBOT")
            .map(|u| {
                let title = u
                    .profile
                    .title
                    .as_deref()
                    .filter(|t| !t.is_empty())
                    .unwrap_or("Workspace app")
                    .to_owned();
                (Some(u.id.clone()), u.display_name().to_owned(), title)
            })
            .collect();
        if let Ok(bots) = self.fixtures.bots.read() {
            for bot in bots.values() {
                if bot.name.is_empty() || bot.deleted {
                    continue;
                }
                let already = list
                    .iter()
                    .any(|(_, name, _)| name.eq_ignore_ascii_case(&bot.name));
                if !already {
                    list.push((None, bot.name.clone(), "Workspace bot".to_owned()));
                }
            }
        }
        list.retain(|(_, name, title)| {
            needle.is_empty()
                || name.to_lowercase().contains(needle)
                || title.to_lowercase().contains(needle)
        });
        list.sort_by_key(|a| a.1.to_lowercase());
        list
    }

    fn slash_commands(&self, needle: &str) -> Vec<(String, String, String)> {
        let mut cmds: Vec<(String, String, String, Option<String>)> = crate::slash::BUILTINS
            .iter()
            .map(|c| {
                (
                    format!("/{}", c.name),
                    c.usage.to_owned(),
                    c.description.to_owned(),
                    None,
                )
            })
            .collect();
        for c in &self.fixtures.app_commands {
            let slash = if c.name.starts_with('/') {
                c.name.clone()
            } else {
                format!("/{}", c.name)
            };
            let app_key = c
                .app_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    c.app_name
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                });
            let dup = cmds.iter().any(|(n, _, _, existing_app)| {
                n.eq_ignore_ascii_case(&slash) && *existing_app == app_key
            });
            if !dup {
                let desc = match (&c.app_name, c.description.is_empty()) {
                    (Some(app), false) if !app.is_empty() => format!("{} · {app}", c.description),
                    (Some(app), true) if !app.is_empty() => app.clone(),
                    _ => c.description.clone(),
                };
                cmds.push((slash, c.usage.clone(), desc, app_key));
            }
        }
        cmds.into_iter()
            .filter(|(name, usage, desc, _)| {
                needle.is_empty()
                    || name.to_lowercase().contains(needle)
                    || usage.to_lowercase().contains(needle)
                    || desc.to_lowercase().contains(needle)
            })
            .map(|(name, usage, desc, _)| (name, usage, desc))
            .collect()
    }

    fn format_app_link(&self, uid: &UserId) -> String {
        let app_or_user_id = self
            .fixtures
            .user(uid)
            .and_then(|u| {
                u.profile
                    .api_app_id
                    .as_deref()
                    .or_else(|| u.extra.get("api_app_id").and_then(|v| v.as_str()))
            })
            .filter(|s| !s.is_empty())
            .unwrap_or(uid.as_str());
        match self
            .fixtures
            .own_team()
            .map(|t| t.id.as_str())
            .filter(|s| !s.is_empty())
        {
            Some(team_id) => format!("slack://app?team={team_id}&id={app_or_user_id}&tab=home"),
            None => format!("slack://app?id={app_or_user_id}&tab=home"),
        }
    }

    fn connect_channel_display(&self, ch: &Conversation) -> (IconName, String) {
        use slackless_core::types::ConversationKind;
        match ch.kind() {
            ConversationKind::Im => (
                IconName::MessageSquare,
                self.fixtures.conversation_label(ch),
            ),
            ConversationKind::Mpim => (IconName::Users, self.fixtures.conversation_label(ch)),
            ConversationKind::PrivateChannel => {
                let label = ch
                    .name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        self.fixtures
                            .conversation_label(ch)
                            .trim_start_matches('#')
                            .trim()
                            .to_owned()
                    });
                (IconName::Lock, label)
            }
            ConversationKind::PublicChannel => {
                let label = ch
                    .name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        self.fixtures
                            .conversation_label(ch)
                            .trim_start_matches('#')
                            .trim()
                            .to_owned()
                    });
                (IconName::Hash, label)
            }
        }
    }

    fn connect_channels(&self, needle: &str) -> Vec<&Conversation> {
        self.fixtures
            .channels
            .iter()
            .chain(&self.fixtures.dms)
            .filter(|c| c.is_ext_shared || c.is_shared || c.is_org_shared)
            .filter(|c| {
                needle.is_empty()
                    || self
                        .fixtures
                        .conversation_label(c)
                        .to_lowercase()
                        .contains(needle)
            })
            .collect()
    }

    fn external_orgs(&self, needle: &str) -> Vec<&Team> {
        let own = self.fixtures.own_team_id();
        self.fixtures
            .teams
            .iter()
            .filter(|t| Some(&t.id) != own)
            .filter(|t| {
                needle.is_empty()
                    || t.name.to_lowercase().contains(needle)
                    || t.domain.to_lowercase().contains(needle)
            })
            .collect()
    }

    fn matches_connect_invite(inv: &slackless_core::api::ConnectInvite, needle: &str) -> bool {
        if needle.is_empty() {
            return true;
        }
        inv.channel_name
            .as_deref()
            .is_some_and(|s| s.to_lowercase().contains(needle))
            || inv
                .inviting_team_name
                .as_deref()
                .is_some_and(|s| s.to_lowercase().contains(needle))
            || inv
                .recipient_email
                .as_deref()
                .is_some_and(|s| s.to_lowercase().contains(needle))
            || inv.direction.to_lowercase().contains(needle)
            || inv.status.to_lowercase().contains(needle)
    }
}

impl Render for ToolsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted, fg, link, hover) = (
            theme.border,
            theme.muted_foreground,
            theme.foreground,
            theme.link,
            theme.accent,
        );
        let needle = self.needle(cx);
        let tab = self.tab;

        let tabs = [
            (ToolsTab::Apps, "Installed apps"),
            (ToolsTab::Commands, "Slash commands"),
            (ToolsTab::Connect, "Slack Connect"),
        ]
        .map(|(t, label)| {
            let active = t == tab;
            div()
                .id(SharedString::from(format!("tools-tab-{label}")))
                .debug_selector(move || format!("tools-tab-{label}"))
                .h_full()
                .flex()
                .items_center()
                .px_1()
                .cursor_pointer()
                .text_sm()
                .text_color(if active { fg } else { muted })
                .when(active, |el| {
                    el.font_weight(FontWeight::SEMIBOLD)
                        .border_b_2()
                        .border_color(link)
                })
                .hover(|el| el.text_color(fg))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tab = t;
                    if t == ToolsTab::Connect && this.connect_invites.is_none() {
                        cx.emit(ToolsPageEvent::RefreshConnectInvites);
                    }
                    cx.notify();
                }))
        });

        let body = match tab {
            ToolsTab::Apps => {
                let apps = self.apps(&needle);
                let mut col = v_flex().gap_1p5().p_4();
                if apps.is_empty() {
                    col = col.child(
                        div()
                            .py_6()
                            .text_sm()
                            .text_color(muted)
                            .child("No installed apps match your filter."),
                    );
                } else {
                    for (ix, (uid_opt, name, title)) in apps.into_iter().take(60).enumerate() {
                        let ext_team = uid_opt
                            .as_ref()
                            .and_then(|uid| self.fixtures.external_team(uid));
                        let avatar = match &uid_opt {
                            Some(uid) => crate::avatars::with_external_badge(
                                &self.fixtures,
                                Some(uid),
                                user_chip(&self.fixtures, uid, 32.),
                                32.,
                                theme.background,
                            )
                            .into_any_element(),
                            None => div()
                                .size(px(32.))
                                .rounded_md()
                                .bg(theme.secondary)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(IconName::Bot).size(px(16.)).text_color(muted))
                                .into_any_element(),
                        };
                        col = col.child(
                            h_flex()
                                .id(("tools-app-row", ix))
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .border_1()
                                .border_color(border)
                                .hover(|el| el.bg(hover))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_3()
                                        .min_w_0()
                                        .child(avatar)
                                        .child(
                                            v_flex()
                                                .min_w_0()
                                                .child(
                                                    h_flex()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .child(
                                                            div()
                                                                .text_sm()
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .truncate()
                                                                .child(name),
                                                        )
                                                        .child(
                                                            div()
                                                                .px_1()
                                                                .rounded(px(3.))
                                                                .bg(theme.secondary)
                                                                .text_size(px(10.))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(muted)
                                                                .child("APP"),
                                                        )
                                                        .when_some(ext_team, |row, team| {
                                                            row.child(
                                                                h_flex()
                                                                    .items_center()
                                                                    .gap_1()
                                                                    .px_1p5()
                                                                    .py(px(1.))
                                                                    .rounded(px(3.))
                                                                    .border_1()
                                                                    .border_color(border)
                                                                    .bg(theme.secondary.opacity(0.6))
                                                                    .text_size(px(10.))
                                                                    .text_color(muted)
                                                                    .child(
                                                                        crate::channel_details::org_chip(
                                                                            team, 11.,
                                                                        ),
                                                                    )
                                                                    .child(team.name.clone()),
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(muted)
                                                        .truncate()
                                                        .child(title),
                                                ),
                                        ),
                                )
                                .when_some(uid_opt, |row, uid| {
                                    let app_link = self.format_app_link(&uid);
                                    row.child(
                                        h_flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Button::new(("tools-app-copy", ix))
                                                    .debug_selector(|| format!("tools-app-copy-{ix}"))
                                                    .ghost()
                                                    .with_size(Size::XSmall)
                                                    .icon(IconName::Link)
                                                    .tooltip("Copy app link")
                                                    .on_click(move |_, window, cx| {
                                                        cx.write_to_clipboard(
                                                            gpui_kit::gpui::ClipboardItem::new_string(
                                                                app_link.clone(),
                                                            ),
                                                        );
                                                        crate::actions::notify(
                                                            "Link copied",
                                                            "Copied app deep link to clipboard.",
                                                            window,
                                                            cx,
                                                        );
                                                    }),
                                            )
                                            .child(
                                                Button::new(("tools-app-open", ix))
                                                    .debug_selector(|| format!("tools-app-open-{ix}"))
                                                    .outline()
                                                    .with_size(Size::XSmall)
                                                    .label("Open")
                                                    .on_click(cx.listener(move |_, _, _, cx| {
                                                        cx.emit(ToolsPageEvent::OpenAppDm(
                                                            uid.clone(),
                                                        ));
                                                    })),
                                            ),
                                    )
                                }),
                        );
                    }
                }
                col
            }
            ToolsTab::Commands => {
                let cmds = self.slash_commands(&needle);
                let mut col = v_flex().gap_1p5().p_4();
                if cmds.is_empty() {
                    col = col.child(
                        div()
                            .py_6()
                            .text_sm()
                            .text_color(muted)
                            .child("No slash commands match your filter."),
                    );
                } else {
                    for (ix, (name, usage, desc)) in cmds.into_iter().take(80).enumerate() {
                        let cmd_insert = format!("{name} ");
                        col = col.child(
                            h_flex()
                                .id(("tools-cmd-row", ix))
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .border_1()
                                .border_color(border)
                                .hover(|el| el.bg(hover))
                                .child(
                                    v_flex()
                                        .min_w_0()
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .font_family(theme.mono_font_family.clone())
                                                        .child(name),
                                                )
                                                .when(!usage.is_empty(), |row| {
                                                    row.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(muted)
                                                            .child(usage),
                                                    )
                                                }),
                                        )
                                        .when(!desc.is_empty(), |c| {
                                            c.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .truncate()
                                                    .child(desc),
                                            )
                                        }),
                                )
                                .child(
                                    Button::new(("tools-cmd-use", ix))
                                        .debug_selector(|| format!("tools-cmd-use-{ix}"))
                                        .outline()
                                        .with_size(Size::XSmall)
                                        .label("Use")
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(ToolsPageEvent::InsertCommand(
                                                cmd_insert.clone(),
                                            ));
                                        })),
                                ),
                        );
                    }
                }
                col
            }
            ToolsTab::Connect => {
                let orgs = self.external_orgs(&needle);
                let channels = self.connect_channels(&needle);
                let mut col = v_flex().gap_3().p_4();
                // Pending Slack Connect channel invitations (`conversations.listConnectInvites`).
                col = col.child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(muted)
                                .child("Slack Connect invitations"),
                        )
                        .child(
                            Button::new("tools-connect-refresh-invites")
                                .ghost()
                                .with_size(Size::XSmall)
                                .icon(IconName::RotateCcw)
                                .label("Refresh")
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(ToolsPageEvent::RefreshConnectInvites);
                                })),
                        ),
                );
                match &self.connect_invites {
                    None => {
                        col = col.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("Click Refresh to load Slack Connect invitations."),
                        );
                    }
                    Some(Err(err)) => {
                        col = col.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(format!("Could not load invitations: {err}")),
                        );
                    }
                    Some(Ok(invites)) if invites.is_empty() => {
                        col = col.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("No pending Slack Connect channel invitations."),
                        );
                    }
                    Some(Ok(invites)) => {
                        let filtered: Vec<&slackless_core::api::ConnectInvite> = invites
                            .iter()
                            .filter(|inv| Self::matches_connect_invite(inv, &needle))
                            .collect();
                        if filtered.is_empty() {
                            col = col.child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child("No Slack Connect invitations match your filter."),
                            );
                        }
                        for (ix, inv) in filtered.into_iter().enumerate() {
                            let inv_id = inv.id.clone();
                            let inv_id_sel = inv_id.clone();
                            let ch_label = inv
                                .channel_name
                                .as_deref()
                                .map(|n| format!("#{n}"))
                                .unwrap_or_else(|| "Shared channel".to_owned());
                            let status_label = if inv.status.is_empty() {
                                "unknown"
                            } else {
                                inv.status.as_str()
                            };
                            let meta = if inv.direction == "incoming" {
                                inv.inviting_team_name
                                    .as_deref()
                                    .map(|t| format!("Incoming from {t} · {status_label}"))
                                    .unwrap_or_else(|| format!("Incoming · {status_label}"))
                            } else if inv.direction == "outgoing" {
                                inv.recipient_email
                                    .as_deref()
                                    .map(|e| format!("Sent to {e} · {status_label}"))
                                    .unwrap_or_else(|| format!("Outgoing · {status_label}"))
                            } else {
                                format!("Invitation · {status_label}")
                            };
                            let is_incoming = inv.direction == "incoming";
                            let is_outgoing = inv.direction == "outgoing";
                            let is_pending = inv.status == "pending";
                            let suggested = inv.channel_name.clone().unwrap_or_default();
                            let is_private = inv.is_private;
                            let inv_id_accept = inv_id.clone();
                            let inv_id_revoke = inv_id.clone();
                            col = col.child(
                                h_flex()
                                    .id(("tools-connect-invite", ix))
                                    .debug_selector(move || {
                                        format!("tools-connect-invite-{inv_id_sel}")
                                    })
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .px_3()
                                    .py_2()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(border)
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(fg)
                                                    .child(ch_label),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(meta),
                                            ),
                                    )
                                    .when(is_pending && is_incoming, |row| {
                                        row.child(
                                            Button::new(SharedString::from(format!(
                                                "tools-inv-accept-{ix}"
                                            )))
                                            .debug_selector(|| format!("tools-inv-accept-{ix}"))
                                            .primary()
                                            .with_size(Size::XSmall)
                                            .label("Accept")
                                            .on_click(cx.listener(move |_, _, _, cx| {
                                                cx.emit(ToolsPageEvent::AcceptConnectInvite {
                                                    invite_id: inv_id_accept.clone(),
                                                    suggested_name: suggested.clone(),
                                                    is_private,
                                                });
                                            })),
                                        )
                                    })
                                    .when(is_pending && is_outgoing, |row| {
                                        row.child(
                                            Button::new(SharedString::from(format!(
                                                "tools-inv-revoke-{ix}"
                                            )))
                                            .debug_selector(|| format!("tools-inv-revoke-{ix}"))
                                            .outline()
                                            .with_size(Size::XSmall)
                                            .label("Revoke")
                                            .on_click(cx.listener(move |_, _, _, cx| {
                                                cx.emit(ToolsPageEvent::RevokeConnectInvite(
                                                    inv_id_revoke.clone(),
                                                ));
                                            })),
                                        )
                                    }),
                            );
                        }
                    }
                }
                if !orgs.is_empty() {
                    col = col
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(muted)
                                .child(format!("Connected organizations ({})", orgs.len())),
                        )
                        .child(h_flex().flex_wrap().gap_2().children(orgs.into_iter().map(
                            |org| {
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .px_2p5()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(border)
                                    .bg(theme.secondary.opacity(0.35))
                                    .child(crate::channel_details::org_chip(org, 16.))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(org.name.clone()),
                                    )
                                    .when(org.is_verified, |chip| {
                                        chip.child(
                                            Icon::new(IconName::Check)
                                                .size(px(11.))
                                                .text_color(link),
                                        )
                                    })
                            },
                        )));
                }
                col = col.child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(muted)
                        .child(format!("Shared external channels ({})", channels.len())),
                );
                if channels.is_empty() {
                    col = col.child(
                        div()
                            .py_4()
                            .text_sm()
                            .text_color(muted)
                            .child("No Slack Connect channels found."),
                    );
                } else {
                    for (ix, ch) in channels.into_iter().take(60).enumerate() {
                        let cid = ch.id.clone();
                        let (icon, label) = self.connect_channel_display(ch);
                        let ext_teams = self.fixtures.shared_teams(ch);
                        let owner = self.fixtures.foreign_channel_owner(ch);
                        let detail_note = if ch.is_external_connect() {
                            let mut parts = Vec::new();
                            if !ext_teams.is_empty() {
                                let names: Vec<&str> =
                                    ext_teams.iter().take(2).map(|t| t.name.as_str()).collect();
                                let extra = ext_teams.len().saturating_sub(2);
                                if extra > 0 {
                                    parts.push(format!("{} +{extra}", names.join(", ")));
                                } else {
                                    parts.push(names.join(", "));
                                }
                            }
                            if let Some(host) = owner {
                                parts.push(format!("Owned by {}", host.name));
                            }
                            if parts.is_empty() {
                                "External".to_owned()
                            } else {
                                parts.join(" · ")
                            }
                        } else if ch.is_org_shared {
                            "Org-wide".to_owned()
                        } else {
                            "Shared".to_owned()
                        };
                        col = col.child(
                            h_flex()
                                .id(("tools-connect-ch", ix))
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .border_1()
                                .border_color(border)
                                .cursor_pointer()
                                .hover(|el| el.bg(hover))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(ToolsPageEvent::OpenChannel(cid.clone()));
                                }))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(Icon::new(icon).size(px(14.)).text_color(muted))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::MEDIUM)
                                                .child(label),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1p5()
                                        .when_some(ext_teams.first(), |row, first| {
                                            row.child(crate::channel_details::org_chip(first, 14.))
                                        })
                                        .child(
                                            div().text_xs().text_color(muted).child(detail_note),
                                        ),
                                ),
                        );
                    }
                }
                col
            }
        };

        v_flex()
            .size_full()
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .h(px(46.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .child(Icon::new(IconName::LayoutGrid).size(px(18.)))
                            .child("Agents & tools"),
                    )
                    .child(
                        Button::new("tools-close")
                            .ghost()
                            .with_size(Size::Small)
                            .icon(IconName::X)
                            .tooltip("Close")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ToolsPageEvent::Close))),
                    ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .px_4()
                    .gap_5()
                    .h(px(38.))
                    .border_b_1()
                    .border_color(border)
                    .children(tabs),
            )
            .child(
                crate::preferences::search_input_box(&self.filter, cx)
                    .flex_none()
                    .mx_4()
                    .mt_3(),
            )
            .child(
                v_flex()
                    .id("tools-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::base::Root;
    use slackless_core::api::AppCommand;
    use slackless_core::types::{ChannelId, Conversation, Profile, Team, TeamId, User, UserId};

    use super::*;

    #[gpui_kit::gpui::test]
    fn tools_page_includes_app_users_preserves_duplicate_commands_formats_app_links_and_connect_dms(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let mut fx = crate::fixtures::load();
        fx.teams = vec![
            Team {
                id: TeamId::from("T_OWN"),
                name: "Own".into(),
                domain: "own".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::from("T_PARTNER"),
                name: "Partner".into(),
                domain: "partner".into(),
                ..Default::default()
            },
        ];
        fx.set_rail_workspaces(vec![fx.teams[0].clone()]);

        let app_profile = Profile {
            title: Some("Deployment assistant".into()),
            api_app_id: Some("A0DEPLOY".into()),
            ..Default::default()
        };
        let app_uid = UserId::from("U_APP_USER");
        fx.users_mut().extend([
            User {
                id: app_uid.clone(),
                name: "deploy-app".into(),
                real_name: Some("Deploy App".into()),
                is_app_user: true,
                profile: app_profile,
                ..Default::default()
            },
            User {
                id: UserId::from("USLACKBOT"),
                name: "slackbot".into(),
                is_bot: true,
                ..Default::default()
            },
            User {
                id: UserId::from("U_PARTNER"),
                name: "partner".into(),
                real_name: Some("Pat Partner".into()),
                ..Default::default()
            },
        ]);
        fx.app_commands = vec![
            AppCommand {
                name: "/deploy".into(),
                usage: "[env]".into(),
                description: "Deploy via App One".into(),
                app_id: Some("A1".into()),
                app_name: Some("App One".into()),
            },
            AppCommand {
                name: "deploy".into(),
                usage: "[svc]".into(),
                description: "Deploy via App Two".into(),
                app_id: Some("A2".into()),
                app_name: Some("App Two".into()),
            },
        ];
        let ext_mpim = Conversation {
            id: ChannelId::from("G_EXT_MPIM"),
            name: Some("mpdm-me--partner-1".into()),
            is_mpim: true,
            is_ext_shared: true,
            ..Default::default()
        };
        fx.dms.push(ext_mpim.clone());

        let fx_arc = Arc::new(fx);
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let page = ToolsPage::new(fx_arc.clone(), window, cx);
            *slot.borrow_mut() = Some(page.clone());
            Root::new(page, window, cx)
        });
        let page = mounted.borrow_mut().take().unwrap();

        page.update(vcx, |p, _| {
            // 1. `is_app_user` included, `USLACKBOT` excluded, filtered by title.
            let apps = p.apps("deployment");
            assert_eq!(apps.len(), 1);
            assert_eq!(apps[0].0.as_ref(), Some(&app_uid));
            assert!(
                p.apps("")
                    .iter()
                    .all(|(id, _, _)| id.as_ref().map(|u| u.as_str()) != Some("USLACKBOT"))
            );

            // 2. App deep link prefers `profile.api_app_id` (`A...`) over `UserId` (`U...`).
            assert_eq!(
                p.format_app_link(&app_uid),
                "slack://app?team=T_OWN&id=A0DEPLOY&tab=home"
            );

            // 3. Multi-app duplicate `/deploy` commands are both preserved.
            let deploy_cmds = p.slash_commands("deploy");
            assert_eq!(deploy_cmds.len(), 2);

            // 4. External orgs excludes own team; external MPIM uses Users icon (not `#`) and
            //    never shows the raw `mpdm-...` slug.
            let orgs = p.external_orgs("");
            assert_eq!(orgs.len(), 1);
            assert_eq!(orgs[0].id.as_str(), "T_PARTNER");
            let (icon, label) = p.connect_channel_display(&ext_mpim);
            assert_eq!(icon, IconName::Users);
            assert!(!label.starts_with("mpdm-"), "raw mpim slug leaked: {label}");
        });

        // 5. Clicking ToolsPage tabs switches views via click handlers; switching to Connect when
        //    invites are unloaded emits RefreshConnectInvites, and landing invites/errors updates UI.
        let events: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        vcx.update(|window, cx| {
            cx.subscribe(&page, move |_, ev: &ToolsPageEvent, _| {
                let tag = match ev {
                    ToolsPageEvent::RefreshConnectInvites => "refresh_connect",
                    ToolsPageEvent::OpenAppDm(_) => "open_app_dm",
                    ToolsPageEvent::InsertCommand(_) => "insert_cmd",
                    ToolsPageEvent::AcceptConnectInvite { .. } => "accept_inv",
                    ToolsPageEvent::RevokeConnectInvite(_) => "revoke_inv",
                    ToolsPageEvent::OpenChannel(_) => "open_ch",
                    ToolsPageEvent::Close => "close",
                };
                ev_sub.borrow_mut().push(tag);
            })
            .detach();
            let _ = window.draw(cx);
        });
        // Click Installed apps Copy & Open buttons before switching tabs.
        let copy_pt = vcx
            .debug_bounds("tools-app-copy-0")
            .expect("app copy button")
            .center();
        vcx.simulate_click(copy_pt, gpui::Modifiers::default());
        let open_pt = vcx
            .debug_bounds("tools-app-open-0")
            .expect("app open button")
            .center();
        vcx.simulate_click(open_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert!(
                cx.read_from_clipboard()
                    .and_then(|c| c.text())
                    .is_some_and(|t| t.starts_with("slack://app?")),
                "clicking tools-app-copy-0 must copy app deep link"
            );
        });
        assert!(events.borrow().contains(&"open_app_dm"));

        for (selector, expected_tab) in [
            ("tools-tab-Slash commands", ToolsTab::Commands),
            ("tools-tab-Slack Connect", ToolsTab::Connect),
            ("tools-tab-Installed apps", ToolsTab::Apps),
        ] {
            let pt = vcx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("Tools tab {selector:?} must render"))
                .center();
            vcx.simulate_click(pt, gpui::Modifiers::default());
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
                assert!(
                    page.read(cx).tab == expected_tab,
                    "clicking {selector:?} must switch ToolsPage tab"
                );
            });
            if expected_tab == ToolsTab::Commands {
                let use_pt = vcx
                    .debug_bounds("tools-cmd-use-0")
                    .expect("slash command Use button")
                    .center();
                vcx.simulate_click(use_pt, gpui::Modifiers::default());
                vcx.run_until_parked();
                assert!(events.borrow().contains(&"insert_cmd"));
            }
        }
        assert!(
            events.borrow().contains(&"refresh_connect"),
            "clicking Slack Connect tab while invites are unloaded must emit RefreshConnectInvites"
        );
        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.set_connect_invites(
                    Ok(vec![
                        slackless_core::api::ConnectInvite {
                            id: "I0PEND".into(),
                            channel_name: Some("partner-ops".into()),
                            direction: "incoming".into(),
                            status: "pending".into(),
                            inviting_team_name: Some("Partner Co".into()),
                            ..Default::default()
                        },
                        slackless_core::api::ConnectInvite {
                            id: "I0OUT".into(),
                            channel_name: Some("vendor-sync".into()),
                            direction: "outgoing".into(),
                            status: "pending".into(),
                            recipient_email: Some("ops@partner.test".into()),
                            ..Default::default()
                        },
                    ]),
                    cx,
                );
                p.tab = ToolsTab::Connect;
            });
            let _ = window.draw(cx);
        });
        let accept_pt = vcx
            .debug_bounds("tools-inv-accept-0")
            .expect("Accept invite button")
            .center();
        vcx.simulate_click(accept_pt, gpui::Modifiers::default());
        let revoke_pt = vcx
            .debug_bounds("tools-inv-revoke-1")
            .expect("Revoke invite button")
            .center();
        vcx.simulate_click(revoke_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(events.borrow().contains(&"accept_inv"));
        assert!(events.borrow().contains(&"revoke_inv"));
        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.set_connect_invites(Err("missing_scope".into()), cx);
            });
            let _ = window.draw(cx);
            assert!(matches!(
                page.read(cx).connect_invites.as_ref(),
                Some(Err(msg)) if msg == "missing_scope"
            ));
        });
    }

    #[gpui_kit::gpui::test]
    fn tools_page_covers_bot_only_external_apps_empty_filters_and_connect_variants(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use slackless_core::types::{BotId, BotProfile};
        use std::cell::RefCell;
        use std::rc::Rc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fx = crate::fixtures::load();
        fx.teams = vec![
            Team {
                id: TeamId::from("T_OWN"),
                name: "Own".into(),
                domain: "own".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::from("T_P1"),
                name: "Partner One".into(),
                domain: "p1".into(),
                is_verified: true,
                ..Default::default()
            },
            Team {
                id: TeamId::from("T_P2"),
                name: "Partner Two".into(),
                domain: "p2".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::from("T_P3"),
                name: "Partner Three".into(),
                domain: "p3".into(),
                ..Default::default()
            },
        ];
        fx.set_rail_workspaces(vec![fx.teams[0].clone()]);

        let ext_app_uid = UserId::from("U_EXT_APP");
        let partner_uid = UserId::from("U_P1_USER");
        fx.users_mut().extend([
            User {
                id: ext_app_uid.clone(),
                name: "ext-bot".into(),
                real_name: Some("External Bot".into()),
                is_app_user: true,
                team_id: Some(TeamId::from("T_P1")),
                ..Default::default()
            },
            User {
                id: partner_uid.clone(),
                name: "pat".into(),
                real_name: Some("Pat One".into()),
                team_id: Some(TeamId::from("T_P1")),
                ..Default::default()
            },
        ]);
        fx.bots.write().expect("bots lock").insert(
            BotId::from("B_ORPHAN"),
            BotProfile {
                id: BotId::from("B_ORPHAN"),
                app_id: None,
                name: "Orphan Bot".into(),
                icons: None,
                deleted: false,
                team_id: None,
                updated: None,
            },
        );
        fx.app_commands.push(AppCommand {
            name: "pager".into(),
            usage: String::new(),
            description: String::new(),
            app_id: Some("A_PAGER".into()),
            app_name: Some("Pager".into()),
        });

        let ext_im = Conversation {
            id: ChannelId::from("D_EXT_IM"),
            is_im: true,
            is_ext_shared: true,
            user: Some(partner_uid),
            ..Default::default()
        };
        let ext_priv = Conversation {
            id: ChannelId::from("C_EXT_PRIV"),
            name: None,
            is_channel: true,
            is_private: true,
            is_ext_shared: true,
            conversation_host_id: Some(TeamId::from("T_P1")),
            connected_team_ids: vec![
                TeamId::from("T_P1"),
                TeamId::from("T_P2"),
                TeamId::from("T_P3"),
            ],
            ..Default::default()
        };
        let ext_pub = Conversation {
            id: ChannelId::from("C_EXT_PUB"),
            name: None,
            is_channel: true,
            is_ext_shared: true,
            ..Default::default()
        };
        let org_ch = Conversation {
            id: ChannelId::from("C_ORG_ONLY"),
            name: Some("org-news".into()),
            is_channel: true,
            is_org_shared: true,
            ..Default::default()
        };
        let shared_ch = Conversation {
            id: ChannelId::from("C_SHARED_ONLY"),
            name: Some("shared-room".into()),
            is_channel: true,
            is_shared: true,
            ..Default::default()
        };
        fx.dms.push(ext_im.clone());
        fx.channels
            .extend([ext_priv.clone(), ext_pub.clone(), org_ch, shared_ch]);

        let fx_arc = Arc::new(fx);
        let mounted: Rc<RefCell<Option<Entity<ToolsPage>>>> = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let page = ToolsPage::new(fx_arc.clone(), window, cx);
            cx.subscribe(&page, move |_, _, ev: &ToolsPageEvent, _| {
                let tag = match ev {
                    ToolsPageEvent::RefreshConnectInvites => "refresh",
                    ToolsPageEvent::OpenChannel(_) => "open_ch",
                    _ => "other",
                };
                ev_sub.borrow_mut().push(tag);
            })
            .detach();
            *slot.borrow_mut() = Some(page.clone());
            Root::new(page, window, cx)
        });
        let page = mounted.borrow_mut().take().expect("ToolsPage");

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            page.update(cx, |p, _| {
                let apps = p.apps("");
                assert!(
                    apps.iter()
                        .any(|(uid, name, _)| uid.is_none() && name == "Orphan Bot"),
                    "bot-only profile must appear with None user_id"
                );
                assert!(
                    apps.iter()
                        .any(|(uid, _, _)| uid.as_ref() == Some(&ext_app_uid)),
                    "external app user must appear in Installed apps"
                );
                assert_eq!(
                    p.connect_channel_display(&ext_im).0,
                    IconName::MessageSquare
                );
                assert_eq!(p.connect_channel_display(&ext_priv).0, IconName::Lock);
                assert_eq!(p.connect_channel_display(&ext_pub).0, IconName::Hash);
                assert!(
                    p.slash_commands("pager")
                        .iter()
                        .any(|(name, _, desc)| name == "/pager" && desc == "Pager")
                );
            });

            // Empty-filter states across all three tabs.
            let filter = page.read(cx).filter.clone();
            filter.update(cx, |s, cx| s.set_value("zzz-no-such-match", window, cx));
            for tab in [ToolsTab::Apps, ToolsTab::Commands, ToolsTab::Connect] {
                page.update(cx, |p, cx| {
                    p.tab = tab;
                    cx.notify();
                });
                let _ = window.draw(cx);
            }
            page.update(cx, |p, cx| {
                let needle = p.needle(cx);
                assert!(p.apps(&needle).is_empty());
                assert!(p.slash_commands(&needle).is_empty());
                assert!(p.connect_channels(&needle).is_empty());
            });

            // Clear filter and render Connect tab with empty invites, then non-pending/unknown invite.
            filter.update(cx, |s, cx| s.set_value("", window, cx));
            page.update(cx, |p, cx| {
                p.tab = ToolsTab::Connect;
                p.set_connect_invites(Ok(Vec::new()), cx);
            });
            let _ = window.draw(cx);
            page.update(cx, |p, cx| {
                p.set_connect_invites(
                    Ok(vec![slackless_core::api::ConnectInvite {
                        id: "I_MISC".into(),
                        channel_name: None,
                        direction: "other".into(),
                        status: String::new(),
                        ..Default::default()
                    }]),
                    cx,
                );
            });
            let _ = window.draw(cx);

            // Workspace swap clears cached connect_invites and emits RefreshConnectInvites.
            let mut other_fx = crate::fixtures::load();
            other_fx.teams = vec![Team {
                id: TeamId::from("T_OTHER"),
                name: "Other".into(),
                domain: "other".into(),
                ..Default::default()
            }];
            other_fx.set_rail_workspaces(vec![other_fx.teams[0].clone()]);
            page.update(cx, |p, cx| {
                p.set_fixtures(Arc::new(other_fx), cx);
                assert!(p.connect_invites.is_none());
            });
            let mut no_team_fx = crate::fixtures::load();
            no_team_fx.teams.clear();
            no_team_fx.set_rail_workspaces(Vec::new());
            page.update(cx, |p, cx| {
                p.set_fixtures(Arc::new(no_team_fx), cx);
                assert_eq!(
                    p.format_app_link(&ext_app_uid),
                    "slack://app?id=U_EXT_APP&tab=home"
                );
            });
        });
        vcx.run_until_parked();
        assert!(
            events.borrow().contains(&"refresh"),
            "switching workspace on Connect tab must emit RefreshConnectInvites"
        );
    }

    #[gpui_kit::gpui::test]
    fn tools_page_unicode_case_insensitive_search(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fx = crate::fixtures::load();
        fx.teams = vec![
            Team {
                id: TeamId::from("T_OWN"),
                name: "Own".into(),
                domain: "own".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::from("T_OST"),
                name: "Östergötland".into(),
                domain: "ostergotland".into(),
                ..Default::default()
            },
        ];
        fx.set_rail_workspaces(vec![fx.teams[0].clone()]);
        fx.users_mut().push(User {
            id: UserId::from("U_CAFE"),
            name: "cafe-bot".into(),
            real_name: Some("Café Assistant".into()),
            is_app_user: true,
            profile: Profile {
                title: Some("Östergötland concierge".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        fx.app_commands.push(AppCommand {
            name: "/café".into(),
            usage: "[Örebro]".into(),
            description: "Order Café".into(),
            app_id: Some("A_CAFE".into()),
            app_name: Some("Café".into()),
        });
        fx.channels.push(Conversation {
            id: ChannelId::from("C_OST"),
            name: Some("Östergötland-Ops".into()),
            is_channel: true,
            is_ext_shared: true,
            ..Default::default()
        });

        let fx_arc = Arc::new(fx);
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let page = ToolsPage::new(fx_arc.clone(), window, cx);
            *slot.borrow_mut() = Some(page.clone());
            Root::new(page, window, cx)
        });
        let page = mounted.borrow_mut().take().expect("ToolsPage");

        vcx.update(|window, cx| {
            let filter = page.read(cx).filter.clone();

            // Uppercase Unicode needle `Ö` lowercases to `ö` and matches `Östergötland`.
            filter.update(cx, |s, cx| s.set_value("Ö", window, cx));
            page.update(cx, |p, cx| {
                let needle = p.needle(cx);
                assert_eq!(needle, "ö");
                assert!(
                    p.external_orgs(&needle)
                        .iter()
                        .any(|t| t.name == "Östergötland")
                );
                assert!(
                    p.connect_channels(&needle)
                        .iter()
                        .any(|c| c.id.as_str() == "C_OST")
                );
                assert!(
                    p.apps(&needle)
                        .iter()
                        .any(|(uid, _, _)| uid.as_ref().map(|u| u.as_str()) == Some("U_CAFE"))
                );
                assert!(
                    p.slash_commands(&needle)
                        .iter()
                        .any(|(name, _, _)| name == "/café")
                );
            });

            // Lowercase `é` and uppercase `É` both match `Café`.
            filter.update(cx, |s, cx| s.set_value("É", window, cx));
            page.update(cx, |p, cx| {
                let needle = p.needle(cx);
                assert_eq!(needle, "é");
                assert!(
                    p.apps(&needle)
                        .iter()
                        .any(|(_, name, _)| name == "Café Assistant")
                );
                assert!(
                    p.slash_commands(&needle)
                        .iter()
                        .any(|(name, _, _)| name == "/café")
                );
            });
        });
    }

    #[gpui_kit::gpui::test]
    fn tools_page_connect_filter_filters_pending_invitations(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fx_arc = Arc::new(crate::fixtures::load());
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let page = ToolsPage::new(fx_arc.clone(), window, cx);
            *slot.borrow_mut() = Some(page.clone());
            Root::new(page, window, cx)
        });
        let page = mounted.borrow_mut().take().expect("ToolsPage");

        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.tab = ToolsTab::Connect;
                p.set_connect_invites(
                    Ok(vec![
                        slackless_core::api::ConnectInvite {
                            id: "I_ALPHA".into(),
                            channel_name: Some("alpha-partner".into()),
                            direction: "incoming".into(),
                            status: "pending".into(),
                            inviting_team_name: Some("Östergötland Co".into()),
                            ..Default::default()
                        },
                        slackless_core::api::ConnectInvite {
                            id: "I_BETA".into(),
                            channel_name: Some("beta-vendor".into()),
                            direction: "outgoing".into(),
                            status: "approved".into(),
                            recipient_email: Some("ops@beta.test".into()),
                            ..Default::default()
                        },
                    ]),
                    cx,
                );
            });
            let _ = window.draw(cx);
        });

        assert!(vcx.debug_bounds("tools-connect-invite-I_ALPHA").is_some());
        assert!(vcx.debug_bounds("tools-connect-invite-I_BETA").is_some());

        for (query, expect_alpha, expect_beta) in [
            ("alpha-partner", true, false),
            ("ÖSTERGÖTLAND", true, false),
            ("ops@beta.test", false, true),
            ("outgoing", false, true),
            ("approved", false, true),
            ("no-such-invite", false, false),
        ] {
            vcx.update(|window, cx| {
                let filter = page.read(cx).filter.clone();
                filter.update(cx, |s, cx| s.set_value(query, window, cx));
                let _ = window.draw(cx);
            });
            assert_eq!(
                vcx.debug_bounds("tools-connect-invite-I_ALPHA").is_some(),
                expect_alpha,
                "query {query:?} alpha visibility mismatch"
            );
            assert_eq!(
                vcx.debug_bounds("tools-connect-invite-I_BETA").is_some(),
                expect_beta,
                "query {query:?} beta visibility mismatch"
            );
        }
    }
}
