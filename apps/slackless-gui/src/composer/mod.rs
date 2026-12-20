//! Message composer, behaving like Slack's: a WYSIWYG draft (bold, italic, strikethrough,
//! code and links render in place, with no markers), lists, quotes and code blocks, and
//! completion menus for `@people`, `#channels`, `:emoji:` and `/commands`. Used by the main
//! column and the thread panel.
//!
//! The draft is edited in a gpui-kit textarea, but what it *is* lives in [`Editor`]: see
//! `editor/mod.rs` for that split and why. `composer/sync.rs` keeps the two in step: typing
//! reaches the model through `Composer::on_edits`, and everything the model changes on its
//! own goes back to the textarea through `Composer::push`.
//!
//! Enter sends and Shift+Enter breaks the line (Preferences can make Enter break the line
//! and Cmd+Enter send); inside a list, quote or code block Enter continues the block. A
//! sent draft is emitted as [`ComposerEvent::Submit`] with its `rich_text` block, or as
//! [`ComposerEvent::SlashCommand`] when it is a `/name args` line. The chevron beside Send
//! opens the schedule menu ([`ComposerEvent::Schedule`]). The root keeps per-conversation
//! drafts as mrkdwn through [`Composer::text`] / [`Composer::load_draft`].

mod attachments;
mod clips;
mod keys;
mod menu;
mod menu_view;
mod snippet;
mod submit;
mod sync;
mod tokens;
mod toolbar;
mod view;

#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{InputEditsEvent, InputState, TextareaState};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, Focusable as _, Image,
    IntoElement as _, ParentElement as _, Pixels, Point, RenderImage, ScrollHandle, SharedString,
    StyleRefinement, Styled as _, Subscription, Task, Window, div, px,
};
use slackless_core::api::{GifItem, MessageContent};
use slackless_core::huddle::{AudioClipRecorder, VideoClipRecorder};
use slackless_core::types::{ChannelId, Message};

use crate::drafts::SendLater;
use crate::editor::{Atom, Editor, from_mrkdwn, from_rich_text};
use crate::emoji::EmojiChoice;
use crate::fixtures::Fixtures;
use crate::slash::Invocation;
use menu::Menu;
use tokens::Palette;

pub use submit::content_of;

/// Slack's per-file upload cap (1 GiB, `F-CORE-123`).
pub const MAX_UPLOAD_BYTES: u64 = 1024 * 1024 * 1024;

static NEXT_ATTACHMENT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn next_attachment_id() -> u64 {
    NEXT_ATTACHMENT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A file or clipboard image staged in the composer, waiting to upload on send.
#[derive(Clone)]
pub struct PendingAttachment {
    pub id: u64,
    pub filename: String,
    pub bytes: Vec<u8>,
    /// Thumbnail preview for pasted screenshots and attached image files.
    pub preview: Option<Arc<Image>>,
}

impl PendingAttachment {
    pub(crate) fn new(filename: String, bytes: Vec<u8>, preview: Option<Arc<Image>>) -> Self {
        Self {
            id: next_attachment_id(),
            filename,
            bytes,
            preview,
        }
    }
}

pub enum ComposerEvent {
    /// The message the user sent, never blank. The composer has already cleared itself.
    Submit(MessageContent),
    /// One or more attached files sent, with optional message text. The composer has cleared.
    SubmitWithFiles {
        content: Option<MessageContent>,
        files: Vec<PendingAttachment>,
    },
    /// The emoji button was clicked at this window position.
    OpenEmojiPicker(Point<Pixels>),
    /// `+` -> `GIF` was clicked: open the picker directly on the GIFs tab.
    OpenGifPicker(Point<Pixels>),
    /// A `/command` draft was sent (composer already cleared).
    SlashCommand(Invocation),
    /// The draft, as mrkdwn, was scheduled for later (composer already cleared).
    Schedule { text: String, when: SendLater },
    /// The user chose "Custom time..." in the Schedule Send menu (draft kept until confirmed).
    ScheduleCustom(String),
    /// Up was pressed in an empty draft: edit the user's last message here.
    EditLast,
    /// The user typed into the draft: tell the conversation they are typing (emitted at most
    /// every [`TYPING_EVERY`]).
    Typing,
    /// Edit mode was cancelled (Cancel button or Esc).
    Cancel,
}

/// How often Slack re-announces that the user is still typing; receivers drop the indicator
/// 5 s after the last announcement.
const TYPING_EVERY: Duration = Duration::from_secs(3);

/// Who Slack's notification bar under the box says is typing.
#[derive(Clone, PartialEq, Debug)]
pub enum TypingNames {
    One(SharedString),
    Two(SharedString, SharedString),
    Several,
}

impl TypingNames {
    /// The line for `names`, earliest typist first; `None` with nobody typing.
    pub fn of(names: &[SharedString]) -> Option<Self> {
        match names {
            [] => None,
            [one] => Some(Self::One(one.clone())),
            [one, other] => Some(Self::Two(one.clone(), other.clone())),
            _ => Some(Self::Several),
        }
    }

    /// Slack's wording (`TypingNames`), with the byte ranges of the names it sets in bold.
    pub(super) fn line(&self) -> (String, Vec<Range<usize>>) {
        match self {
            Self::One(name) => {
                let bold = std::iter::once(0..name.len()).collect();
                (format!("{name} is typing"), bold)
            }
            Self::Two(name, other) => {
                let at = name.len() + " and ".len();
                let text = format!("{name} and {other} are typing");
                (text, vec![0..name.len(), at..at + other.len()])
            }
            Self::Several => ("Several people are typing".to_owned(), Vec::new()),
        }
    }
}

/// Where the thread composer's "Also send" checkbox posts the reply as well.
#[derive(Clone)]
pub enum AlsoSendTarget {
    /// "Also send to #name" (a lock instead of `#` for a private channel).
    Channel { name: SharedString, private: bool },
    /// "Also send as direct message".
    DirectMessage,
}

impl AlsoSendTarget {
    /// Derive the "Also send" target label for `channel` from `fixtures`.
    pub fn for_channel(fixtures: &Fixtures, channel: &ChannelId) -> Option<Self> {
        use slackless_core::types::ConversationKind;
        fixtures
            .conversation(channel)
            .map(|conversation| match conversation.kind() {
                ConversationKind::Im | ConversationKind::Mpim => Self::DirectMessage,
                kind => Self::Channel {
                    name: conversation.name.clone().unwrap_or_default().into(),
                    private: kind == ConversationKind::PrivateChannel,
                },
            })
    }
}

/// Format a `/shrug` invocation body with `SHRUG`.
pub(crate) fn format_shrug(args: &str) -> String {
    if args.is_empty() {
        crate::slash::SHRUG.to_owned()
    } else {
        format!("{args} {}", crate::slash::SHRUG)
    }
}

/// Outgoing message privacy/safety preferences cached as a GPUI global so both the main window
/// and popped-out conversation/thread/huddle windows enforce the same send pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OutgoingGuardPrefs {
    pub strip_tracking_params: bool,
    pub warn_before_sending_secrets: bool,
}

impl Default for OutgoingGuardPrefs {
    fn default() -> Self {
        Self {
            strip_tracking_params: true,
            warn_before_sending_secrets: true,
        }
    }
}

impl gpui_kit::gpui::Global for OutgoingGuardPrefs {}

