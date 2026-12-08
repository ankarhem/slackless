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
        self.filter.read(cx).value().trim().to_ascii_lowercase()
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
                || name.to_ascii_lowercase().contains(needle)
                || title.to_ascii_lowercase().contains(needle)
        });
        list.sort_by_key(|a| a.1.to_ascii_lowercase());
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
                    || name.to_ascii_lowercase().contains(needle)
                    || usage.to_ascii_lowercase().contains(needle)
                    || desc.to_ascii_lowercase().contains(needle)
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
                        .to_ascii_lowercase()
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
                    || t.name.to_ascii_lowercase().contains(needle)
                    || t.domain.to_ascii_lowercase().contains(needle)
            })
            .collect()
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
                        for (ix, inv) in invites.iter().enumerate() {
                            let inv_id = inv.id.clone();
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
                        let owner = self.fixtures.channel_owner_team(ch);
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
    }
}
