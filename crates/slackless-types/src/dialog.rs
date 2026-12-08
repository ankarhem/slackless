//! Legacy Slack interactive dialogs (`dialog_opened`, `dialog.get`, `dialog.submit`,
//! `dialog.selectSuggestion`, `dialog.notifyCancel`; `docs/research/api-apps-blocks.md`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::de::{lenient_opt_string, lenient_string, lenient_vec, null_default};

/// A legacy Slack dialog definition returned by `dialog.get`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LegacyDialog {
    #[serde(default, deserialize_with = "null_default")]
    pub title: String,
    #[serde(default, deserialize_with = "lenient_opt_string")]
    pub submit_label: Option<String>,
    #[serde(default, deserialize_with = "lenient_opt_string")]
    pub callback_id: Option<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub notify_on_cancel: bool,
    #[serde(default, deserialize_with = "lenient_opt_string")]
    pub state: Option<String>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub elements: Vec<LegacyDialogElement>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// One input element in a [`LegacyDialog`]: `"text"`, `"textarea"`, or `"select"`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LegacyDialogElement {
    #[serde(rename = "type", default, deserialize_with = "null_default")]
    pub kind: String,
    #[serde(default, deserialize_with = "null_default")]
    pub label: String,
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "lenient_opt_string")]
    pub placeholder: Option<String>,
    #[serde(default, deserialize_with = "lenient_opt_string")]
    pub hint: Option<String>,
    #[serde(default, deserialize_with = "lenient_opt_string")]
    pub value: Option<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub optional: bool,
    /// `"email"`, `"number"`, `"tel"`, `"url"` (for `"text"` / `"textarea"`).
    #[serde(default, deserialize_with = "lenient_opt_string")]
    pub subtype: Option<String>,
    #[serde(default)]
    pub min_length: Option<u32>,
    #[serde(default)]
    pub max_length: Option<u32>,
    /// `"static"`, `"users"`, `"channels"`, `"conversations"`, or `"external"` (for `"select"`).
    #[serde(default, deserialize_with = "lenient_opt_string")]
    pub data_source: Option<String>,
    #[serde(default)]
    pub min_query_length: Option<u32>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub options: Vec<LegacyDialogOption>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub option_groups: Vec<LegacyDialogOptionGroup>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub selected_options: Vec<LegacyDialogOption>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// One option inside a legacy dialog `"select"` element (or `dialog.selectSuggestion`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyDialogOption {
    #[serde(default, alias = "text", deserialize_with = "lenient_string")]
    pub label: String,
    #[serde(default, deserialize_with = "lenient_string")]
    pub value: String,
}

/// One labelled option group inside a legacy dialog `"select"` element.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyDialogOptionGroup {
    #[serde(default, alias = "text", deserialize_with = "lenient_string")]
    pub label: String,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub options: Vec<LegacyDialogOption>,
}

/// One per-field validation error returned by `dialog.submit`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyDialogFieldError {
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub error: String,
}