pub(crate) fn outgoing_guard_prefs(cx: &App) -> OutgoingGuardPrefs {
    cx.try_global::<OutgoingGuardPrefs>()
        .copied()
        .unwrap_or_default()
}

pub(crate) fn set_outgoing_guard_prefs(
    strip_tracking_params: bool,
    warn_before_sending_secrets: bool,
    cx: &mut App,
) {
    cx.set_global(OutgoingGuardPrefs {
        strip_tracking_params,
        warn_before_sending_secrets,
    });
}

const EMOTICON_MAP: [(&str, &str); 13] = [
    (":-)", "slightly_smiling_face"),
    (":)", "slightly_smiling_face"),
    (":-D", "smiley"),
    (":D", "smiley"),
    (":-(", "disappointed"),
    (":(", "disappointed"),
    (";-)", "wink"),
    (";)", "wink"),
    (":-P", "stuck_out_tongue"),
    (":P", "stuck_out_tongue"),
    ("&lt;3", "heart"),
    ("<3", "heart"),
    (":/", "confused"),
];

fn is_mrkdwn_delim(c: char) -> bool {
    matches!(c, '*' | '_' | '~')
}

fn is_plain_left_boundary(prev: Option<char>) -> bool {
    prev.is_none_or(|c| c.is_whitespace() || c == '(')
}

fn is_plain_right_boundary(next: Option<char>) -> bool {
    next.is_none_or(|c| c.is_whitespace() || matches!(c, '.' | ',' | '!' | '?'))
}

/// Formatting delimiters (`*`, `_`, `~`) only act as a left emoticon boundary when preceded by
/// start-of-text, whitespace, or `(` (matching Slack mrkdwn's opening-delimiter rule, where an
/// alphanumeric character like `hello*:)*` does not open formatting).
fn is_emoticon_left_boundary(before: &str) -> bool {
    let prev = before.trim_end_matches(is_mrkdwn_delim).chars().next_back();
    is_plain_left_boundary(prev)
}

/// Formatting delimiters (`*`, `_`, `~`) only act as a right emoticon boundary when followed by
/// end-of-text, whitespace, or trailing punctuation (matching Slack mrkdwn's closing-delimiter
/// rule, where an alphanumeric character like `*:)*world` does not close formatting).
fn is_emoticon_right_boundary(after: &str, trailing_char: Option<char>) -> bool {
    let next = after
        .trim_start_matches(is_mrkdwn_delim)
        .chars()
        .next()
        .or(trailing_char);
    is_plain_right_boundary(next)
}

fn match_emoticon(
    rest: &str,
    allow_html_lt: bool,
    trailing_char: Option<char>,
) -> Option<(&'static str, &'static str)> {
    EMOTICON_MAP.iter().copied().find(|(pat, _)| {
        if !allow_html_lt && *pat == "&lt;3" {
            return false;
        }
        rest.strip_prefix(*pat)
            .is_some_and(|after| is_emoticon_right_boundary(after, trailing_char))
    })
}

/// Match a Slack mrkdwn angle-bracket token (`<https://...|label>`, `<@U...>`, `<#C...>`,
/// `<!here>`, `<!date^...|fallback>`, etc.) while NOT matching a raw `<3` emoticon or
/// ordinary `<` comparisons.
fn match_slack_angle_token(rest: &str) -> Option<usize> {
    let body = rest.strip_prefix('<')?;
    let close = body.find('>')?;
    let inner = &body[..close];
    if inner.is_empty() || inner.contains(['\n', '\r', '<']) {
        return None;
    }
    let is_token = inner.starts_with('@')
        || inner.starts_with('#')
        || inner.starts_with('!')
        || inner.starts_with("http://")
        || inner.starts_with("https://")
        || inner.starts_with("mailto:")
        || inner.starts_with("tel:");
    is_token.then_some(close + 2)
}

/// Match a markdown link `[label](url)` with a recognized URL scheme so emoticons inside link
/// labels stay consistent with `RichTextElement::Link`.
fn match_markdown_link(rest: &str) -> Option<usize> {
    let body = rest.strip_prefix('[')?;
    let mid = body.find("](")?;
    let label = &body[..mid];
    if label.contains(['\n', '\r', '[', ']']) {
        return None;
    }
    let after_open = &body[mid + 2..];
    let close = after_open.find(')')?;
    let url = &after_open[..close];
    if url.is_empty() || url.chars().any(char::is_whitespace) {
        return None;
    }
    let is_url = url.starts_with("http://")
        || url.starts_with("https://")
        || url.starts_with("mailto:")
        || url.starts_with("tel:");
    is_url.then_some(1 + mid + 2 + close + 1)
}

