//! The profile pane (right-hand panel, in place of the thread panel): large avatar, name and
//! pronouns, title, custom status, presence, local time, contact information and the
//! workspace's custom "About me" fields. Opened from the conversation header's peer avatar /
//! name, and for the signed-in user from the title-bar menu.
//!
//! `ProfilePanel::new(Arc<Fixtures>, &mut App) -> Entity<ProfilePanel>`
//! `ProfilePanel::open(&mut self, UserId, back: bool, &mut Context<Self>)`
//! `ProfilePanel::set_self_state(&mut self, SelfState, &mut Context<Self>)`
//! emits `ProfileEvent::Close` / `ProfileEvent::Back` / `ProfileEvent::Message(UserId)` /
//! `ProfileEvent::EditStatus`

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, AppContext as _, Context, Div, Entity, EventEmitter, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use slackless_core::types::{Presence, Team, UserId};

use crate::fixtures::Fixtures;
use crate::messages::{clock, local_offset_now, now_secs};
use crate::status::SelfState;

pub enum ProfileEvent {
    Close,
    /// Return to the pane the profile was opened over (the thread).
    Back,
    /// Open the DM with this user.
    Message(UserId),
    /// The signed-in user's "Set a status".
    EditStatus,
    /// The signed-in user's "Edit profile".
    EditProfile,
}

struct LoadedProfile {
    pronouns: Option<String>,
    fields: Vec<(String, String)>,
    locked_fields: Vec<(String, String)>,
}

pub struct ProfilePanel {
    fixtures: Arc<Fixtures>,
    user: Option<UserId>,
    /// Opened over another pane: the header leads with Slack's back chevron.
    back: bool,
    self_state: SelfState,
    /// Live-hydrated pronouns, custom fields & SCIM/admin lock metadata from
    /// `users.profile.get` + `team.profile.get` (`F-SHELL-005`).
    loaded_profiles: HashMap<UserId, LoadedProfile>,
    /// Preview own profile as teammates see it (`F-SHELL-006`).
    preview_as_other: bool,
    /// Whether the signed-in user's pronouns are displayed publicly (`F-SHELL-010`, default true).
    show_pronouns: bool,
}

impl EventEmitter<ProfileEvent> for ProfilePanel {}

impl ProfilePanel {
    pub fn new(fixtures: Arc<Fixtures>, cx: &mut App) -> Entity<ProfilePanel> {
        cx.new(|_| ProfilePanel {
            fixtures,
            user: None,
            back: false,
            self_state: SelfState::default(),
            loaded_profiles: HashMap::new(),
            preview_as_other: false,
            show_pronouns: true,
        })
    }

    /// Read live-hydrated pronouns & custom fields for `user`, if fetched.
    pub fn loaded_profile(&self, user: &UserId) -> (Option<String>, Vec<(String, String)>) {
        self.loaded_profiles
            .get(user)
            .map(|p| (p.pronouns.clone(), p.fields.clone()))
            .unwrap_or_default()
    }

    /// Read live-hydrated SCIM/admin locked field metadata for `user` (`F-SHELL-005`).
    pub fn loaded_locked_fields(&self, user: &UserId) -> Vec<(String, String)> {
        self.loaded_profiles
            .get(user)
            .map(|p| p.locked_fields.clone())
            .unwrap_or_default()
    }

    /// Store live custom fields, pronouns & locked-field metadata hydrated from
    /// `users.profile.get` + `team.profile.get`.
    pub fn set_user_profile(
        &mut self,
        user: UserId,
        pronouns: Option<String>,
        fields: Vec<(String, String)>,
        locked_fields: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        self.loaded_profiles.insert(
            user,
            LoadedProfile {
                pronouns,
                fields,
                locked_fields,
            },
        );
        cx.notify();
    }

    /// Update pronoun visibility preference (`F-SHELL-010`).
    pub fn set_show_pronouns(&mut self, show: bool, cx: &mut Context<Self>) {
        if self.show_pronouns != show {
            self.show_pronouns = show;
            cx.notify();
        }
    }

