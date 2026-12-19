//! Slack-style search query parsing: `in:general from:@ana has:link "exact phrase" words`.
//!
//! Recognized modifiers become [`SearchFilters`] (SQL WHERE clauses); everything else, including
//! a modifier whose value does not parse, is free text for the FTS5 MATCH.

/// Sort order for local and remote search results.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchSort {
    /// Newest messages first (`ts_key DESC` locally, `timestamp/desc` remotely).
    #[default]
    Recent,
    /// Best match first (`bm25` locally when free text is present, `score/desc` remotely).
    Relevant,
}

/// A parsed search query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchQuery {
    /// Free-text terms; a quoted phrase is one term.
    pub terms: Vec<String>,
    /// Excluded free-text terms (`-word`, `-"exact phrase"`).
    pub excluded_terms: Vec<String>,
    pub filters: SearchFilters,
}

/// Structured modifiers. Repeated `in:`/`from:` values are alternatives (OR); different
/// modifiers combine with AND.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchFilters {
    /// Channel ids or names (`#` and `<#C…|name>` wrappers stripped).
    pub in_channels: Vec<String>,
    /// Excluded channel ids or names (`-in:#channel`).
    pub exclude_channels: Vec<String>,
    /// User ids or names (`@` and `<@U…>` wrappers stripped).
    pub from_users: Vec<String>,
    /// Excluded user ids or names (`-from:@user`).
    pub exclude_users: Vec<String>,
    /// Messages strictly before this day (UTC).
    pub before: Option<Date>,
    /// Messages strictly after this day (UTC).
    pub after: Option<Date>,
    pub has: Vec<Has>,
    /// Messages mentioning this user id (`<@U…>` in the text). Not parsed from a
    /// modifier: the search menu's "Includes me" chip sets it programmatically.
    pub includes_user: Option<String>,
    /// Only thread replies (a stored `thread_ts`). Set by the "Threads only" chip.
    pub threads_only: bool,
    /// Include locally archived deleted messages (`deleted = 1`) in search results.
    pub include_deleted: bool,
}

/// `has:` targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Has {
    Link,
    File,
    Reaction,
    Pin,
}

impl Has {
    fn parse(s: &str) -> Option<Self> {
        Some(match s.to_ascii_lowercase().as_str() {
            "link" | "links" => Self::Link,
            "file" | "files" => Self::File,
            "reaction" | "reactions" => Self::Reaction,
            "pin" | "pins" | "pinned" => Self::Pin,
            _ => return None,
        })
    }
}

/// A calendar day, `YYYY-MM-DD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Date {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

impl Date {
    pub fn parse(s: &str) -> Option<Self> {
        let mut parts = s.splitn(3, '-');
        let y_str = parts.next()?;
        let m_str = parts.next()?;
        let d_str = parts.next()?;
        if y_str.len() != 4
            || !(1..=2).contains(&m_str.len())
            || !(1..=2).contains(&d_str.len())
            || !y_str.bytes().all(|b| b.is_ascii_digit())
            || !m_str.bytes().all(|b| b.is_ascii_digit())
            || !d_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let year: i32 = y_str.parse().ok()?;
        let month: u32 = m_str.parse().ok()?;
        let day: u32 = d_str.parse().ok()?;
        let days_in_month = slackless_types::time::days_in_month(i64::from(year), month)?;
        (1..=days_in_month)
            .contains(&day)
            .then_some(Self { year, month, day })
    }

    /// Unix seconds at 00:00 UTC of this day.
    pub fn unix_start(&self) -> i64 {
        slackless_types::time::days_from_civil(i64::from(self.year), self.month, self.day) * 86_400
    }
}

impl SearchQuery {
    /// Parses a Slack-style query string. Never fails.
    pub fn parse(input: &str) -> Self {
        let mut query = Self::default();
        for (token, quoted, negated_quote) in tokenize(input) {
            if token.is_empty() {
                continue;
            }
            if negated_quote {
                query.excluded_terms.push(token);
                continue;
            }
            if !quoted {
                if let Some((key, value)) = token.split_once(':')
                    && query.filters.apply(key, value)
                {
                    continue;
                }
                if let Some(excluded) = token.strip_prefix('-').filter(|t| !t.is_empty()) {
                    query.excluded_terms.push(excluded.to_owned());
                    continue;
                }
            }
            query.terms.push(token);
        }
        query
    }