/// Convert common typed emoticons outside inline/fenced code spans and links into Slack
/// `:shortcode:` emoji when Preferences > Appearance > Convert emoticons is enabled (`F-SHELL-091`).
pub(crate) fn convert_emoticons(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_fence = false;
    let mut inline_ticks: usize = 0;
    let mut rest = text;
    while !rest.is_empty() {
        if rest.starts_with('`') {
            let ticks = rest.bytes().take_while(|&b| b == b'`').count();
            out.push_str(&rest[..ticks]);
            rest = &rest[ticks..];
            if in_fence {
                if ticks >= 3 {
                    in_fence = false;
                }
            } else if inline_ticks > 0 {
                if ticks == inline_ticks {
                    inline_ticks = 0;
                }
            } else if ticks >= 3 {
                in_fence = true;
            } else {
                inline_ticks = ticks;
            }
            continue;
        }
        if !in_fence && inline_ticks == 0 {
            if let Some(len) = match_slack_angle_token(rest).or_else(|| match_markdown_link(rest)) {
                out.push_str(&rest[..len]);
                rest = &rest[len..];
                continue;
            }
            if is_emoticon_left_boundary(&out)
                && let Some((pat, name)) = match_emoticon(rest, true, None)
            {
                out.push(':');
                out.push_str(name);
                out.push(':');
                rest = &rest[pat.len()..];
                continue;
            }
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

fn next_element_non_delim_char(
    remaining: &[slackless_core::types::RichTextElement],
) -> Option<char> {
    use slackless_core::types::RichTextElement;

    for el in remaining {
        match el {
            RichTextElement::Text(t) if t.style.is_some_and(|s| s.code) => return Some('`'),
            RichTextElement::Text(t) => {
                if let Some(ch) = t.text.trim_start_matches(is_mrkdwn_delim).chars().next() {
                    return Some(ch);
                }
            }
            _ => return Some('x'),
        }
    }
    None
}

fn convert_emoticons_in_elements(elements: &mut Vec<slackless_core::types::RichTextElement>) {
    use slackless_core::types::RichTextElement;
    use slackless_core::types::rich_text::{EmojiElement, TextElement};

    let taken = std::mem::take(elements);
    let mut out = Vec::with_capacity(taken.len());
    let mut prev_non_delim: Option<char> = None;
    let mut iter = taken.into_iter();
    while let Some(el) = iter.next() {
        let trailing_char = next_element_non_delim_char(iter.as_slice());
        match el {
            RichTextElement::Text(text_el) if !text_el.style.is_some_and(|s| s.code) => {
                let style = text_el.style;
                let mut rest = text_el.text.as_str();
                let mut buf = String::new();
                while !rest.is_empty() {
                    if is_plain_left_boundary(prev_non_delim)
                        && let Some((pat, name)) = match_emoticon(rest, false, trailing_char)
                    {
                        if !buf.is_empty() {
                            out.push(RichTextElement::Text(TextElement {
                                text: std::mem::take(&mut buf),
                                style,
                            }));
                        }
                        out.push(RichTextElement::Emoji(EmojiElement {
                            name: name.to_owned(),
                            unicode: None,
                            skin_tone: None,
                            style,
                        }));
                        prev_non_delim = Some(':');
                        rest = &rest[pat.len()..];
                        continue;
                    }
                    let Some(ch) = rest.chars().next() else {
                        break;
                    };
                    buf.push(ch);
                    if !is_mrkdwn_delim(ch) {
                        prev_non_delim = Some(ch);
                    }
                    rest = &rest[ch.len_utf8()..];
                }
                if !buf.is_empty() {
                    out.push(RichTextElement::Text(TextElement { text: buf, style }));
                }
            }
            RichTextElement::Text(text_el) => {
                prev_non_delim = Some('`');
                out.push(RichTextElement::Text(text_el));
            }
            other => {
                prev_non_delim = Some('x');
                out.push(other);
            }
        }
    }
    *elements = out;
}

fn convert_emoticons_in_blocks(blocks: &mut [slackless_core::types::Block]) {
    for block in blocks {
        if let slackless_core::types::Block::RichText(rich) = block {
            for container in &mut rich.elements {
                match container {
                    slackless_core::types::RichTextContainer::Section(s) => {
                        convert_emoticons_in_elements(&mut s.elements);
                    }
                    slackless_core::types::RichTextContainer::Quote(q) => {
                        convert_emoticons_in_elements(&mut q.elements);
                    }
                    slackless_core::types::RichTextContainer::Header(h) => {
                        convert_emoticons_in_elements(&mut h.elements);
                    }
                    slackless_core::types::RichTextContainer::List(list) => {
                        for item in &mut list.elements {
                            if let slackless_core::types::RichTextContainer::Section(s) = item {
                                convert_emoticons_in_elements(&mut s.elements);
                            }
                        }
                    }
                    slackless_core::types::RichTextContainer::Preformatted(_)
                    | slackless_core::types::RichTextContainer::Divider(_)
                    | slackless_core::types::RichTextContainer::Unknown { .. } => {}
                }
            }
        }
    }
}

/// Strip tracking parameters (`utm_*`, `fbclid`, `gclid`, etc.) from outgoing text and
/// rich-text link elements.
pub(crate) fn strip_tracking_params_in_content(content: &mut MessageContent) {
    if !content.text.is_empty() {
        let cleaned = slackless_core::strip_tracking_params_in_text(&content.text);
        if cleaned != content.text {
            content.text = cleaned;
        }
    }
    for block in &mut content.blocks {
        if let slackless_core::types::Block::RichText(rich) = block {
            for container in &mut rich.elements {
                let elements = match container {
                    slackless_core::types::RichTextContainer::Section(s) => &mut s.elements,
                    slackless_core::types::RichTextContainer::Quote(q) => &mut q.elements,
                    slackless_core::types::RichTextContainer::Preformatted(p) => &mut p.elements,
                    slackless_core::types::RichTextContainer::Header(h) => &mut h.elements,
                    slackless_core::types::RichTextContainer::List(list) => {
                        for item in &mut list.elements {
                            if let slackless_core::types::RichTextContainer::Section(s) = item {
                                for el in &mut s.elements {
                                    if let slackless_core::types::RichTextElement::Link(link) = el {
                                        link.url = slackless_core::strip_tracking_params(&link.url);
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    slackless_core::types::RichTextContainer::Divider(_)
                    | slackless_core::types::RichTextContainer::Unknown { .. } => continue,
                };
                for el in elements {
                    if let slackless_core::types::RichTextElement::Link(link) = el {
                        link.url = slackless_core::strip_tracking_params(&link.url);
                    }
                }
            }
        }
    }
}

/// Apply shared outgoing message transforms (emoticon conversion + tracking-param stripping)
/// respecting active display & privacy preferences.
pub(crate) fn apply_outgoing_transforms(
    content: &mut MessageContent,
    _fixtures: &Fixtures,
    cx: &App,
) {
    if crate::preferences::display_prefs(cx).convert_emoticons {
        let converted = convert_emoticons(&content.text);
        if converted != content.text {
            content.text = converted;
        }
        convert_emoticons_in_blocks(&mut content.blocks);
    }
    if outgoing_guard_prefs(cx).strip_tracking_params {
        strip_tracking_params_in_content(content);
    }
}

/// Open a confirmation dialog when secret-like tokens are detected in an outgoing message.
pub(crate) fn confirm_secret_send_dialog(
    matches: Vec<slackless_core::SecretMatch>,
    window: &mut Window,
    cx: &mut App,
    on_send: impl Fn(&mut Window, &mut App) + 'static,
    on_cancel: impl Fn(&mut Window, &mut App) + 'static,
) {
    use gpui_kit::gpui::{FontWeight, IntoElement as _};

    let matches = Rc::new(matches);
    crate::ui::ConfirmDialog::new(
        "Possible secret detected",
        "This message appears to contain sensitive credentials. Sending it to Slack cannot be undone.",
        "Send anyway",
    )
    .danger()
    .width(px(460.))
    .on_cancel(on_cancel)
    .extra(move |cx| {
        let theme = cx.theme();
        v_flex()
            .gap_1p5()
            .p_2p5()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.45))
            .children(matches.iter().map(|m| {
                h_flex()
                    .justify_between()
                    .gap_2()
                    .text_xs()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.danger)
                            .child(m.kind),
                    )
                    .child(div().text_color(theme.muted_foreground).child(m.preview.clone()))
            }))
            .into_any_element()
    })
    .open(window, cx, on_send);
}

/// Builds the strip Slack draws inside the composer's frame above the formatting bar, its
/// context bar (the Slack Connect notice of a shared channel).
pub type ContextBar = Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>;

/// How far the composer box overlaps its context bar; the bar adds this to its bottom padding
/// so its content stays clear.
pub const BAR_TUCK: f32 = 8.;

/// What the composer prompts with while empty.
pub enum Placeholder {
    /// Plain text: "Message #general", "Jot something down".
    Text(SharedString),
    /// A private channel's "Message 🔒name", the lock drawn as Slack's icon.
    Private(SharedString),
}

/// Recorded video clip awaiting thumbnail selection and confirmation before attaching (`F-COLLAB-099`).
pub(super) struct ClipReview {
    pub filename: String,
    pub bytes: Vec<u8>,
    pub duration_ms: u64,
    pub thumbs: Vec<Arc<RenderImage>>,
    pub selected_thumb: usize,
}

/// An active native audio or video clip recording session inside the composer (`F-CORE-127`, `128`, `131`).
pub(super) enum ActiveClipRecorder {
    Audio(AudioClipRecorder),
    Video {
        recorder: VideoClipRecorder,
        is_screen: bool,
    },
}

/// App/built-in target chosen from the `/` autocomplete menu when disambiguating duplicate
/// slash command names (`F-COLLAB-686`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SelectedSlashTarget {
    pub name: String,
    pub app_id: Option<String>,
    pub app_name: Option<String>,
    pub is_builtin: bool,
}

/// Snapshot of every [`Composer`] field that can influence its laid-out height, so mutations from
/// any submodule (toolbar toggle, attachment staging, text edits, warnings) automatically bust the
/// clean-height cache before the next frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LayoutFingerprint {
    show_toolbar: bool,
    format_markup: bool,
    was_focused: bool,
    edit_mode: bool,
    has_context_bar: bool,
    has_also_send: bool,
    has_pending_gif: bool,
    attachments_len: usize,
    attachments_hash: u64,
    upload_warning_hash: u64,
    external_notice_hash: u64,
    text_len: usize,
    text_hash: u64,
    box_width_bits: Option<u32>,
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Mount `composer` as a cached view at its last measured clean height when no dynamic overlay or
/// pending layout change is active, so parent re-renders (such as transcript or thread scrolling)
/// skip re-rendering and re-laying out the textarea and toolbars completely.
pub(crate) fn cached_composer(composer: Entity<Composer>, window: &Window, cx: &App) -> AnyElement {
    let height = composer.read(cx).can_use_cached_height(window);
    if let Some(height) = height {
        composer.read(cx).mounted_cached_height.set(Some(height));
        composer
            .cached(StyleRefinement::default().w_full().h(height))
            .into_any_element()
    } else {
        composer.read(cx).mounted_cached_height.set(None);
        composer.into_any_element()
    }
}

pub struct Composer {
    /// The textarea the draft is typed in.
    input: Entity<TextareaState>,
    /// What the draft is: its formatting, mentions, blocks and undo history.
    editor: Editor,
    fixtures: Arc<Fixtures>,
    /// The completion menu open at the caret.
    menu: Option<Menu>,
    /// Scroll state for the floating completion menu list, kept in step with arrow-key selection.
    menu_scroll: ScrollHandle,
    /// Explicit slash-command target picked from autocomplete (`F-COLLAB-686`).
    selected_slash_target: Option<SelectedSlashTarget>,
    /// Optional broadcast permission/size badge shown on `@channel`/`@here`/`@everyone` rows
    /// (`F-COLLAB-1248`, `F-COLLAB-1249`).
    broadcast_hint: Option<SharedString>,
    /// Optional Slack Connect external-sharing warning shown when files are staged in an
    /// externally shared channel (`F-COLLAB-879`).
    external_file_notice: Option<SharedString>,
    /// Where Esc closed the menu: it stays closed while the same trigger is being typed.
    dismissed: Option<usize>,
    /// The Text and URL fields of the link prompt, shown while `link_open`.
    link_text_input: Entity<InputState>,
    link_input: Entity<InputState>,
    link_open: bool,
    /// The theme colors the draft's formatting was last drawn with.
    palette: Option<Palette>,
    /// Whether the draft textarea was focused on the last frame (Live Preview reveals active
    /// markdown syntax only while focused).
    was_focused: bool,
    /// The textarea must be refilled from the editor on the next frame (that needs the
    /// window): a draft was loaded.
    is_stale: bool,
    /// A placeholder to apply on the next frame (setting it needs the window).
    pending_placeholder: Option<Placeholder>,
    /// The private channel the prompt names: drawn with its lock over the empty draft, as a
    /// textarea placeholder is plain text.
    private_placeholder: Option<SharedString>,
    /// The context bar over the formatting bar, while the conversation has one.
    context_bar: Option<ContextBar>,
    /// Preferences > Messages & media: Enter sends (Shift+Enter newline) when true; when
    /// false Enter inserts a newline and Cmd+Enter sends.
    enter_sends: bool,
    /// Whether the "Schedule for later" chevron is offered.
    scheduling: bool,
    /// The thread composer's "Also send" checkbox: its target and whether it is ticked.
    also_send: Option<(AlsoSendTarget, bool)>,
    /// Whether the top formatting toolbar is visible (toggled by the `Aa` button).
    show_toolbar: bool,
    /// When `true` (default), Live Preview hides markdown delimiters away from the caret (`F-CORE-079`).
    /// When `false` (Markup mode, `F-CORE-080`), formatting characters stay visible while typing.
    format_markup: bool,
    /// Whether the bottom-left `+` attachments/shortcuts dropdown menu is open (`+` -> `×`).
    plus_open: bool,
    /// Timestamp of the last `+` toggle, so double-clicking `+` uploads directly like Slack.
    plus_last_click: Option<Instant>,
    /// Inline edit mode for an existing message: omits outer padding, notification bar, and
    /// the `+` attach menu, shows `Aa`, `☺` on the left and `Cancel` / `Save` on the right,
    /// and emits [`ComposerEvent::Cancel`] on Esc.
    edit_mode: bool,
    /// Files and pasted images staged for upload on send.
    attachments: Vec<PendingAttachment>,
    /// Monotonic generation bumped whenever the composer target resets (`load_draft`) or an
    /// active clip is cancelled, so stale async file-picker / read / clip-encode tasks never
    /// inject attachments into a different channel or resurrect cancelled clips.
    pub(super) draft_gen: u64,
    /// Friendly warning when a chosen/dropped file exceeds Slack's 1 GB upload cap (`F-CORE-123`).
    upload_warning: Option<String>,
    /// Native OS spellchecking (`F-SHELL-098`, `F-SHELL-099`).
    spellcheck: bool,
    spellcheck_lang: Option<&'static str>,
    misspellings: Vec<Range<usize>>,
    spell_guesses: Option<(Range<usize>, String, Vec<String>)>,
    /// Byte offset at the end of a word actively being typed; suppressed until word end or caret move.
    spell_typing_end: Option<usize>,
    /// A GIF selected from the GIFs picker, staged in the composer until send or removal.
    pub(crate) pending_gif: Option<GifItem>,
    /// Removed/replaced staged GIF URLs awaiting GPU texture eviction on the next render.
    stale_gif_urls: Vec<String>,
    /// Counter for naming pasted clipboard images (`image-1.png`, `image-2.png`, ...).
    next_paste_id: usize,
    /// Who the notification bar says is typing.
    typing: Option<TypingNames>,
    /// When [`ComposerEvent::Typing`] last went out.
    typing_sent: Option<Instant>,
    /// Bounded inline-code target captured on triple-click before `Textarea::select_line` runs.
    pending_code_click: Option<Range<usize>>,
    /// Active native audio/video clip recorder (`F-CORE-127`, `F-CORE-128`, `F-CORE-131`).
    pub(super) clip_recorder: Option<ActiveClipRecorder>,
    pub(super) clip_preview: Option<Arc<RenderImage>>,
    pub(super) clip_review: Option<ClipReview>,
    pub(super) clip_stopping: bool,
    /// A clip is waiting for the microphone permission prompt before it starts.
    clip_starting: bool,
    clip_ticker: Option<Task<()>>,
    /// Measured outer width of the composer frame in logical pixels, used to collapse
    /// overflowing toolbar and action-row controls into a `"More options"` menu.
    pub(super) box_width: Option<f32>,
    /// Last clean laid-out `(viewport_width, rem_size, height)` captured in `prepaint`.
    pub(super) cached_measure: Cell<Option<(Pixels, Pixels, Pixels)>>,
    /// True until an uncached `Composer::render` measures a fresh clean height.
    pub(super) needs_measure: Cell<bool>,
    /// Layout-affecting state fingerprint captured alongside `cached_measure`.
    pub(super) cached_fingerprint: Cell<Option<LayoutFingerprint>>,
    /// Height passed to `Entity::cached` for the current frame (`None` when mounted uncached).
    pub(super) mounted_cached_height: Cell<Option<Pixels>>,
    #[cfg(test)]
    pub(super) render_count: Cell<u32>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ComposerEvent> for Composer {}

/// Display string for an [`EmojiChoice`] inserted into the WYSIWYG editor.
fn emoji_display_text(choice: &EmojiChoice) -> String {
    choice
        .glyph
        .clone()
        .unwrap_or_else(|| format!(":{}:", choice.name))
}

/// Resolve a composer emoji shortcode (from `:emoji:` autocomplete or typed `:shortcode:`),
/// applying `fixtures.skin_tone` when no explicit `::skin-tone-N` suffix is present and the emoji
/// supports skin tones. Returns `(atom_shortcode, display_text)`.
pub(super) fn resolve_composer_emoji(
    shortcode: &str,
    fixtures: &Fixtures,
) -> Option<(String, String)> {
    let has_explicit_tone = crate::emoji::base_name(shortcode) != shortcode;
    if !has_explicit_tone && fixtures.skin_tone != 1 {
        let tone = fixtures.skin_tone;
        return match crate::emoji::resolve_with_tone(shortcode, tone, fixtures) {
            crate::emoji::ResolvedEmoji::Glyph(toned_glyph) => {
                let base_glyph = crate::emoji::resolve_with_tone(shortcode, 1, fixtures).glyph();
                let code = if base_glyph != Some(toned_glyph) {
                    format!("{shortcode}::skin-tone-{tone}")
                } else {
                    shortcode.to_owned()
                };
                Some((code, toned_glyph.to_owned()))
            }
            crate::emoji::ResolvedEmoji::Image(_) => {
                Some((shortcode.to_owned(), format!(":{shortcode}:")))
            }
            crate::emoji::ResolvedEmoji::Unknown => None,
        };
    }
    match crate::emoji::resolve(shortcode, fixtures) {
        crate::emoji::ResolvedEmoji::Glyph(glyph) => Some((shortcode.to_owned(), glyph.to_owned())),
        crate::emoji::ResolvedEmoji::Image(_) => {
            Some((shortcode.to_owned(), format!(":{shortcode}:")))
        }
        crate::emoji::ResolvedEmoji::Unknown => None,
    }
}

impl Composer {
    pub fn new(
        placeholder: SharedString,
        fixtures: Arc<Fixtures>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Composer> {
        Self::build(placeholder, fixtures, false, window, cx)
    }

    /// A WYSIWYG composer configured for editing a sent message in place.
    pub fn new_edit(
        fixtures: Arc<Fixtures>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Composer> {
        Self::build("Edit message".into(), fixtures, true, window, cx)
    }

    fn build(
        placeholder: SharedString,
        fixtures: Arc<Fixtures>,
        edit_mode: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Composer> {
        cx.new(|cx| {
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder(placeholder)
                    .auto_grow(1, 10)
            });
            let link_text_input = cx.new(|cx| InputState::new(window, cx).placeholder("Text"));
            let link_input =
                cx.new(|cx| InputState::new(window, cx).placeholder("https://example.com"));
            let subscriptions = vec![
                cx.subscribe_in(
                    &input,
                    window,
                    |this: &mut Composer, _, event: &InputEditsEvent, window, cx| {
                        this.invalidate_layout_measure();
                        this.on_edits(event, window, cx);
                    },
                ),
                cx.observe(&input, |this: &mut Composer, input, cx| {
                    this.on_moved(&input, cx);
                }),
                cx.observe(&link_input, |_, _, cx| {
                    cx.notify();
                }),
            ];
            Composer {
                input,
                editor: Editor::default(),
                fixtures,
                menu: None,
                menu_scroll: ScrollHandle::new(),
                selected_slash_target: None,
                broadcast_hint: None,
                external_file_notice: None,
                dismissed: None,
                link_text_input,
                link_input,
                link_open: false,
                palette: None,
                was_focused: false,
                is_stale: false,
                pending_placeholder: None,
                private_placeholder: None,
                context_bar: None,
                enter_sends: true,
                scheduling: !edit_mode,
                also_send: None,
                show_toolbar: true,
                format_markup: true,
                plus_open: false,
                plus_last_click: None,
                edit_mode,
                attachments: Vec::new(),
                draft_gen: 0,
                upload_warning: None,
                spellcheck: true,
                spellcheck_lang: None,
                misspellings: Vec::new(),
                spell_guesses: None,
                spell_typing_end: None,
                pending_gif: None,
                stale_gif_urls: Vec::new(),
                next_paste_id: 1,
                typing: None,
                typing_sent: None,
                pending_code_click: None,
                clip_recorder: None,
                clip_preview: None,
                clip_review: None,
                clip_stopping: false,
                clip_starting: false,
                clip_ticker: None,
                box_width: None,
                cached_measure: Cell::new(None),
                needs_measure: Cell::new(true),
                cached_fingerprint: Cell::new(None),
                mounted_cached_height: Cell::new(None),
                #[cfg(test)]
                render_count: Cell::new(0),
                _subscriptions: subscriptions,
            }
        })
    }

    pub(super) fn invalidate_layout_measure(&self) {
        self.needs_measure.set(true);
    }

    pub(super) fn has_dynamic_overlay(&self) -> bool {
        self.menu.is_some()
            || self.link_open
            || self.spell_guesses.is_some()
            || self.plus_open
            || self.clip_recorder.is_some()
            || self.clip_stopping
            || self.clip_starting
            || self.clip_review.is_some()
    }

    pub(super) fn layout_fingerprint(&self) -> LayoutFingerprint {
        let mut attachments_hash: u64 = 0xcbf29ce484222325;
        for att in &self.attachments {
            attachments_hash ^= att.id;
            attachments_hash = attachments_hash.wrapping_mul(0x100000001b3);
        }
        let doc = self.editor.doc();
        let text = doc.text();
        LayoutFingerprint {
            show_toolbar: self.show_toolbar,
            format_markup: self.format_markup,
            was_focused: self.was_focused,
            edit_mode: self.edit_mode,
            has_context_bar: self.context_bar.is_some(),
            has_also_send: self.also_send.is_some(),
            has_pending_gif: self.pending_gif.is_some(),
            attachments_len: self.attachments.len(),
            attachments_hash,
            upload_warning_hash: self
                .upload_warning
                .as_deref()
                .map_or(0, |s| hash_bytes(s.as_bytes()) | 1),
            external_notice_hash: self
                .external_file_notice
                .as_deref()
                .map_or(0, |s| hash_bytes(s.as_bytes()) | 1),
            text_len: text.len(),
            text_hash: hash_bytes(text.as_bytes()),
            box_width_bits: self.box_width.map(f32::to_bits),
        }
    }

    pub(crate) fn can_use_cached_height(&self, window: &Window) -> Option<Pixels> {
        if self.needs_measure.get()
            || self.is_stale
            || self.pending_placeholder.is_some()
            || !self.stale_gif_urls.is_empty()
            || self.has_dynamic_overlay()
        {
            return None;
        }
        let (cached_vw, cached_rem, height) = self.cached_measure.get()?;
        if height <= px(0.)
            || cached_vw != window.viewport_size().width
            || cached_rem != window.rem_size()
        {
            return None;
        }
        if self.cached_fingerprint.get() != Some(self.layout_fingerprint()) {
            return None;
        }
        Some(height)
    }

    /// Show who is typing in the notification bar under the box; `None` clears it.
    pub fn set_typing(&mut self, typing: Option<TypingNames>, cx: &mut Context<Self>) {
        if self.typing != typing {
            self.typing = typing;
            cx.notify();
        }
    }

    /// The user typed: emit [`ComposerEvent::Typing`], at most every [`TYPING_EVERY`].
    fn note_typing(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        if self
            .typing_sent
            .is_some_and(|sent| now - sent < TYPING_EVERY)
        {
            return;
        }
        self.typing_sent = Some(now);
        cx.emit(ComposerEvent::Typing);
    }

    /// Show `bar` inside the frame above the formatting bar, or remove it.
    pub fn set_context_bar(&mut self, bar: Option<ContextBar>, cx: &mut Context<Self>) {
        self.context_bar = bar;
        self.invalidate_layout_measure();
        cx.notify();
    }

    /// Update the broadcast mention hint shown on `@channel`/`@here`/`@everyone` autocomplete
    /// rows for the open conversation (`F-COLLAB-1248`, `F-COLLAB-1249`).
    pub fn set_broadcast_hint(&mut self, hint: Option<SharedString>, cx: &mut Context<Self>) {
        if self.broadcast_hint != hint {
            self.broadcast_hint = hint;
            cx.notify();
        }
    }

    /// Update the Slack Connect external file-sharing notice shown when files are staged in
    /// an externally shared channel (`F-COLLAB-879`).
    pub fn set_external_file_notice(
        &mut self,
        notice: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        if self.external_file_notice != notice {
            self.external_file_notice = notice;
            self.invalidate_layout_measure();
            cx.notify();
        }
    }

    /// Prompt with `placeholder` while empty ("Message #general"); applied on the next frame.
    pub fn set_placeholder(&mut self, placeholder: Placeholder, cx: &mut Context<Self>) {
        self.pending_placeholder = Some(placeholder);
        self.invalidate_layout_measure();
        cx.notify();
    }

    /// Offer or hide the "Schedule for later" chevron (off in the thread reply composer).
    pub fn set_scheduling(&mut self, scheduling: bool, cx: &mut Context<Self>) {
        self.scheduling = scheduling;
        self.invalidate_layout_measure();
        cx.notify();
    }

    /// Toggle Live Preview Markdown autoformat (`true`, `F-CORE-079`) vs raw Markup mode
    /// (`false`, `F-CORE-080`, always keeping formatting delimiters visible).
    pub fn set_format_markup(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.format_markup != enabled {
            self.format_markup = enabled;
            self.invalidate_layout_measure();
            self.sync_presentation(cx);
            cx.notify();
        }
    }

    /// Show Slack's "Also send to…" checkbox (unticked) under the draft, or hide it.
    pub fn set_also_send(&mut self, target: Option<AlsoSendTarget>, cx: &mut Context<Self>) {
        self.also_send = target.map(|target| (target, false));
        self.invalidate_layout_measure();
        cx.notify();
    }

    /// Whether "Also send" was ticked for the reply just sent; like Slack, it unticks.
    pub fn take_also_send(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((_, ticked)) = &mut self.also_send else {
            return false;
        };
        cx.notify();
        std::mem::take(ticked)
    }

    /// Complete and name people, channels and emoji from `fixtures`.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        self.invalidate_layout_measure();
        cx.notify();
    }

    /// Switch between Enter-sends and Enter-inserts-a-newline (Cmd+Enter sends).
    pub fn set_enter_sends(&mut self, enter_sends: bool, cx: &mut Context<Self>) {
        self.enter_sends = enter_sends;
        self.input
            .update(cx, |state, cx| state.set_submit_on_enter(enter_sends, cx));
    }

    /// Enable/disable native OS spellchecking and pick its language (`F-SHELL-098`, `099`).
    pub fn set_spellcheck(
        &mut self,
        enabled: bool,
        language: Option<&'static str>,
        cx: &mut Context<Self>,
    ) {
        if self.spellcheck == enabled && self.spellcheck_lang == language {
            return;
        }
        self.spellcheck = enabled;
        self.spellcheck_lang = language;
        self.refresh_spellcheck();
        self.sync_presentation(cx);
        cx.notify();
    }

    /// The current draft serialized for local persistence (mrkdwn + `<u>` underline).
    pub fn text(&self) -> String {
        self.editor.doc().to_draft()
    }

    /// The files staged for the next send, in strip order.
    #[cfg(test)]
    pub fn attachments(&self) -> &[PendingAttachment] {
        &self.attachments
    }

    /// Replace the draft with `draft` (a saved per-conversation draft as mrkdwn, or empty).
    /// Clears any staged files, GIFs, or slash disambiguation belonging to the previous target so
    /// switching channels or workspaces can never upload them to the wrong destination.
    pub fn load_draft(&mut self, draft: &str, cx: &mut Context<Self>) {
        self.draft_gen = self.draft_gen.wrapping_add(1);
        self.clip_starting = false;
        self.editor.load(from_mrkdwn(draft, &*self.fixtures));
        self.is_stale = true;
        self.link_open = false;
        self.dismissed = None;
        self.typing_sent = None;
        self.misspellings.clear();
        self.spell_guesses = None;
        self.spell_typing_end = None;
        self.attachments.clear();
        self.upload_warning = None;
        self.selected_slash_target = None;
        self.cancel_clip(cx);
        let _ = self.clear_clip_review(cx);
        if let Some(old) = self.pending_gif.take() {
            self.stale_gif_urls.push(old.preview_url);
        }
        self.invalidate_layout_measure();
        self.changed(cx);
    }

    /// Load a sent message for editing: reads its `rich_text` blocks losslessly (falling back
    /// to mrkdwn), refills the textarea, and focuses at the end.
    pub fn load_message(&mut self, message: &Message, window: &mut Window, cx: &mut Context<Self>) {
        let doc = from_rich_text(&message.blocks, &*self.fixtures)
            .unwrap_or_else(|| from_mrkdwn(&message.text, &*self.fixtures));
        self.editor.load(doc);
        self.link_open = false;
        self.dismissed = None;
        self.was_focused = true;
        self.invalidate_layout_measure();
        self.reset(window, cx);
        self.focus_input(window, cx);
        self.changed(cx);
    }

    /// Insert a picked emoji at the caret and give the draft focus back.
    pub fn insert_emoji(
        &mut self,
        choice: &EmojiChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shown = emoji_display_text(choice);
        let atom = Atom::Emoji(choice.name.as_str().into());
        self.editor
            .insert_atom(self.editor.selection(), atom, &shown);
        self.was_focused = true;
        self.invalidate_layout_measure();
        self.focus_input(window, cx);
        self.push(window, cx);
        self.changed(cx);
    }

    /// Stage a GIF selected from the GIFs picker inside the composer (matching Slack's
    /// single-GIF staging card: picking another GIF replaces the previous one) and focus
    /// the draft so pressing Enter sends immediately or lets the user add text first.
    pub fn stage_gif(&mut self, gif: GifItem, window: &mut Window, cx: &mut Context<Self>) {
        if self.edit_mode {
            return;
        }
        if let Some(old) = self.pending_gif.replace(gif)
            && self
                .pending_gif
                .as_ref()
                .is_none_or(|cur| cur.preview_url != old.preview_url)
        {
            self.stale_gif_urls.push(old.preview_url);
        }
        self.was_focused = true;
        self.invalidate_layout_measure();
        self.focus_input(window, cx);
        cx.notify();
    }

    pub(super) fn remove_gif(&mut self, cx: &mut Context<Self>) {
        if let Some(old) = self.pending_gif.take() {
            self.stale_gif_urls.push(old.preview_url);
            self.invalidate_layout_measure();
            cx.notify();
        }
    }

    pub(crate) fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.read(cx).focus_handle(cx).focus(window, cx);
    }

    #[cfg(test)]
    pub(crate) fn enter_sends_for_test(&self) -> bool {
        self.enter_sends
    }

    #[cfg(test)]
    pub(crate) fn token_ids_for_test(&self, cx: &App) -> Vec<(String, String)> {
        self.input
            .read(cx)
            .tokens()
            .iter()
            .map(|span| {
                (
                    span.token().id().to_string(),
                    span.token().text().to_string(),
                )
            })
            .collect()
    }
}

pub(crate) fn format_bytes(bytes: usize) -> String {
    slackless_core::types::time::format_bytes(bytes as u64)
}

#[cfg(test)]
mod cache_tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    use gpui_kit::component::v_flex;
    use gpui_kit::gpui::{
        self, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render,
        Styled as _, TestAppContext, Window, div, px,
    };

    use super::{Composer, PendingAttachment, cached_composer};

    struct CachedParent {
        composer: Entity<Composer>,
        ticks: u32,
    }

    impl Render for CachedParent {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            v_flex()
                .size_full()
                .child(div().flex_1().child(format!("tick {}", self.ticks)))
                .child(cached_composer(self.composer.clone(), window, cx))
        }
    }

    #[gpui::test]
    fn cached_composer_skips_parent_rerenders_and_remeasures_on_text_or_attachments(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let parent_slot: Rc<RefCell<Option<Entity<CachedParent>>>> = Rc::new(RefCell::new(None));
        let composer_slot: Rc<RefCell<Option<Entity<Composer>>>> = Rc::new(RefCell::new(None));
        let p_slot = parent_slot.clone();
        let c_slot = composer_slot.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let composer = Composer::new("Message #general".into(), fixtures, window, cx);
            *c_slot.borrow_mut() = Some(composer.clone());
            let parent = cx.new(|_| CachedParent { composer, ticks: 0 });
            *p_slot.borrow_mut() = Some(parent.clone());
            gpui_kit::base::Root::new(parent, window, cx)
        });
        let parent = parent_slot
            .borrow_mut()
            .take()
            .expect("parent view initialized");
        let composer = composer_slot
            .borrow_mut()
            .take()
            .expect("composer view initialized");

        // Initial layout + deferred box_width measurement + GPUI ViewElementState cache warm.
        for _ in 0..4 {
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            cx.run_until_parked();
        }

        let initial_height = cx.update(|window, cx| {
            composer
                .read(cx)
                .can_use_cached_height(window)
                .expect("composer should report a clean cached height after initial layout")
        });
        assert!(initial_height > px(0.));

        // Parent re-renders (e.g. scrolling frames) must NOT re-run `Composer::render`.
        let renders_before_scroll = composer.read_with(cx, |c, _| c.render_count.get());
        for tick in 1..=5 {
            parent.update(cx, |p, cx| {
                p.ticks = tick;
                cx.notify();
            });
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            cx.run_until_parked();
        }
        let renders_after_scroll = composer.read_with(cx, |c, _| c.render_count.get());
        assert_eq!(
            renders_after_scroll, renders_before_scroll,
            "clean cached composer must not re-render when only its parent redraws"
        );

        // Mutating draft text with multiple lines invalidates the height cache synchronously
        // before the next frame draws, then grows and re-caches at the taller height.
        let renders_before_draft = composer.read_with(cx, |c, _| c.render_count.get());
        cx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.load_draft("line 1\nline 2\nline 3\nline 4\nline 5", cx);
            });
            assert!(
                composer.read(cx).can_use_cached_height(window).is_none(),
                "loading a new draft must invalidate the cached height"
            );
        });
        for _ in 0..4 {
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            cx.run_until_parked();
        }
        assert!(
            composer.read_with(cx, |c, _| c.render_count.get()) > renders_before_draft,
            "loading a new draft must re-render the composer"
        );
        let multiline_height = cx.update(|window, cx| {
            composer
                .read(cx)
                .can_use_cached_height(window)
                .expect("multiline draft should settle into a new cached height")
        });
        assert!(
            multiline_height > initial_height,
            "multiline draft must grow composer height ({multiline_height:?} > {initial_height:?})"
        );

        // Staging an attachment also busts the fingerprint and grows the measured height again.
        let renders_before_attachment = composer.read_with(cx, |c, _| c.render_count.get());
        cx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.restore_attachments(
                    vec![PendingAttachment::new(
                        "report.txt".to_owned(),
                        b"hello world".to_vec(),
                        None,
                    )],
                    cx,
                );
            });
            assert!(
                composer.read(cx).can_use_cached_height(window).is_none(),
                "staging an attachment must invalidate the cached height"
            );
        });
        for _ in 0..4 {
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            cx.run_until_parked();
        }
        assert!(
            composer.read_with(cx, |c, _| c.render_count.get()) > renders_before_attachment,
            "staging an attachment must re-render the composer"
        );
        let attached_height = cx.update(|window, cx| {
            composer
                .read(cx)
                .can_use_cached_height(window)
                .expect("composer with attachment should re-cache at its taller height")
        });
        assert!(
            attached_height > multiline_height,
            "staging an attachment must grow composer height ({attached_height:?} > {multiline_height:?})"
        );

        // Focus transitions (`sync_focus`) change LayoutFingerprint and invalidate the height cache
        // so Live Preview syntax reveal/collapse remeasures cleanly.
        let fp_before_focus = composer.read_with(cx, |c, _| c.layout_fingerprint());
        cx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.sync_focus(true, cx);
            });
            let c = composer.read(cx);
            assert_ne!(
                c.layout_fingerprint(),
                fp_before_focus,
                "was_focused must be part of LayoutFingerprint"
            );
            assert!(
                c.can_use_cached_height(window).is_none(),
                "sync_focus must invalidate cached height so Live Preview wrap changes remeasure"
            );
        });

        // Opening a dynamic overlay disables caching until dismissed.
        composer.update(cx, |c, cx| {
            c.link_open = true;
            cx.notify();
        });
        cx.update(|window, cx| {
            assert!(
                composer.read(cx).can_use_cached_height(window).is_none(),
                "active link overlay must disable cached height"
            );
        });
    }
}