    /// Live refresh: the shown profile stays open, drawn from `fixtures`.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        cx.notify();
    }

    /// Show `user`'s profile; `back` when it opens over another pane that its back
    /// chevron returns to.
    pub fn open(&mut self, user: UserId, back: bool, cx: &mut Context<Self>) {
        self.user = Some(user);
        self.back = back;
        self.preview_as_other = false;
        cx.notify();
    }

    pub fn set_self_state(&mut self, state: SelfState, cx: &mut Context<Self>) {
        self.self_state = state;
        cx.notify();
    }
}

/// Custom status shortcode (colons trimmed), text, automatic source & expiration derived for a user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DerivedStatus {
    pub emoji: String,
    pub text: String,
    pub source: crate::status::StatusSource,
    pub expiration: Option<i64>,
}

/// Shared user-profile summary derived from workspace [`Fixtures`], [`SelfState`], and optional
/// live-hydrated pronouns; consumed by both [`ProfilePanel`] and [`crate::hover_card`].
pub(crate) struct DerivedUserProfile {
    pub name: String,
    pub pronouns: Option<String>,
    pub title: Option<String>,
    pub away: bool,
    /// `Some(active)` for an undeleted resolved user; `None` when unresolved or deactivated.
    pub active: Option<bool>,
    pub status: Option<DerivedStatus>,
    /// `("4:12 PM local time", Some("2 hours ahead"))` when the user's timezone offset is known.
    pub local_time: Option<(String, Option<String>)>,
    pub is_self: bool,
    pub is_bot: bool,
    pub can_message: bool,
    /// True when the user belongs to an external Slack Connect organization (`F-COLLAB-800`).
    pub is_external: bool,
    /// Resolved external organization record, when available.
    pub external_team: Option<Team>,
}

/// Derive a user's display name, pronouns, title, presence, unexpired status, and local time.
pub(crate) fn derive_user_profile(
    fixtures: &Fixtures,
    self_state: &SelfState,
    user_id: &UserId,
    loaded_pronouns: Option<&str>,
) -> DerivedUserProfile {
    let is_self = *user_id == fixtures.self_user;
    let user = fixtures.user(user_id);
    let is_bot = user.is_some_and(|u| u.is_bot || u.is_app_user);
    let name = user
        .map(|user| fixtures.name_of(user).to_owned())
        .unwrap_or_else(|| user_id.as_str().to_owned());
    let pronouns = match loaded_pronouns {
        Some(p) => {
            let trimmed = p.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        None => user
            .and_then(|u| u.profile.pronouns.as_deref())
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                fixtures
                    .profile_extras
                    .get(user_id)
                    .and_then(|extras| extras.pronouns.clone())
            }),
    };
    let title = user
        .and_then(|user| user.profile.title.clone())
        .filter(|title| !title.is_empty());
    let away = if is_self {
        self_state.away
    } else {
        matches!(fixtures.presence(user_id), Some(Presence::Away) | None)
    };
    let active = user.filter(|user| !user.deleted).map(|_| !away);
    let now = now_secs();
    let status = if is_self {
        self_state
            .status
            .as_ref()
            .filter(|status| status.expiration.is_none_or(|end| end == 0 || end > now))
            .map(|status| DerivedStatus {
                emoji: status.emoji.trim().trim_matches(':').trim().to_owned(),
                text: status.text.clone(),
                source: status.source,
                expiration: status.expiration.filter(|&ts| ts > 0),
            })
    } else {
        user.and_then(|user| {
            let profile = &user.profile;
            let unexpired = profile
                .status_expiration
                .is_none_or(|end| end == 0 || end > now);
            let text = profile.status_text.clone().unwrap_or_default();
            let emoji = profile
                .status_emoji
                .as_deref()
                .unwrap_or_default()
                .trim()
                .trim_matches(':')
                .trim()
                .to_owned();
            if unexpired && (!text.is_empty() || !emoji.is_empty()) {
                let source = crate::status::infer_profile_status_source(profile, &emoji, &text);
                Some(DerivedStatus {
                    emoji,
                    text,
                    source,
                    expiration: profile.status_expiration.filter(|&ts| ts > 0),
                })
            } else if profile.huddle_state.as_deref() == Some("in_a_huddle") {
                let exp = profile.huddle_state_expiration_ts.filter(|&ts| ts > 0);
                exp.is_none_or(|ts| ts > now).then(|| DerivedStatus {
                    emoji: "headphones".to_owned(),
                    text: "In a huddle".to_owned(),
                    source: crate::status::StatusSource::Huddle,
                    expiration: exp,
                })
            } else {
                None
            }
        })
    };
    let local_time = user.and_then(|user| user.tz_offset).map(local_time);
    let is_external = !is_self && fixtures.is_external_user(user_id);
    let external_team = (!is_self)
        .then(|| fixtures.external_team(user_id).cloned())
        .flatten();
    DerivedUserProfile {
        name,
        pronouns,
        title,
        away,
        active,
        status,
        local_time,
        is_self,
        is_bot,
        can_message: !is_self && user.is_some_and(|user| !user.deleted),
        is_external,
        external_team,
    }
}