    /// The free text, terms joined by spaces.
    pub fn free_text(&self) -> String {
        self.terms.join(" ")
    }

    /// The FTS5 MATCH expression: every term quoted (so FTS5 syntax in user input is literal,
    /// with trailing `*` honored as an FTS5 prefix wildcard), implicitly ANDed, with any
    /// `-excluded` terms appended via `NOT`. `None` when there are no positive free-text terms
    /// (use [`Self::fts_excluded_match`] for negative-only queries).
    pub fn fts_match(&self) -> Option<String> {
        if self.terms.is_empty() {
            return None;
        }
        let mut expr = self
            .terms
            .iter()
            .map(|t| fts_term(t))
            .collect::<Vec<_>>()
            .join(" ");
        for excluded in &self.excluded_terms {
            expr.push_str(" NOT ");
            expr.push_str(&fts_term(excluded));
        }
        Some(expr)
    }

    /// FTS5 MATCH expression for excluded terms when a query has `-term` exclusions without
    /// positive free-text terms (`OR`-joined so matching rows can be filtered with `NOT IN`).
    pub fn fts_excluded_match(&self) -> Option<String> {
        if !self.terms.is_empty() || self.excluded_terms.is_empty() {
            return None;
        }
        Some(
            self.excluded_terms
                .iter()
                .map(|t| fts_term(t))
                .collect::<Vec<_>>()
                .join(" OR "),
        )
    }
}

/// Escape double quotes for an FTS5 double-quoted string literal (`"` -> `""`) and strip
/// embedded NUL bytes (SQLite FTS5 treats the `MATCH` expression as a C string, so a NUL inside
/// quotes causes an `unterminated string` error).
pub(crate) fn escape_fts_phrase(s: &str) -> String {
    s.replace('\0', "").replace('"', "\"\"")
}

/// Format a single search term for FTS5 `MATCH`, supporting Slack's trailing `*` prefix wildcard
/// (`deploy*` -> `"deploy"*`) while quoting all other characters literally.
pub(crate) fn fts_term(term: &str) -> String {
    if let Some(stem) = term.strip_suffix('*').filter(|s| !s.is_empty()) {
        format!("\"{}\"*", escape_fts_phrase(stem))
    } else {
        format!("\"{}\"", escape_fts_phrase(term))
    }
}

/// Format a free-text query as an FTS5 prefix-AND `MATCH` expression using the same quote
/// escaping as [`fts_term`]. Every whitespace-delimited token becomes a prefix match
/// (`"term"*`); returns `None` when no searchable tokens remain.
pub(crate) fn fts_prefix_match(raw: &str) -> Option<String> {
    let terms: Vec<String> = raw
        .split_whitespace()
        .filter_map(|token| {
            let stem = token.trim_end_matches('*');
            // Skip tokens that contain no Unicode alphanumeric chars (e.g. standalone quotes or
            // punctuation) so FTS5 never rejects `"..."*` on an empty token stream.
            if !stem.chars().any(char::is_alphanumeric) {
                return None;
            }
            Some(format!("\"{}\"*", escape_fts_phrase(stem)))
        })
        .collect();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}

impl SearchFilters {
    /// Applies `key:value`; false when it is not a recognized, well-formed modifier.
    fn apply(&mut self, key: &str, value: &str) -> bool {
        if value.is_empty() {
            return false;
        }
        match key.to_ascii_lowercase().as_str() {
            "in" => {
                let target = unwrap_ref(value, "<#", '#');
                if target.is_empty() {
                    return false;
                }
                self.in_channels.push(target);
            }
            "-in" => {
                let target = unwrap_ref(value, "<#", '#');
                if target.is_empty() {
                    return false;
                }
                self.exclude_channels.push(target);
            }
            "from" => {
                let target = unwrap_ref(value, "<@", '@');
                if target.is_empty() {
                    return false;
                }
                self.from_users.push(target);
            }
            "-from" => {
                let target = unwrap_ref(value, "<@", '@');
                if target.is_empty() {
                    return false;
                }
                self.exclude_users.push(target);
            }
            "before" => match Date::parse(value) {
                Some(d) => self.before = Some(d),
                None => return false,
            },
            "after" => match Date::parse(value) {
                Some(d) => self.after = Some(d),
                None => return false,
            },
            "has" => match Has::parse(value) {
                Some(h) => self.has.push(h),
                None => return false,
            },
            _ => return false,
        }
        true
    }
}