#[cfg(test)]
mod emoticon_tests {
    use gpui_kit::gpui::{self, TestAppContext};
    use slackless_core::api::MessageContent;
    use slackless_core::types::rich_text::{RichTextSection, TextElement};
    use slackless_core::types::{
        Block, RichTextBlock, RichTextContainer, RichTextElement, TextStyle,
    };

    use super::{
        apply_outgoing_transforms, content_of, convert_emoticons, set_outgoing_guard_prefs,
    };
    use crate::editor::Doc;

    #[test]
    fn convert_emoticons_handles_styled_boundaries_and_skips_links() {
        assert_eq!(convert_emoticons("*:)*"), "*:slightly_smiling_face:*");
        assert_eq!(convert_emoticons("_:)_"), "_:slightly_smiling_face:_");
        assert_eq!(convert_emoticons("~:)~"), "~:slightly_smiling_face:~");
        assert_eq!(
            convert_emoticons("<https://example.com|hi :) there> and :)"),
            "<https://example.com|hi :) there> and :slightly_smiling_face:"
        );
        assert_eq!(
            convert_emoticons("[hi :)](https://example.com) and :)"),
            "[hi :)](https://example.com) and :slightly_smiling_face:"
        );
        assert_eq!(convert_emoticons("I <3 you > me"), "I :heart: you > me");
    }