/// `4:12 PM local time`, plus how far it is from this machine's clock.
fn local_time(offset: i64) -> (String, Option<String>) {
    let now = now_secs();
    let time = format!("{} local time", clock(now, Some(offset)));
    let diff = (offset - local_offset_now()) / 3_600;
    let relative = match diff {
        0 => None,
        1 => Some("1 hour ahead".to_owned()),
        -1 => Some("1 hour behind".to_owned()),
        d if d > 0 => Some(format!("{d} hours ahead")),
        d => Some(format!("{} hours behind", -d)),
    };
    (time, relative)
}

/// A labeled detail line with a leading icon.
fn detail(icon: IconName, text: String, color: Hsla, muted: Hsla) -> Div {
    h_flex()
        .items_center()
        .gap_2()
        .text_sm()
        .text_color(color)
        .child(Icon::new(icon).text_color(muted).size(px(16.)))
        .child(text)
}

/// An outlined action button under the name.
fn action(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    border: Hsla,
    hover: Hsla,
) -> Stateful<Div> {
    h_flex()
        .id(id)
        .items_center()
        .gap_1p5()
        .px_3()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(border)
        .cursor_pointer()
        .text_sm()
        .font_weight(FontWeight::SEMIBOLD)
        .hover(|el| el.bg(hover))
        .child(Icon::new(icon).size(px(14.)))
        .child(label)
}