/// `<#C123|general>` -> `C123`, `#general` -> `general` (same for `<@U1>` / `@ana`).
fn unwrap_ref(value: &str, open: &str, sigil: char) -> String {
    if let Some(inner) = value.strip_prefix(open).and_then(|v| v.strip_suffix('>')) {
        return inner.split('|').next().unwrap_or(inner).to_owned();
    }
    value.strip_prefix(sigil).unwrap_or(value).to_owned()
}

/// Splits on whitespace outside double quotes; quotes are removed.
/// Returns `(token, started_quoted, negated_quote)`:
/// - `started_quoted`: `"in:x"` or `"-word"` stays positive literal free text
/// - `negated_quote`: `-"exact phrase"` becomes an excluded free-text phrase
fn tokenize(input: &str) -> Vec<(String, bool, bool)> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let (mut in_quotes, mut started_quoted, mut negated_quote, mut has_token) =
        (false, false, false, false);
    for c in input.chars() {
        match c {
            '"' => {
                if !has_token {
                    started_quoted = true;
                } else if !in_quotes && current == "-" {
                    current.clear();
                    negated_quote = true;
                }
                in_quotes = !in_quotes;
                has_token = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_token {
                    tokens.push((std::mem::take(&mut current), started_quoted, negated_quote));
                }
                has_token = false;
                started_quoted = false;
                negated_quote = false;
            }
            c => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        tokens.push((current, started_quoted, negated_quote));
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_modifiers_from_free_text() {
        let q = SearchQuery::parse("in:general from:U123 hello world");
        assert_eq!(q.filters.in_channels, vec!["general"]);
        assert_eq!(q.filters.from_users, vec!["U123"]);
        assert_eq!(q.free_text(), "hello world");
        assert_eq!(q.fts_match().as_deref(), Some(r#""hello" "world""#));
    }

    #[test]
    fn parses_dates_has_and_wrapped_refs() {
        let q = SearchQuery::parse(
            r#"in:<#C42|random> from:@ana before:2024-02-29 after:2024-01-01 has:link has:reaction "exact phrase""#,
        );
        assert_eq!(q.filters.in_channels, vec!["C42"]);
        assert_eq!(q.filters.from_users, vec!["ana"]);
        assert_eq!(
            q.filters.before,
            Some(Date {
                year: 2024,
                month: 2,
                day: 29
            })
        );
        assert_eq!(q.filters.after.unwrap().unix_start(), 1_704_067_200);
        assert_eq!(q.filters.has, vec![Has::Link, Has::Reaction]);
        assert_eq!(q.terms, vec!["exact phrase"]);
    }

    #[test]
    fn malformed_or_unknown_modifiers_stay_free_text() {
        let q = SearchQuery::parse(r#"before:2023-02-29 has:sparkles to:x "in:general" in:"#);
        assert_eq!(q.filters, SearchFilters::default());
        assert_eq!(
            q.terms,
            vec![
                "before:2023-02-29",
                "has:sparkles",
                "to:x",
                "in:general",
                "in:"
            ]
        );
        assert_eq!(
            Date {
                year: 1970,
                month: 1,
                day: 1
            }
            .unix_start(),
            0
        );
        assert_eq!(SearchQuery::parse("  ").fts_match(), None);
    }

    #[test]
    fn fts_match_escapes_quotes() {
        let q = SearchQuery {
            terms: vec![r#"a"b"#.into()],
            ..Default::default()
        };
        assert_eq!(q.fts_match().as_deref(), Some(r#""a""b""#));
    }

    #[test]
    fn parses_exclusions_for_terms_phrases_channels_and_users() {
        let q =
            SearchQuery::parse(r#"deploy -staging -"dry run" -in:#alerts -from:@bot "-literal""#);
        assert_eq!(q.terms, vec!["deploy", "-literal"]);
        assert_eq!(q.excluded_terms, vec!["staging", "dry run"]);
        assert_eq!(q.filters.exclude_channels, vec!["alerts"]);
        assert_eq!(q.filters.exclude_users, vec!["bot"]);
        assert_eq!(
            q.fts_match().as_deref(),
            Some(r#""deploy" "-literal" NOT "staging" NOT "dry run""#)
        );
        assert_eq!(q.fts_excluded_match(), None);

        let neg_only = SearchQuery::parse("-noise -spam");
        assert_eq!(neg_only.fts_match(), None);
        assert_eq!(
            neg_only.fts_excluded_match().as_deref(),
            Some(r#""noise" OR "spam""#)
        );

        let prefix = SearchQuery::parse("deploy* -stag*");
        assert_eq!(
            prefix.fts_match().as_deref(),
            Some(r#""deploy"* NOT "stag"*"#)
        );
    }

    #[test]
    fn parses_case_insensitive_modifiers_has_aliases_and_edge_tokens() {
        let q = SearchQuery::parse(
            "IN:#General in:C2 -IN:<#C3|ops> FROM:@Alice -FROM:<@U9> has:pins has:files has:links has:reactions - * -*",
        );
        assert_eq!(q.filters.in_channels, vec!["General", "C2"]);
        assert_eq!(q.filters.exclude_channels, vec!["C3"]);
        assert_eq!(q.filters.from_users, vec!["Alice"]);
        assert_eq!(q.filters.exclude_users, vec!["U9"]);
        assert_eq!(
            q.filters.has,
            vec![Has::Pin, Has::File, Has::Link, Has::Reaction]
        );
        // Standalone `-` stays a positive term; `*` stays a literal quoted term; `-*` is excluded `*`.
        assert_eq!(q.terms, vec!["-", "*"]);
        assert_eq!(q.excluded_terms, vec!["*"]);
        assert_eq!(q.fts_match().as_deref(), Some(r#""-" "*" NOT "*""#));
        assert_eq!(SearchQuery::parse("has:pinned").filters.has, vec![Has::Pin]);
        assert_eq!(SearchQuery::parse("has:pin").filters.has, vec![Has::Pin]);
    }

    #[test]
    fn date_parse_validates_calendar_and_leap_years() {
        // Leap days (400-year rule and 4-year rule).
        assert_eq!(
            Date::parse("2000-02-29"),
            Some(Date {
                year: 2000,
                month: 2,
                day: 29
            })
        );
        assert_eq!(
            Date::parse("2024-02-29"),
            Some(Date {
                year: 2024,
                month: 2,
                day: 29
            })
        );
        // Valid month ends (28, 29, 30, 31) and epoch / rollover dates.
        for valid in [
            "1969-12-31",
            "1970-01-01",
            "1970-01-02",
            "1900-02-28",
            "2100-02-28",
            "2025-02-28",
            "2025-12-31",
            "2026-01-01",
            "2026-01-31",
            "2026-04-30",
            "2026-06-30",
            "2026-09-30",
            "2026-11-30",
            "2026-12-31",
        ] {
            assert!(Date::parse(valid).is_some(), "expected valid date {valid}");
        }
        // A sign is not a digit, though Rust's integer parsing would take it.
        for signed in ["2026-+1-05", "2026-01-+5", "+026-01-05"] {
            assert_eq!(Date::parse(signed), None, "{signed}");
        }

        // Exact UTC midnight unix_start values.
        assert_eq!(Date::parse("1969-12-31").unwrap().unix_start(), -86_400);
        assert_eq!(Date::parse("1970-01-01").unwrap().unix_start(), 0);
        assert_eq!(Date::parse("1970-01-02").unwrap().unix_start(), 86_400);
        assert_eq!(
            Date::parse("2000-02-29").unwrap().unix_start() + 86_400,
            Date::parse("2000-03-01").unwrap().unix_start()
        );
        assert_eq!(
            Date::parse("2024-02-29").unwrap().unix_start() + 86_400,
            Date::parse("2024-03-01").unwrap().unix_start()
        );
        assert_eq!(
            Date::parse("1900-02-28").unwrap().unix_start() + 86_400,
            Date::parse("1900-03-01").unwrap().unix_start()
        );
        assert_eq!(
            Date::parse("2100-02-28").unwrap().unix_start() + 86_400,
            Date::parse("2100-03-01").unwrap().unix_start()
        );
        assert_eq!(
            Date::parse("2025-12-31").unwrap().unix_start() + 86_400,
            Date::parse("2026-01-01").unwrap().unix_start()
        );
        assert_eq!(
            Date::parse("2026-01-01").unwrap().unix_start(),
            1_767_225_600
        );
        assert_eq!(
            Date::parse("2026-01-02").unwrap().unix_start(),
            1_767_312_000
        );

        // Non-leap century/regular Feb 29, out-of-range days/months, signs, and malformed shapes.
        for bad in [
            "1900-02-29",
            "2100-02-29",
            "2023-02-29",
            "2025-02-29",
            "2026-02-31",
            "2024-02-30",
            "2024-04-31",
            "2026-06-31",
            "2026-09-31",
            "2026-11-31",
            "2026-00-10",
            "2026-13-01",
            "2024-01-00",
            "2024-01-32",
            "2024-01",
            "+2024-01-01",
            "2024-+01-01",
            "2024-01-+01",
            "-2024-01-01",
            "2024-01-01-01",
            "24-01-01",
            "2024-001-01",
            "2024-01-001",
        ] {
            assert!(
                Date::parse(bad).is_none(),
                "expected None for invalid date {bad}"
            );
            // Invalid before:/after: dates stay literal free text rather than applying a filter.
            let q = SearchQuery::parse(&format!("before:{bad} after:{bad}"));
            assert_eq!(q.filters.before, None, "unexpected before filter for {bad}");
            assert_eq!(q.filters.after, None, "unexpected after filter for {bad}");
        }
    }

    #[test]
    fn empty_sigil_refs_stay_free_text_and_nul_bytes_are_stripped_from_fts() {
        for raw in [
            "from:@",
            "-from:@",
            "in:#",
            "-in:#",
            "from:<@>",
            "in:<#>",
            "in:<#|general>",
        ] {
            let q = SearchQuery::parse(raw);
            assert!(
                q.filters.from_users.is_empty()
                    && q.filters.exclude_users.is_empty()
                    && q.filters.in_channels.is_empty()
                    && q.filters.exclude_channels.is_empty(),
                "empty sigil ref {raw:?} must not produce an empty filter"
            );
            if let Some(stripped) = raw.strip_prefix('-') {
                assert_eq!(q.excluded_terms, vec![stripped]);
            } else {
                assert_eq!(q.terms, vec![raw]);
            }
        }

        assert_eq!(escape_fts_phrase("hello\0world"), "helloworld");
        assert_eq!(fts_term("hello\0world"), "\"helloworld\"");
        assert_eq!(
            fts_prefix_match("hello\0world*"),
            Some("\"helloworld\"*".to_owned())
        );
    }

    #[test]
    fn quoted_hyphen_stays_positive_literal_while_negated_quote_excludes() {
        let q = SearchQuery::parse(r#""-" -"skip phrase" "in:general""#);
        assert_eq!(q.terms, vec!["-", "in:general"]);
        assert_eq!(q.excluded_terms, vec!["skip phrase"]);
        assert!(q.filters.in_channels.is_empty());
    }

    #[test]
    fn mid_token_quotes_preserve_modifiers_and_positive_terms() {
        let in_only = SearchQuery::parse(r#"in:"general""#);
        assert_eq!(in_only.filters.in_channels, vec!["general"]);
        assert!(in_only.terms.is_empty());
        assert!(in_only.excluded_terms.is_empty());

        let q = SearchQuery::parse(
            r#"in:"general" from:"alice" "exact phrase" -"excluded phrase" -"in:alerts" foo"bar""#,
        );
        assert_eq!(q.filters.in_channels, vec!["general"]);
        assert_eq!(q.filters.from_users, vec!["alice"]);
        assert!(q.filters.exclude_channels.is_empty());
        assert_eq!(q.terms, vec!["exact phrase", "foobar"]);
        assert_eq!(q.excluded_terms, vec!["excluded phrase", "in:alerts"]);
    }
}