    #[gpui::test]
    fn apply_outgoing_transforms_syncs_bold_emoticons_links_code_and_block_only_content(
        cx: &mut TestAppContext,
    ) {
        let fixtures = crate::fixtures::load();
        cx.update(|cx| {
            let settings = crate::preferences::Settings {
                convert_emoticons: true,
                ..Default::default()
            };
            crate::preferences::set_display_prefs(&settings, cx);
            set_outgoing_guard_prefs(true, true, cx);

            // 1. Bold emoticon `*:)*` converts consistently in both `text` and `blocks`.
            let mut bold_msg = content_of("*:)*", &fixtures);
            apply_outgoing_transforms(&mut bold_msg, &fixtures, cx);
            assert_eq!(bold_msg.text, "*:slightly_smiling_face:*");
            let [Block::RichText(rich)] = bold_msg.blocks.as_slice() else {
                panic!("expected one RichText block");
            };
            let RichTextContainer::Section(sec) = &rich.elements[0] else {
                panic!("expected rich_text section");
            };
            assert!(
                matches!(
                    sec.elements.as_slice(),
                    [RichTextElement::Emoji(e)]
                        if e.name == "slightly_smiling_face"
                            && e.style.is_some_and(|s| s.bold)
                ),
                "bold emoticon must convert to bold Emoji element: {:?}",
                sec.elements
            );

            // 2. Link labels keep `:)` untouched in both `text` and `blocks`, while outside `*:)*` converts.
            let link_doc = Doc::from("[hi :) there](https://example.com) and *:)*");
            let mut link_msg = super::submit::content(&link_doc);
            apply_outgoing_transforms(&mut link_msg, &fixtures, cx);
            assert_eq!(
                link_msg.text,
                "<https://example.com|hi :) there> and *:slightly_smiling_face:*"
            );
            let [Block::RichText(rich)] = link_msg.blocks.as_slice() else {
                panic!("expected one RichText block");
            };
            let RichTextContainer::Section(sec) = &rich.elements[0] else {
                panic!("expected rich_text section");
            };
            assert!(
                sec.elements.iter().any(|el| matches!(
                    el,
                    RichTextElement::Link(l) if l.text.as_deref() == Some("hi :) there")
                )),
                "link label emoticon must remain unconverted in rich_text: {:?}",
                sec.elements
            );
            assert!(
                sec.elements.iter().any(|el| matches!(
                    el,
                    RichTextElement::Emoji(e) if e.name == "slightly_smiling_face"
                )),
                "bold emoticon after link must convert in rich_text: {:?}",
                sec.elements
            );

            // 3. Block-only content converts `Text` runs (skipping code-styled runs) even when `text` is unchanged.
            let code_style = Some(TextStyle {
                code: true,
                ..Default::default()
            });
            let mut block_only = MessageContent {
                text: String::new(),
                blocks: vec![Block::RichText(RichTextBlock {
                    block_id: None,
                    elements: vec![RichTextContainer::Section(RichTextSection {
                        elements: vec![
                            RichTextElement::Text(TextElement {
                                text: "hi :) ".to_owned(),
                                style: None,
                            }),
                            RichTextElement::Text(TextElement {
                                text: ":)".to_owned(),
                                style: code_style,
                            }),
                        ],
                    })],
                })],
                attachments: Vec::new(),
            };
            apply_outgoing_transforms(&mut block_only, &fixtures, cx);
            let [Block::RichText(rich)] = block_only.blocks.as_slice() else {
                panic!("expected one RichText block");
            };
            let RichTextContainer::Section(sec) = &rich.elements[0] else {
                panic!("expected rich_text section");
            };
            assert!(
                sec.elements.iter().any(|el| matches!(
                    el,
                    RichTextElement::Emoji(e) if e.name == "slightly_smiling_face"
                )),
                "blocks must convert even when content.text is empty: {:?}",
                sec.elements
            );
            assert!(
                sec.elements.iter().any(|el| matches!(
                    el,
                    RichTextElement::Text(t) if t.text == ":)" && t.style == code_style
                )),
                "code-styled runs must stay unconverted: {:?}",
                sec.elements
            );
        });
    }