impl Render for ProfilePanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (background, foreground, muted, border, hover, link, success) = (
            theme.background,
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.accent,
            theme.link,
            theme.success,
        );

        let is_own_profile = self
            .user
            .as_ref()
            .is_some_and(|id| *id == self.fixtures.self_user);
        let previewing = is_own_profile && self.preview_as_other;
        let header = h_flex()
            .h(px(46.))
            .flex_none()
            .px_4()
            .items_center()
            .border_b_1()
            .border_color(border)
            .when(self.back, |header| {
                header.child(
                    div()
                        .id("profile-back")
                        .size(px(28.))
                        .mr_3()
                        .rounded_sm()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|el| el.bg(hover))
                        .child(
                            Icon::new(IconName::ChevronLeft)
                                .text_color(muted)
                                .size(px(16.)),
                        )
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(ProfileEvent::Back))),
                )
            })
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::BOLD)
                    .child("Profile"),
            )
            .when(is_own_profile, |header| {
                header.child(
                    h_flex()
                        .id("profile-view-as")
                        .debug_selector(|| "profile-view-as".to_owned())
                        .items_center()
                        .gap_1()
                        .mr_1()
                        .px_2()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(border)
                        .cursor_pointer()
                        .text_xs()
                        .text_color(if previewing { link } else { muted })
                        .hover(|el| el.bg(hover))
                        .child(Icon::new(IconName::Eye).size(px(12.)))
                        .child(if previewing {
                            "Exit preview"
                        } else {
                            "View as"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.preview_as_other = !this.preview_as_other;
                            cx.notify();
                        })),
                )
            })
            .child(
                div()
                    .id("profile-close")
                    .debug_selector(|| "profile-close".to_owned())
                    .size(px(28.))
                    .rounded_sm()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|el| el.bg(hover))
                    .child(Icon::new(IconName::X).text_color(muted).size(px(16.)))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ProfileEvent::Close))),
            );

        let Some(user) = self
            .user
            .as_ref()
            .and_then(|id| self.fixtures.user(id))
            .cloned()
        else {
            return v_flex().size_full().bg(background).child(header);
        };
        let extras = self.fixtures.profile_extras.get(&user.id);
        let loaded = self.loaded_profiles.get(&user.id);
        let derived = derive_user_profile(
            &self.fixtures,
            &self.self_state,
            &user.id,
            loaded.map(|p| p.pronouns.as_deref().unwrap_or("")),
        );
        let is_self = derived.is_self;
        let is_bot = derived.is_bot;
        let pronouns_hidden = is_self && !self.show_pronouns;
        let pronouns = if pronouns_hidden && previewing {
            None
        } else {
            derived.pronouns
        };
        let locked_field_keys: std::collections::HashSet<String> = loaded
            .map(|p| {
                p.locked_fields
                    .iter()
                    .map(|(k, _)| k.to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        let custom_fields: Vec<(String, String)> = match loaded {
            Some(p) => p.fields.clone(),
            None => extras.map(|e| e.fields.clone()).unwrap_or_default(),
        };
        // The name messages show the person by (full or display name, per the workspace).
        let name = derived.name;
        let real_name = user
            .profile
            .real_name
            .clone()
            .or(user.real_name.clone())
            .unwrap_or_default();

        // Slack's big profile photo (badged with external org icon for Slack Connect people).
        let photo = crate::avatars::with_external_badge(
            &self.fixtures,
            Some(&user.id),
            crate::avatars::user_chip(&self.fixtures, &user.id, 240.),
            240.,
            background,
        );

        let status = derived.status.map(|s| {
            let emoji = (!s.emoji.is_empty()).then(|| {
                if is_self {
                    crate::status::resolve_status_emoji(s.emoji.as_str(), &self.fixtures)
                        .element(px(14.))
                } else {
                    crate::emoji::emoji_element(s.emoji.as_str(), &self.fixtures, px(14.))
                }
            });
            (emoji, s.text, s.source, s.expiration)
        });
        let away = derived.away;
        let is_external = derived.is_external;
        let external_team = derived.external_team.clone();
        let presence = h_flex()
            .items_center()
            .gap_2()
            .text_sm()
            .child(if is_external && !user.deleted {
                div()
                    .size(px(10.))
                    .rounded(px(2.5))
                    .border_1()
                    .border_color(muted)
            } else {
                div()
                    .size(px(10.))
                    .rounded_full()
                    .when(!user.deleted && !away, |dot| dot.bg(success))
                    .when(!user.deleted && away, |dot| {
                        dot.border_1().border_color(muted)
                    })
            })
            // Slack marks deactivated accounts and external members distinctly.
            .child(if user.deleted {
                "Deactivated account"
            } else if is_external {
                "External member"
            } else if away {
                "Away"
            } else {
                "Active"
            })
            .when(is_self, |row| {
                row.children(self.self_state.pause_label().map(|label| {
                    h_flex()
                        .items_center()
                        .gap_1()
                        .text_color(muted)
                        .child(
                            Icon::new(IconName::MoonStar)
                                .text_color(muted)
                                .size(px(12.)),
                        )
                        .child(label)
                }))
            });

        let time = derived.local_time.map(|(time, relative)| {
            let text = match relative {
                Some(relative) => format!("{time} \u{b7} {relative}"),
                None => time,
            };
            detail(IconName::Clock, text, foreground, muted)
        });

        let target = user.id.clone();
        let viewing_self = is_self && !self.preview_as_other;
        let actions = h_flex()
            .gap_2()
            .when(viewing_self, |row| {
                row.child(
                    action(
                        "profile-status",
                        IconName::CircleDot,
                        "Set a status",
                        border,
                        hover,
                    )
                    .debug_selector(|| "profile-status".to_owned())
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ProfileEvent::EditStatus))),
                )
                .child(
                    action(
                        "profile-edit",
                        IconName::Pencil,
                        "Edit profile",
                        border,
                        hover,
                    )
                    .debug_selector(|| "profile-edit".to_owned())
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ProfileEvent::EditProfile))),
                )
            })
            // A deactivated person cannot be messaged.
            .when(!viewing_self && !user.deleted, |row| {
                row.child(
                    action(
                        "profile-message",
                        IconName::MessageSquare,
                        "Message",
                        border,
                        hover,
                    )
                    .debug_selector(|| "profile-message".to_owned())
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(ProfileEvent::Message(target.clone()))
                    })),
                )
            });

        let section = |title: &'static str| {
            div()
                .pt_4()
                .pb_1()
                .font_weight(FontWeight::BOLD)
                .border_t_1()
                .border_color(border)
                .child(title)
        };
        let contact = v_flex()
            .gap_2()
            .child(section("Contact information"))
            .children(user.profile.email.clone().map(|email| {
                v_flex()
                    .child(div().text_xs().text_color(muted).child("Email address"))
                    .child(div().text_sm().text_color(link).child(email))
            }))
            .children(
                user.profile
                    .phone
                    .clone()
                    .filter(|p| !p.is_empty())
                    .map(|phone| {
                        v_flex()
                            .child(div().text_xs().text_color(muted).child("Phone"))
                            .child(div().text_sm().text_color(link).child(phone))
                    }),
            );
        let about = v_flex()
            .gap_2()
            // Like Slack, the section only shows when it has something in it.
            .when(
                user.tz_label.is_some() || !custom_fields.is_empty(),
                |about| about.child(section("About me")),
            )
            .children(user.tz_label.clone().map(|zone| {
                v_flex()
                    .child(div().text_xs().text_color(muted).child("Time zone"))
                    .child(div().text_sm().child(zone))
            }))
            .children(custom_fields.into_iter().map(|(label, value)| {
                let locked = locked_field_keys.contains(&label.to_ascii_lowercase());
                v_flex()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .text_color(muted)
                            .child(label)
                            .when(locked, |row| {
                                row.child(Icon::new(IconName::Lock).size(px(11.)).text_color(muted))
                            }),
                    )
                    .child(div().text_sm().child(value))
            }));

        let body = v_flex()
            .id("profile-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_4()
            .gap_3()
            .when(previewing, |col| {
                col.child(
                    h_flex()
                        .debug_selector(|| "profile-preview-banner".to_owned())
                        .items_center()
                        .gap_2()
                        .px_2p5()
                        .py_1p5()
                        .rounded_md()
                        .border_1()
                        .border_color(link.opacity(0.4))
                        .bg(link.opacity(0.08))
                        .text_xs()
                        .text_color(link)
                        .child(Icon::new(IconName::Eye).size(px(13.)))
                        .child("Previewing how teammates see your profile"),
                )
            })
            .child(h_flex().justify_center().child(photo))
            .child(
                v_flex()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .items_baseline()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(FontWeight::BOLD)
                                    .child(name.clone()),
                            )
                            .when(is_bot, |row| {
                                row.child(
                                    div()
                                        .debug_selector(|| "profile-app-badge".to_owned())
                                        .px_1p5()
                                        .py(px(1.))
                                        .rounded_sm()
                                        .bg(theme.secondary)
                                        .text_size(px(10.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(muted)
                                        .child("APP"),
                                )
                            })
                            .children(pronouns.map(|p| {
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .child(div().text_sm().text_color(muted).child(p))
                                    .when(pronouns_hidden && !previewing, |row| {
                                        row.child(
                                            div()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(theme.secondary)
                                                .text_size(px(10.))
                                                .text_color(muted)
                                                .child("Hidden"),
                                        )
                                    })
                            })),
                    )
                    .when(!real_name.is_empty() && real_name != name, |col| {
                        col.child(div().text_sm().text_color(muted).child(real_name.clone()))
                    })
                    .children(
                        user.profile
                            .title
                            .clone()
                            .map(|title| div().text_sm().child(title)),
                    ),
            )
            .when(is_external, |col| {
                let org_label = external_team
                    .as_ref()
                    .map(|t| format!("External · {}", t.name))
                    .unwrap_or_else(|| "External organization".to_owned());
                let org_domain = external_team
                    .as_ref()
                    .filter(|t| !t.domain.is_empty())
                    .map(|t| format!("{}.slack.com", t.domain));
                let verified = external_team.as_ref().is_some_and(|t| t.is_verified);
                col.child(
                    v_flex()
                        .debug_selector(|| "profile-external-card".to_owned())
                        .gap_1()
                        .p_2p5()
                        .rounded_md()
                        .border_1()
                        .border_color(border)
                        .bg(theme.secondary.opacity(0.45))
                        .child(
                            h_flex()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .child(if let Some(ref team) = external_team {
                                    div()
                                        .flex_none()
                                        .child(crate::channel_details::org_chip(team, 20.))
                                        .into_any_element()
                                } else {
                                    Icon::new(IconName::Building2)
                                        .flex_none()
                                        .size(px(15.))
                                        .text_color(muted)
                                        .into_any_element()
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(org_label),
                                )
                                .when(verified, |row| {
                                    row.child(
                                        h_flex()
                                            .flex_none()
                                            .items_center()
                                            .gap_0p5()
                                            .px_1()
                                            .rounded_sm()
                                            .bg(link.opacity(0.14))
                                            .text_size(px(10.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(link)
                                            .child(Icon::new(IconName::Check).size(px(10.)))
                                            .child("Verified"),
                                    )
                                }),
                        )
                        .when_some(org_domain, |box_el, domain| {
                            box_el.child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(domain),
                            )
                        })
                        .child(div().text_xs().text_color(muted).child(
                            "External person · Profile details managed by their organization",
                        )),
                )
            })
            .children(status.map(|(glyph, text, source, expiration)| {
                let meta = match (
                    source.badge_label(),
                    expiration.map(|ts| format!("Clears at {}", clock(ts, None))),
                ) {
                    (Some(src), Some(exp)) => {
                        format!("{src} \u{b7} {exp} \u{b7} Visible to workspace")
                    }
                    (Some(src), None) => format!("{src} \u{b7} Visible to workspace"),
                    (None, Some(exp)) => format!("{exp} \u{b7} Visible to workspace"),
                    (None, None) => "Visible to workspace".to_owned(),
                };
                v_flex()
                    .gap_0p5()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .bg(hover)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .children(glyph)
                            .child(text),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .text_color(muted)
                            .when(source.is_automatic(), |row| {
                                row.child(
                                    Icon::new(IconName::Sparkles)
                                        .flex_none()
                                        .size(px(11.))
                                        .text_color(muted),
                                )
                            })
                            .child(div().flex_1().min_w_0().child(meta)),
                    )
            }))
            .child(presence)
            .children(time)
            .child(actions)
            .child(contact)
            .child(about);

        v_flex()
            .size_full()
            .bg(background)
            .child(header)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use slackless_core::types::{Profile, User};

    use super::*;

    #[test]
    fn derive_user_profile_handles_expired_status_huddle_fallback_emoji_only_and_cleared_pronouns()
    {
        let mut fixtures = crate::fixtures::load();
        let me = fixtures.self_user.clone();
        let peer = UserId::from("U_PEER");
        let emoji_peer = UserId::from("U_EMOJI");
        let gone = UserId::from("U_GONE");
        let future = now_secs() + 3_600;
        let past = now_secs() - 60;

        fixtures.users_mut().extend([
            User {
                id: peer.clone(),
                name: "peer".into(),
                real_name: Some("Peer Example".into()),
                profile: Profile {
                    pronouns: Some("they/them".into()),
                    status_text: Some("Old meeting".into()),
                    status_emoji: Some(":calendar:".into()),
                    status_expiration: Some(past),
                    huddle_state: Some("in_a_huddle".into()),
                    huddle_state_expiration_ts: Some(future),
                    ..Default::default()
                },
                ..Default::default()
            },
            User {
                id: emoji_peer.clone(),
                name: "emo".into(),
                profile: Profile {
                    status_text: Some(String::new()),
                    status_emoji: Some(":palm_tree:".into()),
                    status_expiration: Some(0),
                    ..Default::default()
                },
                ..Default::default()
            },
            User {
                id: gone.clone(),
                name: "gone".into(),
                deleted: true,
                ..Default::default()
            },
        ]);

        // 1. Expired custom status must fall through to active huddle status.
        let self_state = SelfState {
            status: Some(crate::status::UserStatus {
                emoji: ":coffee:".into(),
                text: "Expired break".into(),
                clear_after: 0,
                pause: false,
                expiration: Some(past),
                source: crate::status::StatusSource::Manual,
            }),
            ..Default::default()
        };
        let d_peer = derive_user_profile(&fixtures, &self_state, &peer, None);
        let st = d_peer
            .status
            .expect("expired custom status must fall back to active huddle");
        assert_eq!(st.emoji, "headphones");
        assert_eq!(st.text, "In a huddle");
        assert_eq!(d_peer.pronouns.as_deref(), Some("they/them"));

        // 2. Explicit empty loaded_pronouns (`Some("")`) must NOT resurrect stale fixture pronouns.
        let d_cleared = derive_user_profile(&fixtures, &self_state, &peer, Some(""));
        assert_eq!(d_cleared.pronouns, None);

        // 3. Emoji-only status is preserved when unexpired.
        let d_emoji = derive_user_profile(&fixtures, &self_state, &emoji_peer, None);
        let st_emoji = d_emoji.status.expect("emoji-only status must be kept");
        assert_eq!(st_emoji.emoji, "palm_tree");
        assert_eq!(st_emoji.text, "");

        // 4. Expired self status is omitted.
        let d_self = derive_user_profile(&fixtures, &self_state, &me, None);
        assert!(d_self.is_self);
        assert!(d_self.status.is_none());
        assert!(!d_self.can_message);

        // 5. Deactivated user cannot be messaged and has `active == None`.
        let d_gone = derive_user_profile(&fixtures, &self_state, &gone, None);
        assert_eq!(d_gone.active, None);
        assert!(!d_gone.can_message);
    }

    #[gpui_kit::gpui::test]
    fn profile_panel_renders_self_preview_external_and_bot_and_emits_events(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{Modifiers, VisualTestContext, size};
        use std::cell::RefCell;
        use std::rc::Rc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fixtures = crate::fixtures::load();
        let me = fixtures.self_user.clone();
        let ext_id = UserId::from("U_EXT_PROFILE");
        let bot_id = UserId::from("U_BOT_PROFILE");
        fixtures.teams.push(slackless_core::types::Team {
            id: "T_PARTNER".into(),
            name: "Partner Corp".into(),
            domain: "partner".into(),
            is_verified: true,
            ..Default::default()
        });
        fixtures.users_mut().extend([
            User {
                id: ext_id.clone(),
                name: "partner_dev".into(),
                real_name: Some("Partner Dev".into()),
                team_id: Some("T_PARTNER".into()),
                tz_label: Some("Pacific Standard Time".into()),
                tz_offset: Some(-28_800),
                profile: Profile {
                    title: Some("Staff Engineer".into()),
                    email: Some("dev@partner.example".into()),
                    phone: Some("+1-555-0100".into()),
                    pronouns: Some("she/her".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            User {
                id: bot_id.clone(),
                name: "deploy_bot".into(),
                is_bot: true,
                ..Default::default()
            },
        ]);
        let fixtures = Arc::new(fixtures);

        let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_cb = events.clone();
        let slot = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let fx_in = fixtures.clone();
        let win = cx.open_window(size(px(420.), px(900.)), move |window, cx| {
            let panel = ProfilePanel::new(fx_in, cx);
            cx.subscribe(&panel, move |_, _, ev: &ProfileEvent, _| {
                let tag = match ev {
                    ProfileEvent::Close => "close",
                    ProfileEvent::Message(_) => "message",
                    ProfileEvent::EditStatus => "edit_status",
                    ProfileEvent::EditProfile => "edit_profile",
                    ProfileEvent::Back => "back",
                };
                ev_cb.borrow_mut().push(tag);
            })
            .detach();
            *slot_in.borrow_mut() = Some(panel.clone());
            gpui_kit::base::Root::new(panel, window, cx)
        });
        let panel = slot.borrow_mut().take().expect("mounted ProfilePanel");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        // 1. Own profile with automatic status, pause badge, hidden pronouns, and locked custom field.
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.set_show_pronouns(false, cx);
                p.set_self_state(
                    SelfState {
                        status: Some(crate::status::UserStatus {
                            emoji: ":calendar:".into(),
                            text: "In a meeting".into(),
                            clear_after: 0,
                            pause: true,
                            expiration: Some(now_secs() + 1_800),
                            source: crate::status::StatusSource::Calendar,
                        }),
                        paused_until: Some(now_secs() + 1_800),
                        away: false,
                        ..Default::default()
                    },
                    cx,
                );
                p.set_user_profile(
                    me.clone(),
                    Some("they/them".into()),
                    vec![("Department".into(), "Core".into())],
                    vec![("Department".into(), "Core".into())],
                    cx,
                );
                p.open(me.clone(), false, cx);
            });
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("profile-status").is_some());
        assert!(vcx.debug_bounds("profile-edit").is_some());
        assert!(vcx.debug_bounds("profile-preview-banner").is_none());

        let status_pt = vcx
            .debug_bounds("profile-status")
            .expect("status btn")
            .center();
        vcx.simulate_click(status_pt, Modifiers::default());
        let edit_pt = vcx.debug_bounds("profile-edit").expect("edit btn").center();
        vcx.simulate_click(edit_pt, Modifiers::default());
        // Toggle View As preview -> banner appears and self buttons swap to Message.
        let view_as_pt = vcx
            .debug_bounds("profile-view-as")
            .expect("view-as btn")
            .center();
        vcx.simulate_click(view_as_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("profile-preview-banner").is_some());
        assert!(vcx.debug_bounds("profile-edit").is_none());
        assert!(vcx.debug_bounds("profile-message").is_some());

        // 2. External verified user renders external org card and emits Message on click.
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| p.open(ext_id.clone(), true, cx));
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("profile-external-card").is_some());
        assert!(vcx.debug_bounds("profile-app-badge").is_none());
        let msg_pt = vcx
            .debug_bounds("profile-message")
            .expect("message btn")
            .center();
        vcx.simulate_click(msg_pt, Modifiers::default());

        // 3. Bot user renders APP badge; close button emits Close.
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| p.open(bot_id.clone(), false, cx));
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("profile-app-badge").is_some());
        let close_pt = vcx
            .debug_bounds("profile-close")
            .expect("close btn")
            .center();
        vcx.simulate_click(close_pt, Modifiers::default());
        vcx.run_until_parked();

        assert_eq!(
            *events.borrow(),
            vec!["edit_status", "edit_profile", "message", "close"]
        );
    }
}