    #[gpui::test]
    fn unspaced_styled_emoticons_stay_in_sync_between_text_and_blocks(cx: &mut TestAppContext) {
        let fixtures = crate::fixtures::load();
        cx.update(|cx| {
            let settings = crate::preferences::Settings {
                convert_emoticons: true,
                ..Default::default()
            };
            crate::preferences::set_display_prefs(&settings, cx);
            set_outgoing_guard_prefs(true, true, cx);

            let has_emoji = |content: &MessageContent, name: &str| {
                content.blocks.iter().any(|block| {
                    let Block::RichText(rich) = block else {
                        return false;
                    };
                    rich.elements.iter().any(|container| {
                        let RichTextContainer::Section(sec) = container else {
                            return false;
                        };
                        sec.elements
                            .iter()
                            .any(|el| matches!(el, RichTextElement::Emoji(e) if e.name == name))
                    })
                })
            };

            // 1. Unspaced `"hello*:)*"` (both raw mrkdwn and WYSIWYG `hello**:)**` bold run)
            //    must leave `:)` untouched in BOTH `text` and `blocks`.
            for (label, mut msg) in [
                ("content_of(hello*:)*)", content_of("hello*:)*", &fixtures)),
                (
                    "Doc::from(hello**:)**)",
                    super::submit::content(&Doc::from("hello**:)**")),
                ),
                ("content_of(hello_:)_)", content_of("hello_:)_", &fixtures)),
                ("content_of(hello~:)~)", content_of("hello~:)~", &fixtures)),
                ("content_of(*:)*world)", content_of("*:)*world", &fixtures)),
                (
                    "Doc::from(**:)**world)",
                    super::submit::content(&Doc::from("**:)**world")),
                ),
            ] {
                let before_text = msg.text.clone();
                apply_outgoing_transforms(&mut msg, &fixtures, cx);
                assert_eq!(
                    msg.text, before_text,
                    "{label}: text must not convert unspaced emoticon"
                );
                assert!(
                    !has_emoji(&msg, "slightly_smiling_face"),
                    "{label}: blocks must not convert unspaced emoticon: {:?}",
                    msg.blocks
                );
            }

            // 2. Spaced `"hello *:)*"` and standalone `"*:)*"` convert in BOTH `text` and `blocks`.
            for (draft, expected_text) in [
                ("hello *:)*", "hello *:slightly_smiling_face:*"),
                ("*:)*", "*:slightly_smiling_face:*"),
                ("hello _:)_", "hello _:slightly_smiling_face:_"),
                ("hello ~:)~", "hello ~:slightly_smiling_face:~"),
            ] {
                let mut msg = content_of(draft, &fixtures);
                apply_outgoing_transforms(&mut msg, &fixtures, cx);
                assert_eq!(msg.text, expected_text, "draft `{draft}` text mismatch");
                assert!(
                    has_emoji(&msg, "slightly_smiling_face"),
                    "draft `{draft}` blocks must convert emoticon: {:?}",
                    msg.blocks
                );
            }
        });
    }
}
